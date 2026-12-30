//! The shared sources, tables and tasks against `sharing/` of 1.0.3, over synthetic memories.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{AllOn, context};
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date};
use hub_memory::ai::AiConfig;
use hub_memory::sharing::operations::Sharing;
use hub_memory::sharing::projects::Book;
use hub_memory::sharing::publications::{apply_pending, sync_sources};
use hub_memory::sharing::{Claim, Forum as _, Shift as _, Turn};
use hub_memory::sql::{json as row_json, write};
use hub_memory::store::Store;
use hub_memory::{
    AgentContext, Call, Caller, Cancel, Error, Module as _, Scope, Signals, SystemClock,
};
use hub_memory::{Clock as _, Context, Switches};
use hub_store::Secret;
use serde_json::{Map, Value, json};

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

/// One case: its memory and what runs over it.
struct World {
    context: Context,
    store: Store,
    sharing: Sharing,
    project: String,
}

/// Who the received documents come from.
fn maintainer() -> String {
    let seed = hub_contracts::Secret::new(URL_SAFE_NO_PAD.encode([2_u8; 32]));
    let found = hub_net::identity(Some(seed), "maintainer").unwrap();
    found.public().id.clone()
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

fn agent(value: &Value) -> Option<AgentContext> {
    value.is_object().then(|| AgentContext {
        agent_id: text(value, "agent_id"),
        cli_kind: text(value, "cli_kind"),
        client: text(value, "client"),
        session_id: text(value, "session_id"),
        cwd: None,
        orca_workspace_id: None,
    })
}

impl World {
    async fn book<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Book<'_, '_>, &Path) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let (vault, now) = (self.context.vault.clone(), SystemClock.now_ms());
        let directory = self.context.directory.clone();
        self.store
            .with_originals(move |store| {
                hub_memory::sql::write_blocking(&store.context.db, move |sql| {
                    let book = Book {
                        sql,
                        vault: &vault,
                        now_ms: now,
                    };
                    work(&book, &directory)
                })
            })
            .await
    }

    async fn query(&self, query: String) -> Result<Vec<Value>, Error> {
        write(&self.context.db, move |sql| {
            let mut rows = Vec::new();
            for row in sql.query(&query, &[])? {
                rows.push(row_json(&row)?.to_serde());
            }
            Ok(rows)
        })
        .await
    }

    /// The id of an entity: as it is, or the one a shared item points to.
    async fn entity(&self, value: &Value) -> Result<String, Error> {
        if let Some(id) = value.as_str() {
            return Ok(id.to_owned());
        }
        let item = text(value, "item");
        let query = format!(
            "SELECT entity_id AS id FROM shared_items WHERE item_key='{item}' UNION ALL SELECT \
             local_id FROM shared_objects WHERE item_key='{item}'"
        );
        let rows = self.query(query).await?;
        let missing = || uuid::Uuid::new_v4().to_string();
        Ok(rows.first().map_or_else(missing, |row| text(row, "id")))
    }

    async fn answer(&self, step: &Value, answers: &[Value]) -> Result<Value, Error> {
        let project = self.project.clone();
        let event = |value: &Value| match value.as_str() {
            Some(id) => id.to_owned(),
            None => {
                let of = value["of"].as_u64().unwrap() as usize;
                text(&answers[of]["ok"], "event_id")
            }
        };
        if let Some(document) = step.get("receive") {
            let document = JsValue::from(document);
            let from = maintainer();
            let stored = self
                .book(move |book, _| book.receive(&document, &from, None))
                .await?;
            return Ok(json!({ "duplicate": !stored }));
        }
        if step.get("apply").is_some() {
            return Ok(json!(apply_pending(&self.store).await?));
        }
        if let Some(asked) = step.get("source") {
            let entity = self.entity(&asked["entity"]).await?;
            let key = asked["key"].as_str().map(str::to_owned);
            let by = agent(&asked["agent"]);
            let found = self.book(move |book, directory| {
                book.source(directory, &project, &entity, key.as_deref(), by.as_ref())
            });
            return Ok(found.await?.to_serde());
        }
        if let Some(asked) = step.get("publish") {
            let entity = self.entity(&asked["entity"]).await?;
            let key = asked["key"].as_str().map(str::to_owned);
            let by = agent(&asked["agent"]);
            let done = self.book(move |book, directory| {
                let key = key.as_deref();
                book.publish(directory, &project, &entity, key, by.as_ref(), None)
            });
            return Ok(done.await?.to_serde());
        }
        if let Some(asked) = step.get("resolve") {
            let (key, chosen) = (text(asked, "key"), event(&asked["event"]));
            let by = agent(&asked["agent"]);
            let done = self.book(move |book, directory| {
                book.resolve(directory, &project, &key, &chosen, by.as_ref())
            });
            return Ok(done.await?.0.to_serde());
        }
        if step.get("publications").is_some() {
            let found = self.book(move |book, _| book.publications(&project));
            return Ok(found.await?.to_serde());
        }
        if let Some(key) = step.get("contributors") {
            let key = key.as_str().unwrap().to_owned();
            let found = self.book(move |book, _| book.contributors(&project, &key));
            return Ok(found.await?.to_serde());
        }
        if let Some(asked) = step.get("version") {
            let id = event(asked);
            let found = self.book(move |book, _| book.version(&project, &id));
            return Ok(found.await?.to_serde());
        }
        if let Some(asked) = step.get("sync") {
            let only = asked["project"].as_str();
            let limit = asked["limit"].as_u64().unwrap() as usize;
            let done = sync_sources(&self.store, only, limit).await?;
            return Ok(json!({ "published": done.published, "retry": done.retry_at.is_some() }));
        }
        if step.get("pending").is_some() {
            let found = self.book(move |book, _| book.pending_sources(&project));
            return Ok(found.await?.to_serde());
        }
        if let Some(asked) = step.get("turn") {
            let config = AiConfig {
                extraction: text(&asked["config"], "extraction"),
                extraction_model: text(&asked["config"], "extraction_model"),
                extraction_reasoning_effort: text(&asked["config"], "extraction_reasoning_effort"),
                ..AiConfig::default()
            };
            let turn = self.sharing.turn(&text(asked, "version"), &config).await?;
            return Ok(match turn {
                Turn::Theirs => json!({ "theirs": true }),
                Turn::Done => json!({ "done": true }),
                Turn::Ours(claims) => {
                    let claim = |c: &Claim| json!({ "project_id": c.project, "key": c.key, "entity_id": c.entity });
                    json!({ "ours": claims.iter().map(claim).collect::<Vec<_>>() })
                }
            });
        }
        if let Some(of) = step.get("finish") {
            let work = &answers[of.as_u64().unwrap() as usize]["ok"]["ours"];
            let claim = |work: &Value| Claim {
                project: text(work, "project_id"),
                key: text(work, "key"),
                entity: text(work, "entity_id"),
            };
            let claims = work.as_array().unwrap().iter().map(claim).collect();
            self.sharing.publish(claims).await?;
            return Ok(Value::Null);
        }
        if let Some(asked) = step.get("tool") {
            return self.tool(asked).await;
        }
        if let Some(asked) = step.get("notice") {
            let raw = JsValue::from(&asked["raw"]);
            let result = JsValue::from(&asked["result"]);
            let by = agent(&asked["agent"]);
            let operation = text(asked, "operation");
            let notice = self
                .sharing
                .collaboration_notice(&operation, Some(&raw), &result, by.as_ref())
                .await?;
            return Ok(notice.map_or(Value::Null, |notice| notice.to_serde()));
        }
        if let Some(asked) = step.get("tell") {
            let by = agent(&asked["agent"]).unwrap();
            let said = text(asked, "text");
            self.sharing.tell(&self.project, said, &by).await?;
            return Ok(Value::Null);
        }
        if step.get("restored").is_some() {
            let pending = Secret::new(JsValue::Bool(true));
            self.context.vault.save("p2p-reconcile-pending", &pending)?;
            return Ok(Value::Null);
        }
        if step.get("open").is_some() {
            return Ok(json!(self.sharing.open()));
        }
        if let Some(query) = step.get("sql") {
            self.query(query.as_str().unwrap().to_owned()).await?;
            return Ok(Value::Null);
        }
        panic!("unknown step: {step}")
    }

    /// The input is validated as the registry does before the module sees the call.
    async fn tool(&self, asked: &Value) -> Result<Value, Error> {
        let name = text(asked, "name");
        let found = self.sharing.operations().iter().find(|o| o.name == name);
        let raw = &asked["input"];
        let input = found.unwrap().input.unwrap().parse(Some(raw))?;
        let by = agent(&asked["agent"]);
        let actor = if by.is_some() { "mcp" } else { "user" };
        let call = Call {
            operation: name,
            raw: Some(JsValue::from(raw)),
            input,
            caller: Caller {
                actor: actor.into(),
                agent: by,
            },
            scope: Scope::default(),
            cancel: Cancel::never(),
        };
        let answer = self.sharing.call(call).await.map_err(Error::Refused)?;
        Ok(answer.to_serde())
    }

    async fn state(&self, queries: &Map<String, Value>) -> Value {
        let mut tables = Map::new();
        for (name, query) in queries {
            let rows = self
                .query(query.as_str().unwrap().to_owned())
                .await
                .unwrap();
            tables.insert(name.clone(), Value::Array(rows));
        }
        Value::Object(tables)
    }
}

