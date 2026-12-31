//! The media operations and routes, the queue of files and the utterances with this crate and with
//! 1.0.3, each on a memory of its own. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{AllOn, context, fixtures, reference};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, stringify};
use hub_memory::cancel::Cancel;
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_memory::module::{Call, Reply, Request};
use hub_memory::sql::{jsons, read, write};
use hub_memory::store::Store;
use hub_memory::transcriptions::MediaIndex;
use hub_memory::transcriptions::media::MODELS;
use hub_memory::transcriptions::operations::Transcriptions;
use hub_memory::{Caller, Doors, Records, Registry, Scope, Signals, Switches};
use serde_json::{Value, json};

/// How often a change was told and a read was scoped.
#[derive(Default)]
struct Counted {
    told: AtomicUsize,
    scoped: AtomicUsize,
    woken: AtomicUsize,
}

struct Quiet(Arc<Counted>);

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {
        self.0.told.fetch_add(1, Ordering::Relaxed);
    }
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

/// Models that are wherever a step says.
#[derive(Default)]
struct Fake(Mutex<HashMap<LocalModel, &'static str>>);

impl Fake {
    fn state(&self, model: LocalModel) -> &'static str {
        self.0
            .lock()
            .unwrap()
            .get(&model)
            .copied()
            .unwrap_or("missing")
    }

    fn set(&self, model: LocalModel, state: &'static str) -> JsValue {
        self.0.lock().unwrap().insert(model, state);
        self.model(model)
    }
}

impl Engines for Fake {
    fn model(&self, model: LocalModel) -> JsValue {
        JsValue::from(&json!({ "state": self.state(model) }))
    }
    fn install(&self, model: LocalModel) -> Result<JsValue, ContractError> {
        if self.state(model) != "ready" {
            self.set(model, "downloading");
        }
        Ok(self.model(model))
    }
    fn cancel(&self, model: LocalModel) -> Reply<'_, JsValue> {
        Box::pin(async move {
            if self.state(model) == "downloading" {
                self.set(model, "missing");
            }
            Ok(self.model(model))
        })
    }
    fn unload(&self, _: LocalModel) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn program<'a>(&'a self, _: Program, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { Err(ContractError::internal()) })
    }
    fn test<'a>(&'a self, _: Program, _: &'a str, _: &'a str, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { Err(ContractError::internal()) })
    }
    fn ollama<'a>(&'a self, _: &'a str, _: &'a Cancel) -> Reply<'a, Vec<OllamaModel>> {
        Box::pin(async { Err(ContractError::internal()) })
    }
    fn preferred(&self) -> &'static str {
        "opencode"
    }
}

/// The switch of the transcriptions, the only one a step turns.
struct Turned(AtomicBool);

impl Switches for Turned {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Transcriptions || self.0.load(Ordering::Relaxed)
    }
    fn collaboration(&self) -> bool {
        true
    }
}

struct Open(Arc<Counted>);

