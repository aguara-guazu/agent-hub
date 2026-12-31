//! The same operations with this store and with the one of 1.0.3, each on a memory of its own, and
//! then each one over the memory the other left. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{AllOn, Nobody, context, fixtures, neighbors, repository};
use hub_contracts::ContractError;
use hub_js::{JsValue, stringify};
use hub_memory::ai::{
    AiConfig, Embeddings, Extracted, Extraction, Infer, NATIVE_EMBEDDING_MODEL, PdfPage, Usage,
};
use hub_memory::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
use hub_memory::data::{canonical, hash, js, object};
use hub_memory::projects::operations::{Neighbors, Projects};
use hub_memory::projects::tasks::jira::{self, Jira, JiraPages, JiraReader, JiraRequest};
use hub_memory::projects::{entities, listing, people, records, sources};
use hub_memory::sharing::{Claim, Forum, Shift, Turn};
use hub_memory::skills::Skills;
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::system::System;
use hub_memory::{
    AgentContext, Call, Caller, Cancel, CancelHandle, Error, Job, JobEnd, JobFailure, JobRun,
    Module, Registry, Reply, Scope, Signals,
};
use hub_store::{Database, Secret};
use regress::Regex;
use serde_json::{Value, json};

const TABLES: [&str; 25] = [
    "entities",
    "sources",
    "versions",
    "fragments",
    "fragment_projects",
    "links",
    "link_evidence",
    "evidence",
    "identities",
    "changes",
    "jobs",
    "collection_records",
    "record_evidence",
    "project_archive_state",
    "shared_source_sync",
    "rule_runs",
    "agent_sessions",
    "chat_channels",
    "job_history",
    "rules",
    "tasks",
    "task_events",
    "task_evidence",
    "agent_notes",
    "connectors",
];

/// Whether something changed, and whether the job queue was woken.
#[derive(Default)]
struct Notices {
    changed: AtomicBool,
    woken: AtomicBool,
}

impl Notices {
    fn take(&self) -> [bool; 2] {
        [&self.changed, &self.woken].map(|notice| notice.swap(false, Ordering::SeqCst))
    }
}

impl Signals for Notices {
    fn changed(&self, _: &'static str) {
        self.changed.store(true, Ordering::SeqCst);
    }
    fn wake_jobs(&self) {
        self.woken.store(true, Ordering::SeqCst);
    }
    fn sharing_dirty(&self) {}
}

fn reference(memory: &Path, steps: &Path) -> Value {
    let output = Command::new("node")
        .arg(fixtures().join("store-reference.mjs"))
        .args([memory, steps])
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Everybody outside: the servers of Jira, the account of the person there, the other people of a
/// project and the models. They answer what the last step `outside` says, and remember what they were asked.
#[derive(Default)]
struct Outside {
    says: Mutex<Value>,
    asked: Mutex<Vec<Value>>,
}

impl Outside {
    fn take(&self, key: &str) -> Option<Value> {
        let mut says = self.says.lock().unwrap();
        let answers = says.get_mut(key)?.as_array_mut()?;
        (!answers.is_empty()).then(|| answers.remove(0))
    }

    fn remember(&self, asked: Value) {
        self.asked.lock().unwrap().push(asked);
    }
}

impl Web for Outside {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        let login = request
            .headers
            .iter()
            .find(|(name, _)| *name == "Authorization");
        self.remember(json!({
            "method": request.method,
            "url": request.url,
            "login": login.map(|(_, value)| value),
            "body": request.body.map(|body| match body {
                WebBody::Json(body) => body.to_serde(),
                WebBody::Form(fields) => json!(fields),
            }),
        }));
        let answer = self.take("web");
        Box::pin(async move {
            let answer = answer.ok_or_else(JobFailure::default)?;
            let headers = answer["headers"].as_object().into_iter().flatten();
            let text = |value: &Value| value.as_str().unwrap().to_owned();
            Ok(WebAnswer {
                status: u16::try_from(answer["status"].as_u64().unwrap()).unwrap(),
                headers: headers
                    .map(|(key, value)| (key.clone(), text(value)))
                    .collect(),
                body: match &answer["body"] {
                    Value::String(body) => body.clone().into_bytes(),
                    body => body.to_string().into_bytes(),
                },
            })
        })
    }
}