/// What differs between two runs of the same steps: new ids and instants.
struct Masks {
    known: BTreeSet<String>,
    events: BTreeSet<String>,
    now: i64,
}

const RECENT_MS: i64 = 40 * 86_400_000;

fn is_uuid(text: &str) -> bool {
    text.len() == 36 && uuid::Uuid::parse_str(text).is_ok()
}

impl Masks {
    fn text(&self, text: &str) -> Value {
        if (text.starts_with('{') || text.starts_with('['))
            && let Ok(inner) = serde_json::from_str::<Value>(text)
        {
            return self.value(&inner);
        }
        if parse_date(text).is_some_and(|at| (at - self.now).abs() < RECENT_MS) {
            return json!("<time>");
        }
        let mut masked = text.to_owned();
        for event in &self.events {
            masked = masked.replace(event.as_str(), "<event>");
        }
        let start = masked.len().checked_sub(36);
        if let Some(tail) = start.and_then(|at| masked.get(at..))
            && is_uuid(tail)
            && !self.known.contains(tail)
        {
            masked.truncate(masked.len() - 36);
            masked.push_str("<new>");
        }
        Value::String(masked)
    }

    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => self.text(text),
            Value::Array(items) => {
                // Lists ordered by event id: the random ones go last, the fixed ones keep
                // their order.
                let mut items: Vec<Value> = items.iter().map(|i| self.value(i)).collect();
                items.sort_by_key(|item| item["id"] == "<event>" || item["event_id"] == "<event>");
                Value::Array(items)
            }
            Value::Object(entries) => {
                let entry = |(key, value): (&String, &Value)| {
                    let sealed = key.ends_with("_body") && !value.is_null();
                    let masked = if sealed {
                        json!("<sealed>")
                    } else {
                        self.value(value)
                    };
                    (key.clone(), masked)
                };
                Value::Object(entries.iter().map(entry).collect())
            }
            other => other.clone(),
        }
    }

    fn answer(&self, answer: &Value) -> BTreeMap<String, Value> {
        let mut compared = BTreeMap::new();
        for key in ["ok", "error"] {
            if let Some(found) = answer.get(key) {
                compared.insert(key.to_owned(), self.value(found));
            }
        }
        for (table, rows) in answer["state"].as_object().unwrap() {
            let mut rows: Vec<String> = rows
                .as_array()
                .unwrap()
                .iter()
                .map(|row| self.value(row).to_string())
                .collect();
            rows.sort();
            compared.insert(table.clone(), json!(rows));
        }
        compared
    }
}