impl Records for Open {
    fn read_scope(&self, call: Call) -> Reply<'_, Call> {
        self.0.scoped.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(call) })
    }
    fn writable<'a>(&'a self, _: Option<&'a JsValue>) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn touch_session<'a>(&'a self, _: &'a hub_memory::AgentContext) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl Doors for Open {
    fn session<'a>(&'a self, _: &'a Request) -> Reply<'a, String> {
        Box::pin(async { Ok("tester".into()) })
    }
    fn update<'a>(&'a self, _: &'a Request) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// A cut can leave half of a pair, which `serde_json` refuses: it is compared as written.
fn parsed(text: &str) -> Value {
    let halves = regress::Regex::new(r"\\u(d[89a-f][0-9a-f]{2})").unwrap();
    let mut text = text.to_owned();
    let found: Vec<_> = halves.find_iter(&text).map(|found| found.range()).collect();
    for range in found.into_iter().rev() {
        let shown = format!("<{}>", &text[range.start + 2..range.end]);
        text.replace_range(range, &shown);
    }
    serde_json::from_str(&text).unwrap()
}

fn plain(value: &JsValue) -> Value {
    parsed(&stringify(value))
}

fn refused(error: &ContractError) -> Value {
    json!({ "refused": [error.status, error.message] })
}

fn filled(value: &Value, ids: &HashMap<String, String>) -> Value {
    match value {
        Value::String(text) => match ids.get(text) {
            Some(id) => json!(id),
            None => json!(text.replace("$ROOT", ids.get("$ROOT").map_or("", String::as_str))),
        },
        Value::Array(items) => items.iter().map(|item| filled(item, ids)).collect(),
        Value::Object(entries) => entries
            .iter()
            .map(|(key, item)| (key.clone(), filled(item, ids)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

struct Side {
    store: Store,
    engines: Arc<Fake>,
    module: Transcriptions,
    registry: Registry,
    ids: HashMap<String, String>,
    counted: Arc<Counted>,
    switches: Arc<Turned>,
    root: PathBuf,
}

impl Side {
    fn new(root: &Path) -> Self {
        let counted = Arc::new(Counted::default());
        let signals = Arc::new(Quiet(counted.clone()));
        let switches = Arc::new(Turned(AtomicBool::new(true)));
        let store = Store::new(context(&root.join("memory"), switches.clone(), signals));
        let engines = Arc::new(Fake::default());
        let module = Transcriptions::new(store.clone(), engines.clone());
        let woken = counted.clone();
        let registry = Registry::new(
            vec![Arc::new(module.clone())],
            Arc::new(Open(counted.clone())),
            Arc::new(AllOn),
            move || {
                woken.woken.fetch_add(1, Ordering::Relaxed);
            },
        )
        .unwrap();
        Self {
            store,
            engines,
            module,
            registry,
            ids: HashMap::from([("$ROOT".into(), root.to_str().unwrap().into())]),
            counted,
            switches,
            root: root.to_owned(),
        }
    }

    async fn first(&self, query: &'static str, param: String) -> Vec<Value> {
        let rows = read(&self.store.context.db, move |sql| {
            jsons(&sql.query(query, &[param.into()])?)
        });
        plain(&rows.await.unwrap()).as_array().unwrap().clone()
    }

    async fn run(&mut self, name: &str, args: &[Value]) -> Value {
        let text = |index: usize| args[index].as_str().unwrap().to_owned();
        match name {
            "switch" => {
                self.switches
                    .0
                    .store(args[0].as_bool().unwrap(), Ordering::Relaxed);
                Value::Null
            }
            "directory" => {
                let path = self.root.join("in").join(text(0));
                fs::create_dir_all(&path).unwrap();
                fs::write(path.join("meta.json"), text(1)).unwrap();
                for (file, content) in args[2].as_object().unwrap() {
                    fs::write(path.join(file), content.as_str().unwrap()).unwrap();
                }
                Value::Null
            }
            "ready" => {
                let entity = self.ids[&format!("@{}.entity", text(1))].clone();
                let (id, speakers) = (text(0), args[2].to_string());
                write(&self.store.context.db, move |sql| {
                    sql.query(
                        "UPDATE recordings SET state='ready',entity_id=$2,speakers=$3 WHERE id=$1",
                        &[id.into(), entity.into(), speakers.into()],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
                Value::Null
            }
            "engine" => {
                let model = MODELS
                    .iter()
                    .find(|(model, _)| *model == text(0))
                    .unwrap()
                    .1;
                let state = if text(1) == "ready" {
                    "ready"
                } else {
                    "missing"
                };
                self.engines.set(model, state);
                Value::Null
            }
            "entity" => {
                let entity = self.store.create(Some(&args[1]), "tester").await;
                let label = format!("@{}", text(0));
                self.ids.insert(label, entity.unwrap().id);
                Value::Null
            }
            "import" => {
                let imported = self.store.ingest(Some(&args[1]), "tester", false);
                imported.await.unwrap();
                let label = text(0);
                let query = "SELECT entity_id,current_version_id FROM sources WHERE external_id=$1";
                let source = self.first(query, label.clone()).await[0].clone();
                let version = source["current_version_id"].as_str().unwrap().to_owned();
                let entity = source["entity_id"].as_str().unwrap().to_owned();
                self.ids.insert(format!("@{label}.entity"), entity);
                self.ids
                    .insert(format!("@{label}.version"), version.clone());
                let query = "SELECT id FROM fragments WHERE version_id=$1 ORDER BY ordinal";
                for (at, fragment) in self.first(query, version).await.iter().enumerate() {
                    let id = fragment["id"].as_str().unwrap().to_owned();
                    self.ids.insert(format!("@{label}.{at}"), id);
                }
                Value::Null
            }
            "call" => {
                let call = Call {
                    operation: text(0),
                    raw: Some(JsValue::from(&filled(&args[1], &self.ids))),
                    input: Value::Null,
                    caller: Caller {
                        actor: "tester".into(),
                        agent: None,
                    },
                    scope: Scope::default(),
                    cancel: Cancel::never(),
                };
                match self.registry.call(call).await {
                    Ok(answer) => plain(&answer),
                    Err(error) => refused(&error),
                }
            }
            "route" => self.route(&text(0), &text(1), &args[2], &args[3]).await,
            "schedule" => {
                // A registry that reads the switch the steps turn, unlike the one of the calls.
                let registry = Registry::new(
                    vec![Arc::new(self.module.clone())],
                    Arc::new(Open(self.counted.clone())),
                    self.switches.clone(),
                    || {},
                );
                json!(registry.unwrap().schedule().await.unwrap())
            }
            "capabilities" => {
                let module = self.module.clone();
                let found = self.store.read(move |sql| module.capabilities(sql));
                plain(&found.await.unwrap())
            }
            "rebuild" => {
                json!({ "queued": self.module.rebuild(&text(0)).await.unwrap() })
            }
            "jobs" => {
                let query = "SELECT kind,payload,dedupe_key,state FROM jobs WHERE kind=$1 ORDER BY \
                             dedupe_key,state";
                Value::from(self.first(query, "media".into()).await)
            }
            "sql" => {
                let statement = text(0);
                write(&self.store.context.db, move |sql| {
                    sql.query(&statement, &[])?;
                    Ok(())
                })
                .await
                .unwrap();
                Value::Null
            }
            "mark" => {
                let query = "SELECT payload FROM jobs WHERE kind=$1";
                let job = self.first(query, "media".into()).await[0].clone();
                let version = self.ids[&format!("@{}.version", text(0))].clone();
                let patch = json!({ "media_processing": { "key": job["payload"]["key"] } });
                write(&self.store.context.db, move |sql| {
                    sql.query(
                        "UPDATE versions SET metadata=jsonb_merge(metadata,$2) WHERE id=$1",
                        &[version.into(), patch.to_string().into()],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
                Value::Null
            }
            other => panic!("unknown step {other}"),
        }
    }

    async fn route(&self, method: &str, path: &str, params: &Value, body: &Value) -> Value {
        let (id, _) = self
            .registry
            .routes()
            .find(|(_, route)| route.method == method && route.path == path)
            .unwrap();
        let params = params.as_object().unwrap().iter();
        let request = Request {
            params: params
                .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_owned()))
                .collect(),
            query: JsValue::Object(Vec::new()),
            headers: Vec::new(),
            body: (!body.is_null()).then(|| JsValue::from(&filled(body, &self.ids))),
            actor: None,
            cancel: Cancel::never(),
        };
        match self
            .registry
            .handle(id, request, &Open(self.counted.clone()))
            .await
        {
            Ok(response) => {
                let hub_memory::module::Body::Json(answer) = response.body else {
                    panic!("no body")
                };
                json!([response.status, plain(&answer)])
            }
            Err(error) => json!([error.status, error.message]),
        }
    }
}

/// Identifiers become the labels of the steps, and the rest of them and the instants are alike.
fn masked(value: &Value, labels: &HashMap<String, String>) -> Value {
    let mut text = value.to_string();
    for (label, id) in labels {
        let id = Value::from(id.as_str()).to_string();
        text = text.replace(id.trim_matches('"'), label);
    }
    let ids = regress::Regex::new("[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}").unwrap();
    let dates = regress::Regex::new(r"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(\.\d+)?Z?").unwrap();
    for (pattern, shown) in [(ids, "<id>"), (dates, "<date>")] {
        let found: Vec<_> = pattern
            .find_iter(&text)
            .map(|found| found.range())
            .collect();
        for range in found.into_iter().rev() {
            text.replace_range(range, shown);
        }
    }
    serde_json::from_str(&text).unwrap()
}

/// Jobs and assignments sorted by what they say, as their keys carry identifiers of each side.
fn sorted(value: Value) -> Value {
    match value {
        Value::Array(mut items) if items.first().is_some_and(Value::is_object) => {
            items.sort_by_key(Value::to_string);
            Value::Array(items)
        }
        other => other,
    }
}

async fn compare(steps_file: &str) {
    let base = std::env::temp_dir().join(format!("hub-media-{}", uuid::Uuid::new_v4()));
    let (ours, theirs) = (base.join("ours"), base.join("theirs"));
    for side in [&ours, &theirs] {
        fs::create_dir_all(side.join("memory")).unwrap();
    }
    let file = fixtures().join(steps_file);
    let steps: Vec<Value> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let expected = reference("media-reference.mjs", &[&theirs, &file]);
    let expected = parsed(&String::from_utf8(expected).unwrap());
    let their_ids: HashMap<String, String> =
        serde_json::from_value(expected["ids"].clone()).unwrap();

    let mut side = Side::new(&ours);
    let mut different = Vec::new();
    // Transcripts are read within a scope; files and assignments leave jobs to be taken.
    let (mut scoped, mut woken) = (0, 0);
    for (at, step) in steps.iter().enumerate() {
        let name = step[0].as_str().unwrap();
        let told = side.counted.told.load(Ordering::Relaxed);
        let answer = side.run(name, &step.as_array().unwrap()[1..]).await;
        // Reading files tells nobody when nothing was queued.
        if answer["queued"] == 0 {
            assert_eq!(side.counted.told.load(Ordering::Relaxed), told, "{step}");
        }
        let here = sorted(masked(&answer, &side.ids));
        let there = sorted(masked(&expected["answers"][at], &their_ids));
        if here != there {
            different.push(format!("step {at} {step}\n  here  {here}\n  1.0.3 {there}"));
        }
        if name == "call" {
            let read = step[1] == "transcript";
            scoped += usize::from(read);
            woken += usize::from(!read && answer.get("refused").is_none());
        }
    }
    let counted = &side.counted;
    assert_eq!(counted.scoped.load(Ordering::Relaxed), scoped);
    assert_eq!(counted.woken.load(Ordering::Relaxed), woken);
    for (name, query) in [
        ("recordings", "SELECT * FROM recordings ORDER BY id"),
        (
            "identities",
            "SELECT provider,account,external_id,person_id,display_name,email,verified FROM \
             identities ORDER BY external_id",
        ),
        (
            "people",
            "SELECT id,title,data FROM entities WHERE kind='person' ORDER BY title",
        ),
        (
            "jobs",
            "SELECT kind,payload,dedupe_key,state FROM jobs ORDER BY dedupe_key,state",
        ),
        (
            "settings",
            "SELECT key,value FROM settings WHERE key='media'",
        ),
        (
            "fragments",
            "SELECT id,speaker_id,metadata FROM fragments ORDER BY version_id,ordinal",
        ),
        (
            "fragment_projects",
            "SELECT fragment_id,project_id FROM fragment_projects ORDER BY fragment_id,project_id",
        ),
        (
            "links",
            "SELECT from_id,to_id,type FROM links ORDER BY from_id,to_id,type",
        ),
        (
            "audit",
            "SELECT entity_id,action,actor,before_value,after_value FROM changes WHERE \
             action='fragment.assigned' OR actor='recording' ORDER BY rowid",
        ),
    ] {
        let rows = read(&side.store.context.db, move |sql| {
            jsons(&sql.query(query, &[])?)
        });
        let mut here = masked(&plain(&rows.await.unwrap()), &side.ids);
        let mut there = masked(&expected["tables"][name], &their_ids);
        if name != "audit" {
            (here, there) = (sorted(here), sorted(there));
        }
        if here != there {
            different.push(format!("{name}\n  here  {here}\n  1.0.3 {there}"));
        }
    }
    assert!(different.is_empty(), "{}", different.join("\n"));
    // Windows does not remove a file that is open.
    side.store.context.db.close();
    fs::remove_dir_all(base).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_steps_queue_and_answer_as_1_0_3() {
    compare("media-steps.json").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_steps_name_the_voices_as_1_0_3() {
    compare("voices-steps.json").await;
}