impl JiraReader for Outside {
    fn read<'a>(
        &'a self,
        request: JiraRequest,
        pages: &'a dyn JiraPages,
    ) -> Reply<'a, (), JobFailure> {
        self.remember(json!({
            "key": request.key,
            "site": request.site,
            "agent": request.agent,
            "minutes": request.updated_minutes,
        }));
        Box::pin(async move {
            while let Some(page) = self.take("pages") {
                let site = page["site"].as_str().ok_or_else(JobFailure::default)?;
                let issues = page["issues"].as_array().unwrap().iter();
                pages
                    .page(issues.map(JsValue::from).collect(), site)
                    .await?;
            }
            Ok(())
        })
    }
}

impl Forum for Outside {
    fn open(&self) -> bool {
        self.says.lock().unwrap()["closed"] != true
    }
    fn tell<'a>(
        &'a self,
        project: &'a str,
        text: String,
        agent: &'a AgentContext,
    ) -> Reply<'a, ()> {
        let refused = text.contains("refused");
        self.remember(json!({ "project": project, "text": text, "session": agent.session_id }));
        Box::pin(async move {
            match refused {
                true => Err(ContractError::new(403, "no")),
                false => Ok(()),
            }
        })
    }
}

impl Shift for Outside {
    fn turn<'a>(&'a self, version: &'a str, _: &'a AiConfig) -> Reply<'a, Turn> {
        let turn = match self.says.lock().unwrap()["turn"].as_str() {
            Some("done") => Turn::Done,
            Some("theirs") => Turn::Theirs,
            Some(project) => Turn::Ours(vec![Claim {
                project: project.to_owned(),
                key: "key".to_owned(),
                entity: version.to_owned(),
            }]),
            None => Turn::Ours(Vec::new()),
        };
        Box::pin(async { Ok(turn) })
    }
    fn publish(&self, claims: Vec<Claim>) -> Reply<'_, ()> {
        for claim in claims {
            self.remember(json!({ "publish": [claim.project, claim.key, claim.entity] }));
        }
        Box::pin(async { Ok(()) })
    }
}

/// Made of the characters of a text, to tell texts apart.
fn vector(text: &str) -> Vec<f64> {
    let mut vector = [0.25; 8];
    for unit in text.encode_utf16() {
        let more = if (unit >> 3) % 2 == 1 { 1.0 } else { -1.0 };
        vector[usize::from(unit % 8)] += more;
    }
    let size = vector.iter().map(|x: &f64| x * x).sum::<f64>().sqrt();
    vector.iter().map(|x| x / size).collect()
}

impl Infer for Outside {
    fn embed<'a>(
        &'a self,
        config: &'a AiConfig,
        texts: Vec<String>,
        query: bool,
        _: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        let deaf = self.says.lock().unwrap()["deaf"] == true;
        let native = config.embedding_model == NATIVE_EMBEDDING_MODEL;
        self.remember(json!({ "embed": texts, "query": native.then_some(query) }));
        Box::pin(async move {
            match deaf {
                true => Err(JobFailure::default()),
                false => Ok(Embeddings {
                    model: config.embedding_model.clone(),
                    vectors: texts.iter().map(|text| vector(text)).collect(),
                }),
            }
        })
    }

    fn extract<'a>(
        &'a self,
        config: &'a AiConfig,
        asked: &'a Extraction,
        _: &'a Cancel,
    ) -> Reply<'a, Extracted, JobFailure> {
        let messages = json!([
            { "role": "system", "content": asked.system },
            { "role": "user", "content": stringify(&asked.content) },
        ]);
        self.remember(json!({
            "model": config.extraction_model,
            "messages": messages,
            "format": (config.extraction != "deepseek").then(|| asked.schema.to_serde()),
            "stream": false,
        }));
        let answer = self.take("model");
        let provider = match config.extraction.as_str() {
            "deepseek" => "DeepSeek",
            _ => "El modelo local",
        };
        let message = format!(
            "{provider} no respondió a tiempo o cortó la conexión; se reintentará automáticamente."
        );
        // The reference explains the form of these answers.
        let pairs = asked.content.get("pairs").is_some();
        Box::pin(async move {
            let answer = answer.ok_or_else(|| ContractError::new(503, &message))?;
            let answer = match pairs {
                true => serde_json::from_str(&answer.to_string().replace('#', "f")).unwrap(),
                false => answer,
            };
            Ok(Extracted {
                answer,
                usage: Usage {
                    input_tokens: 3.0,
                    output_tokens: 4.0,
                    model: "answered".to_owned(),
                },
            })
        })
    }

    fn pdf_page<'a>(&'a self, file: Vec<u8>, page: u32, cancel: &'a Cancel) -> Reply<'a, PdfPage> {
        Nobody.pdf_page(file, page, cancel)
    }
}