/// Every event of either run that the reference did not write into the cases.
fn random_events(answers: &[Value], fixed: &BTreeSet<String>) -> BTreeSet<String> {
    answers
        .iter()
        .filter_map(|answer| answer["state"]["events"].as_array())
        .flatten()
        .map(|row| text(row, "id"))
        .filter(|id| !fixed.contains(id))
        .collect()
}

fn sort_facts(compared: &mut BTreeMap<String, Value>) {
    if let Some(Value::Array(facts)) = compared.get_mut("ok").and_then(|ok| ok.get_mut("facts")) {
        facts.sort_by_key(ToString::to_string);
    }
}

fn scratch() -> PathBuf {
    let name = format!("hub-publications-{}", uuid::Uuid::new_v4());
    let directory = std::env::temp_dir().join(name);
    fs::create_dir_all(&directory).unwrap();
    directory.canonicalize().unwrap()
}

fn open(directory: &Path, who: u8, name: &str, project: &str) -> World {
    let context = context(directory, Arc::new(AllOn), Arc::new(Quiet));
    let seed = URL_SAFE_NO_PAD.encode([who + 1; 32]);
    let stored = Secret::new(JsValue::from(&json!({ "seed": seed, "name": name })));
    context.vault.save("sharing-identity", &stored).unwrap();
    let store = Store::new(context.clone());
    World {
        sharing: Sharing::new(store.clone()),
        project: project.to_owned(),
        context,
        store,
    }
}