struct World {
    outside: Arc<Outside>,
    store: Store,
    notices: Arc<Notices>,
    projects: Arc<Projects>,
    registry: Registry,
}

/// Keeps what a job says of its progress. The `at`-th time runs `sql`, or stops the job.
struct Heard {
    said: Mutex<Vec<JsValue>>,
    during: Value,
    db: Database,
    stop: CancelHandle,
    cancel: Cancel,
}

impl JobRun for Heard {
    fn progress(&self, value: JsValue) -> Reply<'_, (), JobFailure> {
        let mut said = self.said.lock().unwrap();
        said.push(value);
        let now = self.during["at"] == json!(said.len());
        Box::pin(async move {
            if now && self.during["stop"] == true {
                self.stop.cancel();
            }
            if let Some(query) = self.during["sql"].as_str().filter(|_| now) {
                self.db.query(query.to_owned(), vec![]).await.unwrap();
            }
            Ok(())
        })
    }
    fn cancel(&self) -> &Cancel {
        &self.cancel
    }
    fn check(&self) -> Result<(), JobFailure> {
        match self.cancel.is_cancelled() {
            true => Err(JobFailure::default()),
            false => Ok(()),
        }
    }
}

fn open(memory: &Path) -> World {
    let notices = Arc::new(Notices::default());
    let store = Store::new(context(memory, Arc::new(AllOn), notices.clone()));
    let outside = Arc::new(Outside::default());
    let neighbors = Neighbors {
        forum: outside.clone(),
        shift: outside.clone(),
        jira: Jira {
            web: outside.clone(),
            reader: outside.clone(),
        },
        ..neighbors(outside.clone())
    };
    let projects = Arc::new(Projects::new(store.clone(), neighbors));
    let modules: Vec<Arc<dyn Module>> = vec![
        projects.clone(),
        Arc::new(System::new(store.clone(), None)),
        Arc::new(Skills),
    ];
    let records = Arc::new(store.clone());
    let signals = notices.clone();
    let wake = move || signals.wake_jobs();
    World {
        outside,
        registry: Registry::new(modules, records, Arc::new(AllOn), wake).unwrap(),
        store,
        notices,
        projects,
    }
}

/// Replaces the references of the fixture; the reference program explains their form.
async fn fill(db: &Database, answers: &[Value], value: &Value) -> Option<Value> {
    Some(match value {
        Value::String(text) if text.starts_with('@') => {
            let first = async |query: &str, params| {
                let rows = db.query(query.to_owned(), params).await.unwrap();
                match rows.first().map(|row| row.cells()[0].clone()) {
                    Some(hub_store::Cell::Text(text)) => Some(Value::String(text)),
                    _ => None,
                }
            };
            if let Some(name) = text.strip_prefix("@fixture:") {
                return fixtures().join(name).to_str().map(Value::from);
            }
            if let Some(title) = text.strip_prefix("@title:") {
                let query = "SELECT id FROM entities WHERE title=$1 ORDER BY rid LIMIT 1";
                return first(query, vec![title.into()]).await;
            }
            if let Some(query) = text.strip_prefix("@sql:") {
                return first(query, vec![]).await;
            }
            let (step, field) = text[1..].split_once('.').unwrap();
            return answers[step.parse::<usize>().unwrap()].get(field).cloned();
        }
        Value::Array(items) => {
            let mut filled = Vec::new();
            for item in items {
                filled.push(Box::pin(fill(db, answers, item)).await.unwrap_or_default());
            }
            Value::Array(filled)
        }
        Value::Object(entries) if entries.contains_key("@times") => {
            let times = usize::try_from(entries["@times"][0].as_u64().unwrap()).unwrap();
            match &entries["@times"][1] {
                Value::String(text) => text.repeat(times).into(),
                item => vec![item.clone(); times].into(),
            }
        }
        Value::Object(entries) => {
            let mut filled = serde_json::Map::new();
            for (key, item) in entries {
                if let Some(item) = Box::pin(fill(db, answers, item)).await {
                    filled.insert(key.clone(), item);
                }
            }
            Value::Object(filled)
        }
        other => other.clone(),
    })
}

fn agent(value: &Value) -> AgentContext {
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    AgentContext {
        agent_id: text("agent_id").unwrap(),
        cli_kind: text("cli_kind").unwrap(),
        client: text("client").unwrap(),
        session_id: text("session_id").unwrap(),
        cwd: text("cwd"),
        orca_workspace_id: text("orca_workspace_id"),
    }
}

async fn run(world: &World, step: &str, args: Vec<Value>) -> Result<JsValue, Error> {
    let store = &world.store;
    let arg = |at: usize| args.get(at).cloned();
    let text = |at: usize| arg(at).and_then(|value| value.as_str().map(str::to_owned));
    let (raw, id) = (arg(1), text(0).unwrap_or_default());
    let owned = |id: &str| id.to_owned();
    let scope = |at: usize| Scope(text(at));
    let null = |()| JsValue::Null;
    match step {
        "create" => {
            let created = store.create(arg(0).as_ref(), "tester").await?;
            Ok(created.json())
        }
        "update" => {
            let updated = store.update(&id, raw.as_ref(), "tester").await?;
            Ok(updated.json())
        }
        "ingest" => {
            let index_only = raw == Some(Value::Bool(true));
            let imported = store.ingest(arg(0).as_ref(), "tester", index_only).await?;
            Ok(imported.json())
        }
        "list" => {
            let input = serde_json::from_value(args[0].clone()).unwrap();
            let scope = scope(1);
            store
                .read(move |sql| listing::list(sql, &input, &scope))
                .await
        }
        "detail" => {
            let scope = (raw == Some(Value::Bool(true))).then(|| scope(2));
            store
                .read(move |sql| listing::detail(sql, &id, scope.as_ref()))
                .await
        }
        "fragments" => {
            let input = serde_json::from_value(raw.unwrap()).unwrap();
            store
                .read(move |sql| listing::fragments(sql, &id, &input, &Scope::default()))
                .await
        }
        "link" => {
            let raw = arg(0);
            store
                .change(move |sql| entities::link(sql, raw.as_ref(), "tester"))
                .await
        }
        "unlink" => {
            store
                .change(move |sql| entities::unlink(sql, &id, "tester"))
                .await
        }
        "assign" => {
            let projects: Vec<String> = serde_json::from_value(raw.unwrap()).unwrap();
            let speaker = arg(2).map(|person| person.as_str().map(owned));
            store
                .change(move |sql| {
                    let speaker = speaker.as_ref().map(Option::as_deref);
                    sources::assign_fragment(sql, &id, &projects, speaker, "tester")
                })
                .await
        }
        "add" => {
            store
                .change(move |sql| records::add(sql, &id, raw.as_ref(), "manual"))
                .await
        }
        "change" => {
            store
                .change(move |sql| records::update(sql, &id, raw.as_ref(), "user"))
                .await
        }
        "records" => {
            let number = |at: usize| args[at].as_i64().unwrap();
            let (limit, offset, filter) = (number(1), number(2), JsValue::from(&args[3]));
            store
                .read(move |sql| records::list(sql, &id, limit, offset, filter))
                .await
        }
        "archive" => match args[0].as_str() {
            Some(id) => Ok(store.set_archived(id, raw.as_ref()).await?.0),
            // The only step with an id that is not a text.
            None => Err(entities_error(&args[0])),
        },
        "original" => {
            let directory = store.context.directory.clone();
            store
                .read(move |sql| sources::original(sql, &directory, &id))
                .await
        }
        "merge" => {
            let into = text(1).unwrap();
            store
                .change(move |sql| people::merge_people(sql, &id, &into, "tester", "manual"))
                .await
                .map(null)
        }
        "settle" => {
            let settled = store.change(people::settle_identity_proposals).await?;
            Ok(JsValue::Number(settled as f64))
        }
        "call" => {
            let call = Call {
                operation: id,
                raw: raw.as_ref().map(JsValue::from),
                input: Value::Null,
                caller: Caller {
                    actor: text(2).unwrap(),
                    agent: arg(3).as_ref().map(agent),
                },
                scope: Scope::default(),
                cancel: Cancel::never(),
            };
            Ok(world.registry.call(call).await?)
        }
        "sql" => {
            let work =
                move |sql: &hub_store::Transaction<'_>| Ok(sql.query(&id, &[]).map(|_| ())?);
            write(&store.context.db, work).await.map(null)
        }
        "rows" => {
            let work = move |sql: &hub_store::Transaction<'_>| jsons(&sql.query(&id, &[])?);
            store.read(work).await
        }
        "outside" => {
            *world.outside.says.lock().unwrap() = args[0].clone();
            Ok(JsValue::Null)
        }
        "asked" => {
            let asked = std::mem::take(&mut *world.outside.asked.lock().unwrap());
            Ok(JsValue::from(&Value::Array(asked)))
        }
        "secret" => {
            let secret = Secret::new(JsValue::from(&args[1]));
            Ok(store
                .context
                .vault
                .save(&id, &secret)
                .map(|()| JsValue::Null)?)
        }
        "refresh" => {
            let jira = Jira {
                web: world.outside.clone(),
                reader: world.outside.clone(),
            };
            let minutes = args[1]
                .as_u64()
                .map(|minutes| u32::try_from(minutes).unwrap());
            let done = jira::refresh(store, &jira, &id, "assistant", minutes).await;
            Ok(js(done?))
        }
        "tidy" => {
            let (said, end) = work(world, "tidy_memory", &args).await;
            end.map(|_| said)
        }
        "job" => {
            let (said, end) = work(world, &id, &args[1..]).await;
            let end = match end.map_err(ContractError::from) {
                Ok(JobEnd::Completed) => ("end", js("done")),
                Ok(JobEnd::Later(_)) => ("end", js("waiting")),
                Err(error) => {
                    let message = match error.status {
                        500 => "error interno",
                        _ => error.message.as_str(),
                    };
                    let told = vec![js(f64::from(error.status)), js(message)];
                    ("refused", JsValue::Array(told))
                }
            };
            Ok(object([("seen", said), end]))
        }
        other => panic!("{other}"),
    }
}