fn reference(directory: &Path) -> Value {
    common::reference("publications-reference.mjs", &[directory]);
    let written = fs::read_to_string(directory.join("cases.json")).unwrap();
    parse(&written).unwrap().to_serde()
}

fn refusal(error: Error) -> Value {
    match error {
        Error::Refused(error) if error.status < 500 || error.status == 503 => {
            json!([error.status, error.message])
        }
        _ => json!([500, ""]),
    }
}

struct SharingOff;

impl Switches for SharingOff {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Sharing
    }
    fn collaboration(&self) -> bool {
        true
    }
}

/// With the module off the source is of this hub, although its extraction is already published.
async fn turns_while_off(directory: &Path, written: &Value) {
    let cases = written["cases"].as_array().unwrap();
    let index = cases
        .iter()
        .position(|case| case["name"] == "takes turns")
        .unwrap();
    let asked = &cases[index]["steps"][6]["turn"];
    assert_eq!(cases[index]["expected"][6]["ok"], json!({ "done": true }));
    let memory = directory.join(format!("case-{index}")).join("memory");
    let context = context(&memory, Arc::new(SharingOff), Arc::new(Quiet));
    let sharing = Sharing::new(Store::new(context));
    let config = AiConfig {
        extraction: text(&asked["config"], "extraction"),
        extraction_model: text(&asked["config"], "extraction_model"),
        ..AiConfig::default()
    };
    let turn = sharing
        .turn(&text(asked, "version"), &config)
        .await
        .unwrap();
    assert_eq!(turn, Turn::Ours(Vec::new()));
}