/// What a job of `kind` told of itself, and how it ended. After its payload comes what happens
/// while it works.
async fn work(world: &World, kind: &str, args: &[Value]) -> (JsValue, Result<JobEnd, Error>) {
    let job = Job {
        id: "job-1".to_owned(),
        kind: kind.to_owned(),
        payload: JsValue::from(&args[0]),
        attempts: 1,
        max_attempts: 5,
    };
    let (stop, cancel) = Cancel::pair();
    let heard = Heard {
        said: Mutex::default(),
        during: args.get(1).cloned().unwrap_or_default(),
        db: world.store.context.db.clone(),
        stop,
        cancel,
    };
    let end = world.projects.run_job(&job, &heard).await;
    let end = end.map_err(|failure| match failure.error {
        Some(error) => (*error).into(),
        None => Error::Store(hub_store::Error::rejected("stopped")),
    });
    (JsValue::Array(heard.said.into_inner().unwrap()), end)
}

fn entities_error(id: &Value) -> Error {
    hub_contracts::memory::ID
        .parse(Some(id))
        .unwrap_err()
        .into()
}

/// The two of a pair come in the order of their ids.
fn pair_in_order(pair: &mut Value) -> (String, String) {
    let title = |pair: &Value, key: &str| pair[key].as_str().unwrap().to_owned();
    let titles = |pair: &Value| (title(pair, "first_title"), title(pair, "second_title"));
    let (first, second) = titles(pair);
    if first > second {
        for (one, other) in [("first_id", "second_id"), ("first_title", "second_title")] {
            let (one, other) = (pair[one].take(), [other, one].map(str::to_owned));
            let [other, own] = other;
            pair[own] = pair[other.as_str()].take();
            pair[other] = one;
        }
    }
    titles(pair)
}

/// Several queries read the projects in the order of their ids, which are random.
fn in_order(value: &mut Value, names: &mut Names) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| in_order(item, names)),
        Value::Object(entries) => {
            for (key, item) in entries {
                in_order(item, names);
                if let ("related_memories", Value::Array(pairs)) = (key.as_str(), &mut *item) {
                    pairs.sort_by_cached_key(|pair| pair_in_order(&mut pair.clone()));
                    pairs.iter_mut().for_each(|pair| drop(pair_in_order(pair)));
                }
                if let ("references" | "retained", Value::Array(links)) = (key.as_str(), &mut *item)
                {
                    links.sort_by_key(|link| names.replace(link));
                }
                if let (true, Value::Array(projects)) = (key == "project_ids", item) {
                    projects.sort_by_key(|project| names.replace(project));
                }
            }
        }
        _ => {}
    }
}

/// Ids, digests and times by their order of appearance. The times of the fixture are of 2025.
struct Names {
    pattern: Regex,
    seen: HashMap<String, usize>,
}

impl Names {
    fn new() -> Self {
        let pattern = "[0-9a-f]{64}|[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}|\
                       20(?!25)\\d\\d-\\d\\d-\\d\\dT[\\d:.]+(?:Z|-03:00)";
        Self {
            pattern: Regex::new(pattern).unwrap(),
            seen: HashMap::new(),
        }
    }

    fn answer(&mut self, value: &Value) -> String {
        let mut value = value.clone();
        in_order(&mut value, self);
        self.replace(&value)
    }