/// What 1.0.3 makes of the sources, the table and the tasks published from here.
async fn contributed_back(directory: &Path, written: &Value) -> Value {
    let project = text(written, "project");
    let mut documents = Vec::new();
    let cases = written["cases"].as_array().unwrap();
    for (index, case) in cases.iter().enumerate() {
        let name = text(case, "name");
        if !name.starts_with("publishes ") || name.ends_with("receives after") {
            continue;
        }
        let memory = directory.join(format!("case-{index}")).join("memory");
        let world = open(&memory, 0, "owner", &project);
        let query = "SELECT document FROM shared_events ORDER BY seq";
        let rows = world.query(query.to_owned()).await.unwrap();
        documents.extend(rows.into_iter().map(|row| row["document"].clone()));
    }
    let seed = hub_contracts::Secret::new(URL_SAFE_NO_PAD.encode([1_u8; 32]));
    let owner = hub_net::identity(Some(seed), "owner").unwrap();
    let file = directory.join("back.json");
    let sent = json!({ "team": written["team"], "via": owner.public().id, "documents": documents });
    fs::write(&file, sent.to_string()).unwrap();
    let program = "publications-reference.mjs";
    let answer = common::reference(program, &[Path::new("accept"), &file]);
    serde_json::from_slice(&answer).unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_publication_that_fails_halfway_stays_pending_until_it_is_applied() {
    let directory = scratch();
    let written = reference(&directory);
    let cases = written["cases"].as_array().unwrap();
    let index = cases
        .iter()
        .position(|case| case["name"] == "materializes a source")
        .unwrap();
    let memory = directory.join("retried");
    copy_tree(
        &directory.join(format!("case-{index}")).join("memory"),
        &memory,
    );
    let world = open(&memory, 0, "owner", &text(&written, "project"));
    let steps = cases[index]["steps"].as_array().unwrap();
    for step in steps.iter().take_while(|step| step.get("apply").is_none()) {
        world.answer(step, &[]).await.unwrap();
    }
    let counts = "SELECT (SELECT count(*) FROM shared_events WHERE applied=0) AS pending,\
                  (SELECT count(*) FROM sources) AS sources,\
                  (SELECT count(*) FROM entities) AS entities,\
                  (SELECT count(*) FROM shared_items) AS items";
    let before = world.query(counts.to_owned()).await.unwrap();
    assert_eq!(before[0]["pending"], 1);
    // The links are the last rows a source writes.
    let broken = "CREATE TRIGGER broken BEFORE INSERT ON links BEGIN SELECT RAISE(ABORT,'broken'); \
                  END";
    world.query(broken.to_owned()).await.unwrap();
    apply_pending(&world.store).await.unwrap_err();
    assert_eq!(world.query(counts.to_owned()).await.unwrap(), before);
    world.query("DROP TRIGGER broken".to_owned()).await.unwrap();
    assert_eq!(apply_pending(&world.store).await.unwrap(), 1);
    let after = world.query(counts.to_owned()).await.unwrap();
    assert_eq!(after[0]["pending"], 0);
    assert_eq!(
        after[0]["items"].as_i64().unwrap(),
        before[0]["items"].as_i64().unwrap() + 1
    );
    assert!(after[0]["sources"].as_i64() > before[0]["sources"].as_i64());
    assert_eq!(apply_pending(&world.store).await.unwrap(), 0);
    assert_eq!(world.query(counts.to_owned()).await.unwrap(), after);
    // Windows does not remove the files of a memory that is still open.
    let _ = fs::remove_dir_all(directory);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shared_items_of_a_project_end_as_in_1_0_3() {
    let directory = scratch();
    let written = reference(&directory);
    let project = text(&written, "project");
    let queries = written["queries"].as_object().unwrap();
    let fixed: BTreeSet<String> = written["fixed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    let names = ["owner", "maintainer", "reader", "leaver"];
    let cases = written["cases"].as_array().unwrap();
    let (mut steps, mut refusals, mut differences) = (0, BTreeSet::new(), Vec::new());
    for (index, case) in cases.iter().enumerate() {
        let who = case["as"].as_u64().unwrap() as u8;
        let memory = directory.join(format!("case-{index}")).join("memory");
        let world = open(&memory, who, names[usize::from(who)], &project);
        let mut actual: Vec<Value> = Vec::new();
        for step in case["steps"].as_array().unwrap() {
            let mut answer = match world.answer(step, &actual).await {
                Ok(found) => json!({ "ok": found }),
                Err(error) => {
                    if std::env::var_os("TRACE").is_some() {
                        eprintln!("{step}: {error}");
                    }
                    json!({ "error": refusal(error) })
                }
            };
            answer["state"] = world.state(queries).await;
            actual.push(answer);
        }
        let expected = case["expected"].as_array().unwrap();
        assert_eq!(actual.len(), expected.len());
        let mut known = fixed.clone();
        known.extend(
            case["known"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap().to_owned()),
        );
        let now = SystemClock.now_ms();
        let ours = Masks {
            known: known.clone(),
            events: random_events(&actual, &fixed),
            now,
        };
        let theirs = Masks {
            known,
            events: random_events(expected, &fixed),
            now,
        };
        let listed = case["steps"].as_array().unwrap();
        for (step, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            steps += 1;
            if let Some(refused) = expected.get("error") {
                refusals.insert(refused.to_string());
            }
            let (mut actual, mut expected) = (ours.answer(actual), theirs.answer(expected));
            // The facts of a source follow their random ids.
            if listed[step].get("source").is_some() {
                sort_facts(&mut actual);
                sort_facts(&mut expected);
            }
            for key in actual
                .keys()
                .chain(expected.keys())
                .collect::<BTreeSet<_>>()
            {
                let (a, b) = (actual.get(key), expected.get(key));
                if a != b {
                    let name = text(case, "name");
                    let none = Value::Null;
                    let (a, b) = (a.unwrap_or(&none), b.unwrap_or(&none));
                    differences.push(format!("{name}, step {step}, {key}:\n  {a}\n  {b}"));
                }
            }
        }
    }
    turns_while_off(&directory, &written).await;
    let back = contributed_back(&directory, &written).await;
    assert_eq!(back["received"].as_array().unwrap().len(), 9, "{back}");
    assert_eq!(back["applied"], 7, "{back}");
    let sources = ["Attached", "Design notes", "Half shared", "Kickoff"];
    assert_eq!(back["sources"], json!(sources), "{back}");
    assert_eq!(back["collections"], json!(["Risks"]), "{back}");
    assert_eq!(back["tasks"], json!(["chore", "ticket"]), "{back}");
    assert_eq!(back["facts"].as_array().unwrap().len(), 4, "{back}");
    assert_eq!(back["files"], 1, "{back}");
    differences.truncate(30);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    eprintln!(
        "{} cases, {steps} steps, {} distinct refusals",
        cases.len(),
        refusals.len()
    );
    // Windows does not remove the files of a memory that is still open.
    let _ = fs::remove_dir_all(directory);
}