    fn replace(&mut self, value: &Value) -> String {
        let text = stringify(&JsValue::from(value));
        let mut replaced = String::new();
        let mut last = 0;
        for found in self.pattern.find_iter(&text) {
            let name = &text[found.range()];
            replaced += &text[last..found.start()];
            replaced += &if name.contains('T') {
                "<time>".to_owned()
            } else {
                let next = self.seen.len();
                format!("<{}>", self.seen.entry(name.to_owned()).or_insert(next))
            };
            last = found.end();
        }
        replaced + &text[last..]
    }
}

/// Both from a little before their first difference.
fn apart(ours: &str, theirs: &str) -> String {
    let both = ours.chars().zip(theirs.chars());
    let start = both.take_while(|(a, b)| a == b).count().saturating_sub(80);
    let part = |text: &str| text.chars().skip(start).take(400).collect::<String>();
    format!("  here  {}\n  1.0.3 {}", part(ours), part(theirs))
}

async fn tables(db: &Database) -> Value {
    let mut tables = serde_json::Map::new();
    for table in TABLES {
        let query = format!("SELECT * FROM {table} ORDER BY rowid");
        let rows = db.query(query, vec![]).await.unwrap();
        tables.insert(table.to_owned(), jsons(&rows).unwrap().to_serde());
    }
    Value::Object(tables)
}

/// Every original is named after what it holds, and its version records the key of its content.
async fn check_originals(store: &Store) {
    let query = "SELECT content_hash,original_path,metadata->>'content_key' AS key FROM versions";
    let rows = store.context.db.query(query, vec![]).await.unwrap();
    assert!(rows.len() > 4);
    for row in rows {
        let path = row.text("original_path").unwrap();
        let file = sources::originals(&store.context.directory).join(path);
        let text = std::fs::read_to_string(&file).unwrap();
        let original = hub_js::parse(&text).unwrap();
        assert_eq!(canonical(&original), text);
        assert_eq!(hash(&original), row.text("content_hash").unwrap());
        let part = |key: &str| (key.into(), original.get(key).unwrap().clone());
        let key = hash(&JsValue::Object(vec![part("kind"), part("fragments")]));
        assert_eq!(key, row.text("key").unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}

async fn steps(world: &World, steps: &[Value]) -> (Vec<Value>, Vec<[bool; 2]>) {
    let (mut answers, mut notices) = (Vec::new(), Vec::new());
    for step in steps {
        // The lists are ordered by times of one millisecond, which Windows moves in steps of 16.
        let apart = if cfg!(windows) { 20 } else { 2 };
        tokio::time::sleep(Duration::from_millis(apart)).await;
        let step = step.as_array().unwrap();
        let mut args = Vec::new();
        for arg in &step[1..] {
            let filled = fill(&world.store.context.db, &answers, arg).await;
            args.push(filled.unwrap_or_default());
        }
        world.notices.take();
        let answer = run(world, step[0].as_str().unwrap(), args).await;
        answers.push(match answer {
            Ok(answer) => answer.to_serde(),
            Err(error) => match ContractError::from(error) {
                error if error.status != 500 => {
                    json!({ "refused": [error.status, error.message] })
                }
                _ => json!({ "refused": [500, "error interno"] }),
            },
        });
        notices.push(world.notices.take());
    }
    (answers, notices)
}

/// The changes of which 1.0.3 says nothing.
const UNTOLD: [&str; 27] = [
    "save_task",
    "sync_tasks",
    "write_note",
    "finish_notes",
    "add",
    "add_record",
    "assign",
    "change",
    "create_rule",
    "delete_entity",
    "infer_identities",
    "manage_memory",
    "merge",
    "merge_people",
    "merge_projects",
    "save_project_company",
    "rebuild_embeddings",
    "reprocess",
    "review_duplicate",
    "review_project_suggestion",
    "settle",
    "tidy",
    "tidy_memory",
    "unlink",
    "unlink_entities",
    "update_record",
    "update_rule",
];

/// Runs a fixture with both and compares every answer and the memories they leave, which stay in
/// `theirs` and `ours`.
async fn compare(name: &str) -> (PathBuf, Vec<Value>) {
    let id = std::process::id();
    let directory = std::env::temp_dir().join(format!("hub-memory-{name}-{id}"));
    let (theirs, ours) = (directory.join("theirs"), directory.join("ours"));
    for memory in [&theirs, &ours] {
        std::fs::create_dir_all(memory).unwrap();
    }
    let file = fixtures().join(format!("{name}-steps.json"));
    let fixture: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let expected = reference(&theirs, &file);
    let world = open(&ours);
    let (answers, notices) = steps(&world, &fixture).await;

    // The clock of Windows moves every 16 ms: what changes sooner keeps its date.
    let dated = |answer: String| match cfg!(windows) {
        true => answer.replace("\"moved\":0", "\"moved\":1"),
        false => answer,
    };
    let (mut left, mut right) = (Names::new(), Names::new());
    let mut different = Vec::new();
    for (at, step) in fixture.iter().enumerate() {
        let ours = dated(left.answer(&answers[at]));
        let theirs = dated(right.answer(&expected["answers"][at]));
        if ours != theirs {
            different.push(format!("{at} {step}\n{}", apart(&ours, &theirs)));
        }
        let (ours, theirs) = (notices[at], &expected["notices"][at]);
        let name = step[if step[0] == "call" { 1 } else { 0 }].as_str();
        let refused = answers[at].get("refused").is_some();
        let more = !refused && name.is_some_and(|name| UNTOLD.contains(&name));
        if (0..2).any(|notice| ours[notice] != (theirs[notice] == true) && !(ours[notice] && more))
        {
            let step: String = step.to_string().chars().take(200).collect();
            different.push(format!("{at} {step}\n  notices {ours:?} and {theirs}"));
        }
    }
    let database = tables(&world.store.context.db).await;
    for table in TABLES {
        let rows = |tables: &Value| tables[table].as_array().unwrap().clone();
        let (ours, theirs) = (rows(&database), rows(&expected["tables"]));
        if ours.len() != theirs.len() {
            different.push(format!("{table}: {} and {} rows", ours.len(), theirs.len()));
        }
        let named = |rows: &[Value], names: &mut Names| -> Vec<String> {
            let name = |row| match table {
                "changes" => names.answer(row),
                _ => names.replace(row),
            };
            rows.iter().map(name).collect()
        };
        let (mut ours, mut theirs) = (named(&ours, &mut left), named(&theirs, &mut right));
        if table == "fragment_projects" {
            ours.sort();
            theirs.sort();
        }
        for (ours, theirs) in ours.iter().zip(&theirs) {
            if ours != theirs {
                different.push(format!("{table}\n{}", apart(ours, theirs)));
            }
        }
    }
    let kept = |memory: &Path| std::fs::read_dir(memory.join("originals")).unwrap().count();
    if kept(&ours) != kept(&theirs) {
        different.push(format!("{} and {} originals", kept(&ours), kept(&theirs)));
    }
    assert!(different.is_empty(), "{}", different.join("\n"));
    check_originals(&world.store).await;
    world.store.context.db.close();
    (directory, fixture)
}

#[tokio::test]
async fn the_same_calls_leave_the_same_memory_as_1_0_3() {
    let (directory, _) = compare("operations").await;
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn the_same_work_on_the_projects_leaves_the_same_memory_as_1_0_3() {
    let (directory, _) = compare("projects").await;
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn the_same_tasks_and_notes_leave_the_same_memory_as_1_0_3() {
    let (directory, _) = compare("work").await;
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn the_same_merges_and_drafts_leave_the_same_memory_as_1_0_3() {
    let (directory, _) = compare("merge").await;
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn the_same_processing_leaves_the_same_memory_as_1_0_3() {
    let (directory, _) = compare("process").await;
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn the_same_changes_leave_the_same_memory_as_1_0_3() {
    let (directory, fixture) = compare("store").await;
    // The content each one stored is the current one for the other, which adds no version.
    let known = |step: &&Value| {
        let text = step.to_string();
        let repeated = ["@", "google", "slack"]
            .iter()
            .any(|part| text.contains(part));
        step[0] == "ingest" && !repeated
    };
    let again: Vec<Value> = fixture.iter().filter(known).cloned().collect();
    let file = directory.join("again.json");
    std::fs::write(&file, serde_json::to_vec(&again).unwrap()).unwrap();
    let world = open(&directory.join("theirs"));
    check_originals(&world.store).await;
    let (here, _) = steps(&world, &again).await;
    world.store.context.db.close();
    let there = reference(&directory.join("ours"), &file);
    let mut unchanged = 0;
    for (ours, theirs) in here.iter().zip(there["answers"].as_array().unwrap()) {
        assert_eq!(ours["refused"], theirs["refused"]);
        if ours["refused"].is_null() {
            let duplicates = (&ours["duplicate"], &theirs["duplicate"]);
            assert_eq!(duplicates, (&true.into(), &true.into()));
            unchanged += 1;
        }
    }
    assert!(unchanged >= 8, "{unchanged}");
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn one_hub_takes_the_facts_of_a_shared_source_and_publishes_them() {
    let id = std::process::id();
    let directory = std::env::temp_dir().join(format!("hub-memory-shift-{id}"));
    std::fs::create_dir_all(&directory).unwrap();
    let world = open(&directory);
    let source = json!({ "kind": "note", "external_id": "a", "title": "A", "text": "Hola" });
    let source = world.store.ingest(Some(&source), "tester", false);
    let version = source.await.unwrap().version_id;
    let config = r#"{"extraction":"ollama","extraction_model":"m"}"#;
    let query = "INSERT INTO settings(key,value) VALUES('ai',$1)";
    let db = &world.store.context.db;
    db.query(query, vec![config.into()]).await.unwrap();
    let process = async |says: Value, more: Value| {
        *world.outside.says.lock().unwrap() = says;
        let mut payload = json!({ "version_id": version });
        let asked = payload.as_object_mut().unwrap();
        asked.extend(more.as_object().unwrap().clone());
        let (said, end) = work(&world, "process", &[payload]).await;
        let asked = std::mem::take(&mut *world.outside.asked.lock().unwrap());
        let published = asked
            .into_iter()
            .filter(|asked| asked["publish"].is_array());
        (said.to_serde(), end.ok(), published.collect::<Vec<Value>>())
    };

    let (said, end, published) = process(json!({ "turn": "theirs" }), json!({})).await;
    assert_eq!(said, json!([{ "stage": "waiting_for_peer" }]));
    assert_eq!(end, Some(JobEnd::Later(Duration::from_secs(30))));
    assert!(published.is_empty());

    // It broke before the facts.
    let ours = json!({ "turn": "project" });
    let (_, end, published) = process(ours, json!({})).await;
    assert_eq!((end, published.len()), (None, 0));

    let ours = json!({ "turn": "project", "model": [{ "facts": [] }] });
    let (_, end, published) = process(ours.clone(), json!({})).await;
    assert_eq!(end, Some(JobEnd::Completed));
    let claim = json!({ "publish": ["project", "key", version] });
    assert_eq!(published, [claim]);

    // What the person asks for again is only of this hub.
    let (_, end, published) = process(ours, json!({ "force": true })).await;
    assert_eq!((end, published.len()), (Some(JobEnd::Completed), 0));
    world.store.context.db.close();
    std::fs::remove_dir_all(directory).unwrap();
}

/// 1.0.3 answers an internal error to each of these.
#[tokio::test]
async fn a_repeated_quote_and_an_issue_without_its_site_are_saved() {
    let id = std::process::id();
    let directory = std::env::temp_dir().join(format!("hub-memory-refused-{id}"));
    std::fs::create_dir_all(&directory).unwrap();
    let world = open(&directory);
    let call = async |operation: &str, input: Value| {
        let args = vec![json!(operation), input, json!("user")];
        run(&world, "call", args).await.unwrap().to_serde()
    };
    let rows = async |query: &str| {
        let rows = run(&world, "rows", vec![json!(query)]).await.unwrap();
        rows.to_serde()
    };

    let source = json!({ "kind": "note", "external_id": "a", "title": "A", "text": "Hola" });
    call("import_source", source).await;
    let quoted = rows("SELECT id FROM fragments").await[0]["id"].clone();
    let memory = json!({
        "key": "k", "title": "K", "text": "Dicho", "evidence_ids": [quoted, quoted],
    });
    let saved = call("remember", memory).await;
    let kept = rows("SELECT entity_id,fragment_id FROM evidence").await;
    let evidence = json!([{ "entity_id": saved["entity_id"], "fragment_id": quoted }]);
    assert_eq!(kept, evidence);

    let project = json!({ "kind": "project", "title": "P", "data": { "jira_project_key": "P" } });
    call("create_entity", project).await;
    let issue = |summary: &str, site: bool| {
        let mut issue = json!({ "key": "P-1", "summary": summary, "status": "To Do" });
        if site {
            issue["url"] = json!("https://a.atlassian.net/browse/P-1");
        }
        json!({ "issues": [issue] })
    };
    let mirrored = "SELECT title,external_site FROM tasks ORDER BY external_site";
    call("sync_tasks", issue("Con sitio", true)).await;
    call("sync_tasks", issue("Sin sitio", false)).await;
    let both = call("sync_tasks", issue("Con sitio, después", true)).await;
    assert_eq!(both["updated"], 1);
    let expected = json!([
        { "title": "Sin sitio", "external_site": "" },
        { "title": "Con sitio, después", "external_site": "https://a.atlassian.net" },
    ]);
    assert_eq!(rows(mirrored).await, expected);
    world.store.context.db.close();
    std::fs::remove_dir_all(directory).unwrap();
}
