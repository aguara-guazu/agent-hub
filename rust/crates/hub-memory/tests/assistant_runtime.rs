//! The scan of the assistants against 1.0.3: what it reads of each source, the cases and the work it
//! leaves and how its failures show. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{context, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::assistants::attention::{Attention, Desk, Exclude};
use hub_memory::assistants::chat::{Message, Overview};
use hub_memory::assistants::jira::{AssistantJira, LiveEvidence, LiveIssue};
use hub_memory::assistants::model::{AgentModel, Expected, Turn};
use hub_memory::assistants::notifications::{Enabled, NotificationQueue};
use hub_memory::assistants::notion::ContractTracker;
use hub_memory::assistants::notion_reader::{NotionRead, Tool};
use hub_memory::assistants::portfolio::{Identities, Origins, SlackAccount};
use hub_memory::assistants::project_model::{Gap, LOCAL_MODEL_REQUIRED, MODEL_REQUIRED};
use hub_memory::assistants::runtime::{Mirror, ModelGaps, Outside, Parts, Resident, Wake};
use hub_memory::assistants::signal::{Kind, Signal};
use hub_memory::assistants::signals::Gh;
use hub_memory::assistants::slack::{Channel, SlackRead};
use hub_memory::assistants::work::WorkQueue;
use hub_memory::data::Data;
use hub_memory::projects::tasks::jira::{JiraPages, JiraReader, JiraRequest};
use hub_memory::schedules::git::{Git, Probe};
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{Cancel, Clock, Error, JobFailure, Reply};
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    off: Mutex<HashSet<String>>,
    script: Mutex<Value>,
    calls: Mutex<Vec<Value>>,
    /// The answers Notion still has to give.
    notion: Mutex<VecDeque<Value>>,
    /// Set while a turn of the model waits to be cancelled.
    holding: AtomicBool,
}

impl World {
    fn call(&self, name: &str, value: Value) {
        self.calls.lock().unwrap().push(json!([name, value]));
    }

    fn script(&self) -> Value {
        self.script.lock().unwrap().clone()
    }

    fn on(&self, module: &str) -> bool {
        !self.off.lock().unwrap().contains(module)
    }
}

fn refused(status: u16, message: &str) -> Error {
    ContractError::new(status, message.to_owned()).into()
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl hub_memory::Switches for World {
    fn enabled(&self, module: ModuleId) -> bool {
        self.on(module.as_str())
    }
    fn collaboration(&self) -> bool {
        true
    }
}

impl hub_memory::Signals for World {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

impl AgentModel for World {
    fn external(&self) -> Reply<'_, bool, Error> {
        let outside = self.outside();
        Box::pin(async move { Ok(outside) })
    }

    fn run<'a>(&'a self, turn: Turn<'a>, cancel: &'a Cancel) -> Reply<'a, JsValue, Error> {
        let mut asked = json!({ "role": turn.role, "project": turn.project, "prompt": turn.prompt, "input": turn.input.to_serde(), "remoteAllowed": turn.remote_allowed });
        if matches!(turn.expected, Expected::Chat) {
            asked["conversation"] = json!(turn.conversation);
        }
        if matches!(turn.expected, Expected::Chat) {
            asked["team"] = json!(turn.team);
            asked["owner"] = json!(turn.owner);
        }
        self.call("model", asked);
        let name = match turn.expected {
            Expected::Chat => "chat",
            Expected::Work { .. } => "work",
            _ => "assessment",
        };
        let answer = self.script()[name].clone();
        let held = self.script()["hold"] == name;
        Box::pin(async move {
            if held {
                self.holding.store(true, Ordering::SeqCst);
                cancel.cancelled().await;
            }
            match answer.is_null() {
                true => Err(refused(500, "sin respuesta")),
                false => Ok(JsValue::from(&answer)),
            }
        })
    }
}

impl World {
    fn outside(&self) -> bool {
        self.script()["external"] == true
    }
}

impl ModelGaps for World {
    fn gap<'a>(&'a self, _: &'a str) -> Reply<'a, Option<Gap>, Error> {
        let gap = match self.script()["gap"].as_str() {
            Some("disabled") => Some(Gap::Disabled),
            Some("local") => Some(Gap::Local),
            _ => None,
        };
        Box::pin(async move { Ok(gap) })
    }
}

struct Threads(Arc<World>);

fn signal_of(value: &Value) -> Signal {
    let text = |name: &str| value[name].as_str().unwrap_or_default().to_owned();
    Signal {
        key: text("key"),
        kind: Kind::Slack,
        title: text("title"),
        text: text("text"),
        at: text("at"),
        url: text("url"),
        score: value["score"].as_f64().unwrap(),
        reasons: vec!["mención".to_owned()],
        fingerprint: text("fingerprint"),
        source: Data::new(Some(&JsValue::from(&value["source"]))),
        evidence: None,
    }
}

impl Channel for Threads {
    fn roots(&mut self, since: i64) -> Reply<'_, Vec<String>, Error> {
        self.0.call("roots", json!({ "since": since }));
        let script = self.0.script();
        Box::pin(async move {
            if let Some(message) = script["roots_fail"].as_str() {
                return Err(refused(500, message));
            }
            let roots = script["roots"].as_array().cloned().unwrap_or_default();
            Ok(roots
                .iter()
                .map(|r| r.as_str().unwrap().to_owned())
                .collect())
        })
    }

    fn thread<'a>(&'a mut self, ts: &'a str, refresh: bool) -> Reply<'a, SlackRead, Error> {
        self.0
            .call("thread", json!({ "ts": ts, "refresh": refresh }));
        let read = self.0.script()["threads"][ts].clone();
        Box::pin(async move {
            if read.is_null() {
                return Err(refused(404, "El hilo ya no existe"));
            }
            if let Some(message) = read["fail"].as_str() {
                return Err(refused(500, message));
            }
            let messages = read["messages"].as_array().cloned().unwrap_or_default();
            Ok(SlackRead {
                messages: messages.iter().map(JsValue::from).collect(),
                fingerprint: read["fingerprint"].as_str().unwrap().to_owned(),
                handled: read["handled"] == true,
                signal: read.get("signal").map(signal_of),
            })
        })
    }

    fn send<'a>(&'a mut self, _: &'a str, _: &'a str, _: &'a str) -> Reply<'a, String, Error> {
        let receipt = self.0.script()["receipt"].as_str().map(str::to_owned);
        self.0.call("send", json!({}));
        Box::pin(async move { receipt.ok_or_else(|| refused(500, "sin envíos")) })
    }
}

/// What the attention and the work read, as the module will give it to them.
struct Sources {
    world: Arc<World>,
    jira: Arc<AssistantJira>,
    contracts: Arc<ContractTracker>,
}

impl Desk for Sources {
    fn lookup<'a>(
        &'a self,
        project: &'a str,
        query: &'a str,
        exclude: Exclude,
    ) -> Reply<'a, Vec<JsValue>, Error> {
        let mut asked = json!({ "project": project, "query": query });
        if let Some(channel) = exclude.channel {
            asked["channel"] = json!(channel);
        }
        if let Some(root) = exclude.root {
            asked["root"] = json!(root);
        }
        if let Some(key) = exclude.key {
            asked["key"] = json!(key);
        }
        if exclude.jira {
            asked["jira"] = json!(true);
        }
        self.world.call("lookup", asked);
        let memory = self.world.script()["memory"].as_array().cloned();
        let memory: Vec<JsValue> = memory.iter().flatten().map(JsValue::from).collect();
        Box::pin(async move { Ok(memory) })
    }
    fn channel<'a>(
        &'a self,
        project: &'a str,
        watch: &'a Value,
        _: &'a Cancel,
    ) -> Reply<'a, Box<dyn Channel>, Error> {
        self.world.call(
            "channel",
            json!({ "project": project, "channel": watch["channel"] }),
        );
        let channel = Box::new(Threads(self.world.clone())) as Box<dyn Channel>;
        Box::pin(async move { Ok(channel) })
    }
    fn current<'a>(&'a self, _: &'a str, _: f64) -> Reply<'a, bool, Error> {
        Box::pin(async { Ok(true) })
    }
    fn live_evidence<'a>(
        &'a self,
        project: &'a str,
        case: &'a JsValue,
        question: &'a str,
        cancel: &'a Cancel,
    ) -> Reply<'a, LiveEvidence, Error> {
        Box::pin(async move {
            self.jira
                .evidence(project, Some(case), question, cancel)
                .await
        })
    }
    fn jira_enabled(&self) -> bool {
        self.world.on("connections") && self.world.on("mcp")
    }
    fn contract_evidence<'a>(&'a self, project: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async move { self.contracts.evidence(project).await })
    }
    fn contracts_enabled(&self) -> bool {
        self.contracts.enabled()
    }
    fn activities<'a>(&'a self, project: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async move { self.contracts.activities(project).await })
    }
}

impl NotionRead for World {
    fn read<'a>(&'a self, tool: Tool, _: &'a Value, _: &'a Cancel) -> Reply<'a, Value, Error> {
        self.call("notion", json!({ "tool": tool.name() }));
        let next = self.notion.lock().unwrap().pop_front();
        Box::pin(async move { next.ok_or_else(|| refused(500, "sin respuesta")) })
    }
}

impl JiraReader for World {
    fn read<'a>(
        &'a self,
        request: JiraRequest,
        pages: &'a dyn JiraPages,
    ) -> Reply<'a, (), JobFailure> {
        self.call("jira", json!({ "key": request.key }));
        let script = self.script();
        Box::pin(async move {
            if let Some(message) = script["jira"]["fail"].as_str() {
                return Err(ContractError::new(502, message.to_owned()).into());
            }
            for page in script["jira"]["pages"].as_array().into_iter().flatten() {
                let issues = page["issues"].as_array().unwrap();
                let issues = issues.iter().map(JsValue::from).collect();
                pages.page(issues, page["site"].as_str().unwrap()).await?;
            }
            Ok(())
        })
    }
}

impl Mirror for World {
    fn jira<'a>(&'a self, project: &'a str, issues: &'a [LiveIssue]) -> Reply<'a, (), Error> {
        let keys: Vec<&str> = issues.iter().map(|live| live.issue.key.as_str()).collect();
        self.call("mirror", json!({ "project": project, "keys": keys }));
        Box::pin(async { Ok(()) })
    }
}

impl Gh for World {
    fn run<'a>(&'a self, args: &'a [&'a str]) -> Reply<'a, String, Error> {
        let script = self.script();
        let login = args[0] == "api";
        if login {
            let repo = "acme/web";
            self.call("prs", json!({ "repo": repo }));
        }
        Box::pin(async move {
            if let Some(message) = script["prs_fail"].as_str() {
                return Err(refused(500, message));
            }
            Ok(if login {
                "me".to_owned()
            } else {
                "[]".to_owned()
            })
        })
    }
}

impl Identities for World {
    fn slack<'a>(&'a self, _: &'a str) -> Reply<'a, Option<SlackAccount>, Error> {
        Box::pin(async { Ok(None) })
    }
    fn jira(&self) -> Reply<'_, Option<String>, Error> {
        Box::pin(async { Ok(None) })
    }
}

impl Git for World {
    fn run<'a>(&'a self, _: &'a [&'a str], _: &'a Path) -> Reply<'a, Probe, Error> {
        Box::pin(async {
            Ok(Probe {
                code: Some(1),
                stdout: String::new(),
            })
        })
    }
}

impl Wake for World {
    fn keep(&self, _: bool) {}
}

fn resident(
    store: &Store,
    world: &Arc<World>,
    directory: &Path,
) -> (Arc<Resident>, Arc<ContractTracker>) {
    let switches = world.clone();
    let enabled: Enabled = Arc::new(move |id: &str| switches.on(id));
    let jira = Arc::new(AssistantJira::new(
        store.clone(),
        Some(world.clone() as Arc<dyn JiraReader>),
    ));
    let open = world.clone();
    let modules = move || {
        ["assistants", "memory", "connections", "mcp"]
            .iter()
            .all(|id| open.on(id))
    };
    let notion = Some(world.clone() as Arc<dyn NotionRead>);
    let contracts = ContractTracker::new(store.clone(), notion, Arc::new(modules));
    let desk: Arc<dyn Desk> = Arc::new(Sources {
        world: world.clone(),
        jira: jira.clone(),
        contracts: contracts.clone(),
    });
    let parts = Parts {
        desk: desk.clone(),
        model: world.clone(),
        attention: Arc::new(Attention::new(store.clone(), world.clone(), desk.clone())),
        work: Arc::new(WorkQueue::new(
            store.clone(),
            world.clone(),
            desk,
            directory.to_owned(),
        )),
        jira,
        contracts: contracts.clone(),
        notifications: Arc::new(NotificationQueue::new(store.clone(), enabled.clone(), None)),
    };
    let outside = Outside {
        gaps: world.clone(),
        mirror: world.clone(),
        gh: world.clone(),
        identities: world.clone(),
        origins: Origins::new(world.clone(), world.clone()),
        wake: world.clone(),
    };
    let resident = Resident::new(store.clone(), enabled, parts, outside);
    (resident, contracts)
}

/// A text without the identifiers drawn at random.
fn blanked(text: &str) -> String {
    let pattern = regress::Regex::new("[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}").unwrap();
    let mut plain = text.to_owned();
    for found in pattern.find_iter(text) {
        let id = &text[found.range()];
        if !id.contains("-1111-4111-8111-") {
            plain = plain.replace(id, "*");
        }
    }
    plain
}

/// The keys of every object in order, and the identifiers each side draws at random blanked.
fn level(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(level).collect(),
        Value::Object(map) => {
            let mut map = map.clone();
            // What is cancelled together has the time of its row, that may be another or the same.
            if let Some(tasks) = map.get_mut("tasks").and_then(Value::as_array_mut) {
                let gone = |task: &Value| task["state"] == "cancelled";
                for together in tasks.chunk_by_mut(|one, next| gone(one) && gone(next)) {
                    together.sort_by_key(|task| task["objective"].to_string());
                }
            }
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            // `now()` of the memory is the clock of each process.
            let entry = |key: &String| {
                let drawn = [
                    "updated_at",
                    "observed_at",
                    "created_at",
                    "snapshot",
                    "sender_pid",
                ]
                .contains(&key.as_str());
                let value = if drawn { json!("*") } else { level(&map[key]) };
                (key.clone(), value)
            };
            Value::Object(keys.into_iter().map(entry).collect())
        }
        Value::String(text) => Value::String(blanked(text)),
        value => value.clone(),
    }
}

/// Scans of several projects run together: their calls compare as a set.
fn line(value: &Value) -> String {
    let mut value = level(value);
    if let Some(calls) = value["calls"].as_array_mut() {
        calls.sort_by_key(Value::to_string);
    }
    stringify(&JsValue::from(&value))
}

/// The id and the revision of the row a step names.
async fn found(
    store: &Store,
    table: &str,
    column: &str,
    value: &Value,
) -> Option<(String, Option<f64>)> {
    let value = value.as_str()?.to_owned();
    let revision = match table {
        "assistant_cases" => "revision",
        _ => "attempts",
    };
    let query = format!("SELECT id,{revision} AS revision FROM {table} WHERE {column}=$1");
    let rows = write(&store.context.db, move |sql| {
        jsons(&sql.query(&query, &[value.into()])?)
    })
    .await
    .unwrap()
    .to_serde();
    let row = rows.get(0)?;
    Some((row["id"].as_str()?.to_owned(), row["revision"].as_f64()))
}

/// `current` is the revision the case has now; a number is sent as it is.
fn revision(asked: &Value, case: Option<&(String, Option<f64>)>) -> Option<f64> {
    match asked["revision"].as_str() {
        Some("current") => case.and_then(|c| c.1),
        _ => asked["revision"].as_f64(),
    }
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    let (resident, contracts) = resident(&store, &world, memory);
    let mut answers = Vec::new();
    for step in steps {
        *world.script.lock().unwrap() = step["script"].clone();
        world.calls.lock().unwrap().clear();
        world.holding.store(false, Ordering::SeqCst);
        let notion = step["script"]["notion"].as_array().cloned();
        *world.notion.lock().unwrap() = notion.into_iter().flatten().collect();
        let answer: Result<JsValue, Error> = async {
            if let Some(time) = step["clock"].as_str() {
                world.now.store(parse_date(time).unwrap(), Ordering::SeqCst);
            } else if let Some(query) = step["sql"].as_str() {
                let query = query.to_owned();
                write(&store.context.db, move |sql| {
                    Ok(sql.query(&query, &[]).map(drop)?)
                })
                .await?;
            } else if let Some(query) = step["dump"].as_str() {
                let query = query.to_owned();
                return write(&store.context.db, move |sql| {
                    jsons(&sql.query(&query, &[])?)
                })
                .await;
            } else if let Some(off) = step["off"].as_array() {
                *world.off.lock().unwrap() =
                    off.iter().map(|v| v.as_str().unwrap().to_owned()).collect();
            } else if let Some(force) = step["tick"].as_bool() {
                resident.tick(force).await?;
            } else if let Some(project) = step["scan"].as_str() {
                resident.scan(project, step["force"] == true, false).await?;
            } else if step["now"] == true {
                resident.scan_now().await?;
            } else if let Some(project) = step["pair"].as_str() {
                let first = resident.scan(project, false, false);
                let (first, second) = tokio::join!(first, resident.scan(project, true, false));
                first.and(second)?;
            } else if let Some(project) = step["joined"].as_str() {
                // Two requests of one project at once, with a stop while the model answers or not.
                let held = step["script"]["hold"].is_string();
                let force = |n: usize| step["force"][n] == true;
                let first = resident.scan(project, force(0), false);
                let second = resident.scan(project, force(1), false);
                let stop = async {
                    if held {
                        let waited = tokio::time::timeout(Duration::from_secs(10), async {
                            while !world.holding.load(Ordering::SeqCst) {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        });
                        assert!(waited.await.is_ok(), "the model is never asked");
                        resident.stop().await;
                    }
                };
                let (first, second, ()) = tokio::join!(first, second, stop);
                let told = |done: Result<(), Error>| match done {
                    Ok(()) => JsValue::Null,
                    Err(Error::Refused(error)) => JsValue::from(&json!(error.message)),
                    Err(error) => panic!("{error}"),
                };
                return Ok(JsValue::Array(vec![told(first), told(second)]));
            } else if let Some(project) = step["changed"].as_str() {
                resident.tracking_changed(project);
            } else if let Some(asked) = step.get("chat") {
                let case = found(&store, "assistant_cases", "source_key", &asked["source"]).await;
                let message = Message {
                    project: asked["project"].as_str().unwrap().to_owned(),
                    case: case.as_ref().map(|c| c.0.clone()),
                    text: asked["text"].as_str().unwrap().to_owned(),
                    rewrite: asked["mode"] == "rewrite",
                    revision: revision(asked, case.as_ref()),
                    request: asked["request"].as_str().map(str::to_owned),
                };
                return resident.chat(message).await;
            } else if let Some(asked) = step.get("cut") {
                let case = found(&store, "assistant_cases", "source_key", &asked["source"]).await;
                let case = case.map(|c| c.0);
                let project = asked["project"].as_str().unwrap().to_owned();
                let text = asked["text"].as_str().unwrap().to_owned();
                let (running, everything) = (resident.clone(), asked["overview"] == true);
                let turn = tokio::spawn(async move {
                    if everything {
                        let (work, revision) = (None, None);
                        let rewrite = false;
                        let input = Overview {
                            text,
                            case,
                            work,
                            rewrite,
                            revision,
                        };
                        return running.overview(Some(input)).await;
                    }
                    let message = Message {
                        project,
                        case,
                        text,
                        rewrite: false,
                        revision: None,
                        request: None,
                    };
                    running.chat(message).await
                });
                let waited = tokio::time::timeout(Duration::from_secs(10), async {
                    while !world.holding.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                });
                assert!(waited.await.is_ok(), "the model is never asked");
                resident.stop().await;
                return turn.await.unwrap();
            } else if let Some(asked) = step.get("overview") {
                let case = found(&store, "assistant_cases", "source_key", &asked["source"]).await;
                let work = found(&store, "assistant_work", "request_key", &asked["work"]).await;
                let input = asked["text"].as_str().map(|text| Overview {
                    text: text.to_owned(),
                    case: case.as_ref().map(|c| c.0.clone()),
                    work: work.map(|w| w.0),
                    rewrite: asked["mode"] == "rewrite",
                    revision: revision(asked, case.as_ref()),
                });
                return resident.overview(input).await;
            } else if let Some(asked) = step.get("shadow") {
                let project = asked["project"].as_str().unwrap();
                return resident.shadow(project, asked["profile"].clone()).await;
            } else if let Some(force) = step["interrupt"].as_bool() {
                let running = resident.clone();
                let cycle = tokio::spawn(async move { running.tick(force).await });
                let waited = tokio::time::timeout(Duration::from_secs(10), async {
                    while !world.holding.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                });
                assert!(waited.await.is_ok(), "the model is never asked");
                resident.stop().await;
                cycle.await.unwrap()?;
            } else if let Some(project) = step["activities"].as_str() {
                return Ok(JsValue::Array(contracts.activities(project).await?));
            } else if step["status"] == true {
                return Ok(JsValue::from(&resident.model_status().await?));
            } else {
                resident.stop().await;
            }
            Ok(JsValue::Null)
        }
        .await;
        let answer = match answer {
            Ok(value) => value.to_serde(),
            Err(Error::Refused(error)) => json!({ "error": error.message }),
            Err(error) => panic!("{error}"),
        };
        let calls = Value::Array(world.calls.lock().unwrap().clone());
        answers.push(line(&json!({ "answer": answer, "calls": calls })));
    }
    db.close();
    answers
}

const ALFA: &str = "11111111-1111-4111-8111-111111111111";
const BETA: &str = "22222222-1111-4111-8111-111111111111";
const GAMMA: &str = "33333333-1111-4111-8111-111111111111";
const CONNECTOR: &str = "aaaaaaaa-1111-4111-8111-111111111111";
const SITE: &str = "https://acme.atlassian.net";

fn sql(query: impl Into<String>) -> Value {
    json!({ "sql": query.into() })
}

fn clock(at: &str) -> Value {
    json!({ "clock": format!("2026-09-07T{at}:00.000Z") })
}

fn next_day(at: &str) -> Value {
    json!({ "clock": format!("2026-09-08T{at}:00.000Z") })
}

fn tick(force: bool, script: Value) -> Value {
    json!({ "tick": force, "script": script })
}

fn dumps() -> Vec<Value> {
    [
        "SELECT source_key,kind,title,score,reason,state,source,evidence,fingerprint,draft,revision,notified_revision FROM assistant_cases ORDER BY project_id,source_key",
        "SELECT project_id,source_key,scanned_at FROM assistant_source_cursors ORDER BY project_id,source_key",
        "SELECT project_id,request_key,role,objective,state,scope,result,attempts FROM assistant_work ORDER BY project_id,request_key",
        "SELECT project_id,config,version,last_scan,last_error,source_overrides FROM assistant_profiles ORDER BY project_id",
    ]
    .map(|query| json!({ "dump": query }))
    .to_vec()
}

fn issue(key: &str, summary: &str, status: &str, category: &str) -> Value {
    json!({ "key": key, "fields": { "summary": summary, "status": { "name": status, "statusCategory": { "key": category } }, "assignee": { "accountId": "me", "displayName": "Persona" }, "priority": { "name": "Highest" }, "duedate": "2026-09-01", "updated": "2026-09-06T10:00:00.000Z" } })
}

/// A read of one thread whose last message is from `author`.
fn thread(root: &str, text: &str, author: &str, handled: bool, fingerprint: &str) -> Value {
    let messages = json!([{ "ts": root, "user": "U5", "text": "¿Podés revisar el acceso?" }, { "ts": format!("{root}1"), "user": author, "text": text }]);
    let mut read = json!({ "messages": messages, "fingerprint": fingerprint, "handled": handled });
    if !handled {
        read["signal"] = json!({ "key": format!("slack/T11/C11/{root}"), "kind": "slack", "title": "Acceso", "text": text, "at": "2026-09-07T12:00:00.000Z", "url": "u", "score": 8, "reasons": ["mención"], "fingerprint": fingerprint,
            "source": { "connector_id": CONNECTOR, "channel": "C11", "team": "T11", "owner": "U11", "root": root, "ts": format!("{root}1"), "at": "2026-09-07T12:00:00.000Z", "question": true, "text": text } });
    }
    read
}

/// The turns of the owner: about a project, about an issue and about everything.
fn talks(profile: &Value, board: &Value, assessment: &Value, done: &Value) -> Vec<Value> {
    let delegate = json!({ "role": "pm", "objective": "Revisar el tablero" });
    let memory = json!([
        { "id": "m1", "title": "Nota", "text": "El acceso de Alfa se revisa los lunes", "remote": true },
        { "id": "m2", "title": "Privada", "text": "Alfa acceso privado", "remote": false }
    ]);
    let script = |chat: Value, external: bool, memory: &Value| {
        json!({ "jira": board, "assessment": assessment, "work": done, "chat": chat, "external": external, "memory": memory,
            "roots": ["960.1"], "threads": { "960.1": thread("960.1", "¿Podés confirmar el acceso?", "U5", false, "k1") } })
    };
    let answered = json!({ "reply": "Va bien.", "delegate": null });
    let delegated = json!({ "reply": "Lo encargo.", "delegate": delegate });
    let shared = json!([memory[0]]);
    let none = json!([]);
    let plain = |memory: &Value| script(answered.clone(), false, memory);
    let slack = "slack/T11/C11/960.1";
    let jira = "jira/https://acme.atlassian.net/ABC-2";
    let chat = |project: &str, source: Option<&str>, text: &str, more: Value, script: Value| {
        let mut asked = json!({ "project": project, "source": source, "text": text });
        for (key, value) in more.as_object().into_iter().flatten() {
            asked[key] = value.clone();
        }
        json!({ "chat": asked, "script": script })
    };
    let overview = |asked: Value, script: Value| json!({ "overview": asked, "script": script });
    let mut steps = vec![clock("17:40"), tick(true, plain(&none))];
    let mut wider = profile.clone();
    wider["threshold"] = json!(1);
    wider["delay_minutes"] = json!(0);
    let mut paused = wider.clone();
    paused["active"] = json!(false);
    let mut late = wider.clone();
    late["delay_minutes"] = json!(1440);
    for proposed in [wider, paused, late] {
        steps.push(json!({ "shadow": { "project": ALFA, "profile": proposed } }));
    }
    steps.push(json!({ "overview": {} }));
    // Before anything private is read, the history of a project may leave this machine.
    let opening = json!([
        { "id": "o1", "title": "Uno", "text": "Nada que ver", "remote": true },
        { "id": "o2", "title": "Dos", "text": "El acceso de los lunes", "remote": true },
        { "id": "o3", "title": "Tres", "text": "Otra cosa", "remote": true },
        { "id": "o4", "title": "Cuatro", "text": "Lunes de acceso", "remote": true }
    ]);
    steps.push(overview(
        json!({ "text": "acceso de los lunes" }),
        plain(&opening),
    ));
    steps.push(chat(
        ALFA,
        None,
        "Hablemos del acceso",
        json!({}),
        plain(&shared),
    ));
    steps.push(chat(
        ALFA,
        None,
        "¿Y ABC-2? Digo abc-2",
        json!({}),
        plain(&shared),
    ));
    let fresh = |root: &str, said: &str, memory: &Value| {
        json!({ "jira": board, "assessment": assessment, "work": done, "chat": answered, "memory": memory,
            "roots": [root], "threads": { root: thread(root, said, "U5", false, root) } })
    };
    steps.extend([
        clock("17:41"),
        tick(true, fresh("990.1", "¿Cómo va ABC-2?", &shared)),
    ]);
    steps.push(chat(
        ALFA,
        Some("slack/T11/C11/990.1"),
        "¿Qué digo?",
        json!({}),
        plain(&shared),
    ));
    steps.extend([
        clock("17:42"),
        tick(true, fresh("955.1", "¿Me confirmás?", &shared)),
    ]);
    steps.push(overview(json!({ "text": "Más corto", "source": "slack/T11/C11/955.1", "mode": "rewrite", "revision": "current" }), fresh("955.1", "¿Me confirmás?", &memory)));
    steps.push(overview(
        json!({ "text": "¿Y esa tarea?", "work": "attention/slack/T11/C11/100.1/f1" }),
        plain(&shared),
    ));
    steps.push(chat(
        ALFA,
        None,
        "¿Cómo vamos con el acceso?",
        json!({ "request": "r1" }),
        script(delegated.clone(), false, &memory),
    ));
    steps.push(chat(
        ALFA,
        None,
        "¿Y el acceso ahora?",
        json!({}),
        script(delegated.clone(), false, &shared),
    ));
    steps.push(chat(
        ALFA,
        None,
        "Seguimos con el acceso",
        json!({}),
        script(Value::Null, false, &none),
    ));
    steps.push(chat(
        ALFA,
        None,
        "¿Qué pasó con abc-2?",
        json!({ "request": "r2" }),
        script(delegated.clone(), false, &memory),
    ));
    steps.push(chat(
        ALFA,
        None,
        "Compará ABC-1 y ABC-2",
        json!({}),
        plain(&shared),
    ));
    steps.push(chat(
        ALFA,
        Some(jira),
        "¿Sigue igual?",
        json!({ "request": "r3" }),
        script(delegated.clone(), false, &memory),
    ));
    steps.push(chat(
        ALFA,
        Some(jira),
        "¿Sigue igual?",
        json!({}),
        script(Value::Null, false, &memory),
    ));
    steps.push(chat(
        ALFA,
        Some(slack),
        "¿Qué le contesto?",
        json!({}),
        plain(&shared),
    ));
    steps.push(chat(
        ALFA,
        Some(slack),
        "Más corto",
        json!({ "mode": "rewrite", "revision": 99 }),
        plain(&shared),
    ));
    steps.push(chat(
        ALFA,
        Some(slack),
        "Más corto",
        json!({ "mode": "rewrite", "revision": "current" }),
        plain(&shared),
    ));
    steps.push(chat(
        ALFA,
        Some(slack),
        "aceptar",
        json!({}),
        plain(&shared),
    ));
    steps.push(chat(
        ALFA,
        Some(slack),
        "  Enviálo. ",
        json!({ "revision": "current" }),
        plain(&shared),
    ));
    steps.push(chat(BETA, Some(jira), "¿Y esto?", json!({}), plain(&none)));
    steps.push(overview(
        json!({ "text": "¿Cómo van mis proyectos?" }),
        script(delegated.clone(), false, &memory),
    ));
    steps.push(overview(
        json!({ "text": "Revisá el acceso de Alfa" }),
        script(delegated.clone(), false, &memory),
    ));
    steps.push(overview(
        json!({ "text": "Prepará el informe" }),
        script(delegated.clone(), false, &shared),
    ));
    steps.push(overview(
        json!({ "text": "Implementá lo de Alfa y Beta" }),
        script(delegated.clone(), false, &shared),
    ));
    steps.push(overview(json!({ "text": "¿Y ABC-2?" }), plain(&shared)));
    steps.push(overview(
        json!({ "text": "Contame más", "source": jira }),
        plain(&shared),
    ));
    steps.push(overview(
        json!({ "text": "¿Y después?", "source": jira }),
        plain(&shared),
    ));
    steps.push(overview(
        json!({ "text": "¿Cómo va?", "work": "chat/r1" }),
        plain(&memory),
    ));
    steps.push(overview(
        json!({ "text": "¿Cómo va?", "work": "chat/r1", "source": jira }),
        plain(&none),
    ));
    steps.push(overview(
        json!({ "text": "Más corto", "source": slack, "mode": "rewrite", "revision": "current" }),
        plain(&shared),
    ));
    steps.push(overview(
        json!({ "text": "Más corto", "source": slack, "mode": "rewrite", "revision": 99 }),
        plain(&shared),
    ));
    steps.push(overview(
        json!({ "text": "mandalo", "source": slack }),
        plain(&shared),
    ));
    steps.push(overview(
        json!({ "text": "mandalo", "source": slack, "revision": "current" }),
        plain(&shared),
    ));
    steps.push(overview(
        json!({ "text": "¿Cómo va todo?" }),
        script(Value::Null, false, &none),
    ));
    // A model outside this machine reads only what may leave it.
    steps.push(overview(
        json!({ "text": "¿Novedades de Alfa?" }),
        script(answered.clone(), true, &memory),
    ));
    steps.push(chat(
        ALFA,
        None,
        "¿Novedades?",
        json!({}),
        script(answered.clone(), true, &memory),
    ));
    steps.push(chat(
        ALFA,
        Some(jira),
        "¿Novedades?",
        json!({}),
        script(answered.clone(), true, &memory),
    ));
    steps.push(sql(format!("UPDATE entities SET data=json_set(data,'$.remote_processing',json('false')) WHERE id='{ALFA}'")));
    steps.push(chat(
        ALFA,
        Some(jira),
        "¿Novedades?",
        json!({}),
        script(answered.clone(), true, &memory),
    ));
    steps.push(chat(
        ALFA,
        Some(slack),
        "¿Novedades?",
        json!({}),
        plain(&shared),
    ));
    steps.push(overview(
        json!({ "text": "¿Novedades?" }),
        script(answered.clone(), true, &memory),
    ));
    steps.push(overview(json!({ "text": "¿Novedades?" }), plain(&shared)));
    steps.push(sql(format!(
        "UPDATE entities SET data=json_remove(data,'$.remote_processing') WHERE id='{ALFA}'"
    )));
    // Two followed projects, one of them with issues and tasks that stay on this machine.
    for (key, kind, score, source, evidence) in [
        ("meeting/g1", "meeting", 10, "{}", "[]"),
        ("meeting/g2", "meeting", 9, "{\"remote\":false}", "[]"),
        (
            "slack/g3",
            "slack",
            9,
            "{}",
            "[{\"id\":\"x\",\"remote\":false}]",
        ),
        (
            "meeting/g4",
            "meeting",
            3,
            "{}",
            "[{\"id\":\"y\",\"remote\":false}]",
        ),
    ] {
        let id = format!("{}-1111-4111-8111-111111111111", key.replace('/', "-"));
        steps.push(sql(format!("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,notify_after,updated_at) VALUES('{id}','{GAMMA}','{key}','{kind}','{key}',{score},'Motivo','open','{source}','{evidence}','f','2000-01-01T00:00:00.000Z','2000-01-01T00:00:00.000Z')")));
        steps.push(sql(format!("INSERT INTO assistant_work(id,project_id,case_id,role,objective,request_key,state,scope,updated_at) VALUES('w{id}','{GAMMA}','{id}','pm','{key}','w/{key}','done','{{}}','2000-01-03T00:00:00.000Z')")));
    }
    steps.push(overview(
        json!({ "text": "Implementá lo de Alfa y Gamma" }),
        script(delegated.clone(), false, &opening),
    ));
    steps.push(overview(
        json!({ "text": "¿Qué hay en Alfa y Gamma?" }),
        script(answered.clone(), true, &shared),
    ));
    steps.push(overview(
        json!({ "text": "¿Qué hay?" }),
        script(answered.clone(), true, &shared),
    ));
    steps.push(chat(
        GAMMA,
        Some("meeting/g4"),
        "¿De qué es?",
        json!({}),
        script(answered.clone(), true, &shared),
    ));
    steps.push(sql("DELETE FROM assistant_overview_messages"));
    steps.push(sql("DELETE FROM assistant_messages"));
    steps.push(overview(json!({ "text": "¿Todo bien?" }), plain(&shared)));
    let kept = |value: &str| {
        sql(format!(
            "UPDATE entities SET data={value} WHERE id IN ('{ALFA}','{BETA}','{GAMMA}')"
        ))
    };
    steps.push(kept("json_set(data,'$.remote_processing',json('false'))"));
    steps.push(overview(
        json!({ "text": "¿Y ahora?" }),
        script(answered.clone(), true, &shared),
    ));
    steps.push(kept("json_remove(data,'$.remote_processing')"));
    steps.push(json!({ "off": ["agents"] }));
    steps.push(overview(
        json!({ "text": "¿Cómo va?", "work": "chat/r1" }),
        plain(&none),
    ));
    steps.push(chat(
        ALFA,
        None,
        "Encargá esto",
        json!({}),
        script(delegated.clone(), false, &none),
    ));
    steps.push(overview(
        json!({ "text": "Revisá Alfa" }),
        script(delegated.clone(), false, &none),
    ));
    steps.push(json!({ "off": ["connections"] }));
    steps.push(chat(
        ALFA,
        Some(slack),
        "enviar",
        json!({ "revision": "current" }),
        plain(&none),
    ));
    steps.push(overview(
        json!({ "text": "enviar", "source": slack, "revision": "current" }),
        plain(&none),
    ));
    steps.push(json!({ "off": [] }));
    // A draft accepted as it was reviewed is sent once.
    for (root, common) in [("970.1", false), ("980.1", true)] {
        let found = |receipt: Value| {
            let mut cited = assessment.clone();
            cited["citations"] = json!(["m1"]);
            json!({ "jira": board, "assessment": cited, "work": done, "receipt": receipt, "memory": shared,
                "roots": [root], "threads": { root: thread(root, "¿Lo confirmás?", "U5", false, root) } })
        };
        let source = format!("slack/T11/C11/{root}");
        steps.extend([
            clock(if common { "17:52" } else { "17:50" }),
            tick(true, found(Value::Null)),
        ]);
        let asked =
            json!({ "project": ALFA, "source": source, "text": "aceptar", "revision": "current" });
        let asked = match common {
            true => json!({ "overview": asked, "script": found(json!("1700.1")) }),
            false => json!({ "chat": asked, "script": found(json!("1699.1")) }),
        };
        steps.push(asked);
    }
    steps.extend(dumps());
    steps.push(json!({ "dump": "SELECT project_id,role,body,evidence FROM assistant_messages ORDER BY seq" }));
    steps.push(json!({ "dump": "SELECT role,body,evidence,remote,projects,jira_key FROM assistant_overview_messages ORDER BY seq" }));
    steps
}

/// A stop while the model answers, and two projects scanned at once.
fn interruptions(board: &Value, assessment: &Value, done: &Value) -> Vec<Value> {
    let followed = |active: bool| {
        sql(format!(
            "UPDATE assistant_profiles SET config=json_set(config,'$.active',json('{active}')) WHERE project_id='{GAMMA}'"
        ))
    };
    let fresh = |root: &str, hold: &str| {
        json!({ "jira": board, "assessment": assessment, "work": done, "hold": hold,
            "roots": [root], "threads": { root: thread(root, "¿Seguimos?", "U5", false, root) } })
    };
    let mut steps = vec![followed(false), sql("DELETE FROM assistant_work")];
    for (at, root, hold) in [
        ("10:00", "1100.1", "assessment"),
        ("10:05", "1200.1", "work"),
    ] {
        steps.extend([
            next_day(at),
            json!({ "interrupt": true, "script": fresh(root, hold) }),
        ]);
        steps.extend(dumps());
    }
    steps.extend([next_day("10:10"), tick(true, fresh("1300.1", ""))]);
    steps.extend(dumps());
    // Two projects with sources of their own: their calls compare as a set.
    steps.push(followed(true));
    steps.push(sql(format!(
        "UPDATE connectors SET project_ids='[\"{ALFA}\",\"{GAMMA}\"]' WHERE id='{CONNECTOR}'"
    )));
    let watch = json!([{ "connector_id": CONNECTOR, "channel": "C11", "owner": "U11", "team": "T11", "colleagues": [] }]);
    steps.push(sql(format!("UPDATE assistant_profiles SET config=json_set(config,'$.slack',json('{watch}'),'$.github_repos',json('[\"acme/web\"]')),source_overrides='{{\"slack\":{watch},\"github_repos\":[\"acme/web\"]}}' WHERE project_id='{GAMMA}'")));
    steps.extend([next_day("10:20"), tick(true, fresh("1400.1", ""))]);
    steps.extend(dumps());
    steps.push(json!({ "status": true }));
    steps
}

/// The finished tickets a project keeps, with and without contracts read from Notion.
fn progress(assessment: &Value, done: &Value) -> Vec<Value> {
    const BASE: &str = "collection://aaaaaaaa-1111-4111-8111-111111111111";
    let page = |n: u32| format!("https://www.notion.so/Ficha-{n:08}111141118111111111111111");
    let issues = [
        issue("ABC-2", "Informe", "In Progress", "indeterminate"),
        issue("ABC-3", "Cierre", "Done", "done"),
    ];
    let board = json!({ "pages": [{ "site": SITE, "issues": issues }] });
    let quiet = |notion: Value| json!({ "jira": board, "assessment": assessment, "work": done, "notion": notion });
    let schema = json!({ "Nombre": { "type": "title" }, "Área": { "type": "multi_select" }, "Cliente": { "type": "text" },
        "Inicio": { "type": "date" }, "Fin": { "type": "date" }, "Prórroga": { "type": "date" }, "Cierre real": { "type": "date" } });
    let document = format!(
        "<data-source url=\"{{{{{BASE}}}}}\">\n<data-source-state>\n{}\n</data-source-state>\n</data-source>",
        json!({ "schema": schema })
    );
    let described =
        json!({ "text": document, "metadata": { "type": "database" }, "url": page(900) });
    let contract = json!({ "url": page(101), "title": "Soporte", "area": "[\"DevOps\"]", "project": "Alfa", "start": "2026-01-01", "end": "2026-12-01", "extension": null, "closed": null });
    let rows = json!({ "results": [contract], "has_more": false });
    let policy = json!({ "version": 1, "config": { "notion_contracts": { "database": BASE, "areas": ["DevOps"], "area_property": "" } } });
    let activities = json!({ "activities": ALFA });
    let mut steps = vec![
        next_day("10:30"),
        tick(true, quiet(json!([]))),
        activities.clone(),
    ];
    steps.push(sql(format!("INSERT INTO assistant_portfolio_policy(singleton,value) VALUES(1,'{policy}') ON CONFLICT(singleton) DO UPDATE SET value=excluded.value")));
    steps.extend([
        next_day("10:40"),
        tick(true, quiet(json!([described, rows]))),
    ]);
    steps.push(activities.clone());
    steps.extend(dumps());
    steps.push(json!({ "changed": ALFA }));
    steps.push(activities);
    steps
}

fn steps() -> Vec<Value> {
    let profile = json!({ "active": true, "timezone": "UTC", "start": "09:00", "end": "18:00", "weekdays": [1, 2, 3, 4, 5], "jira_assignee_scope": "project", "github_repos": ["acme/web"],
        "slack": [{ "connector_id": CONNECTOR, "channel": "C11", "owner": "U11", "team": "T11", "colleagues": [] }] });
    let mut steps = vec![clock("15:00"), tick(false, json!({}))];
    // Tasks queued at the same instant are taken in the order of their random ids: each one gets
    // the instant of its turn instead.
    steps.push(sql("CREATE TRIGGER queued AFTER INSERT ON assistant_work BEGIN UPDATE assistant_work SET updated_at=printf('2000-01-01T00:00:00.%03dZ',(SELECT count(*) FROM assistant_work)) WHERE id=NEW.id; END"));
    steps.push(sql(format!("INSERT INTO entities(id,kind,title,data) VALUES('{ALFA}','project','Alfa','{{\"jira_project_key\":\"ABC\",\"jira_site_url\":\"{SITE}\"}}')")));
    let overrides = json!({ "slack": profile["slack"], "github_repos": profile["github_repos"] });
    steps.push(sql(format!("INSERT INTO assistant_profiles(project_id,config,version,source_overrides) VALUES('{ALFA}','{profile}',1,'{overrides}')")));
    let event = "eeeeeeee-1111-4111-8111-111111111111";
    steps.push(sql(format!("INSERT INTO entities(id,kind,title,updated_at,data) VALUES('{event}','event','Revisión con Alfa','2026-09-01T00:00:00.000Z','{{\"occurred_at\":\"2026-09-07T16:00:00.000Z\",\"scheduled_start\":{{\"dateTime\":\"2026-09-07T16:00:00.000Z\"}},\"scheduled_end\":{{\"dateTime\":\"2026-09-07T17:00:00.000Z\"}}}}')")));
    steps.push(sql(format!("INSERT INTO sources(id,entity_id,provider,account,external_id,status) VALUES('s1','{event}','manual','a','x','active')")));
    steps.push(sql(format!(
        "INSERT INTO links(from_id,type,to_id) VALUES('{event}','project','{ALFA}')"
    )));
    steps.push(sql(format!("INSERT INTO entities(id,kind,title,data) VALUES('{BETA}','project','Beta','{{\"homebrew\":true}}')")));
    steps.push(sql(format!("INSERT INTO assistant_profiles(project_id,config,version) VALUES('{BETA}','{{\"active\":true}}',1)")));
    steps.push(sql(format!(
        "INSERT INTO entities(id,kind,title,data) VALUES('{GAMMA}','project','Gamma','{{}}')"
    )));
    steps.push(sql(format!("INSERT INTO connectors(id,provider,name,config,project_ids,enabled) VALUES('{CONNECTOR}','slack','s','{{}}','[\"{ALFA}\"]',1)")));
    let board = json!({ "pages": [{ "site": SITE, "issues": [issue("ABC-1", "Base caída", "Blocked", "indeterminate"), issue("ABC-2", "Informe", "In Progress", "indeterminate")] }] });
    let assessment = json!({ "relevant": true, "status": "supported", "urgency": 8, "explanation": "Te preguntan a vos.", "draft": "Lo reviso.", "citations": [] });
    let done = json!({ "summary": "Seguimiento listo.", "criteria": [], "missing": [], "citations": [], "delegate": [] });
    let script = json!({ "jira": board, "assessment": assessment, "work": done, "roots": ["100.1"], "threads": { "100.1": thread("100.1", "¿Alguna novedad?", "U5", false, "f1") } });
    steps.push(tick(false, script.clone()));
    steps.extend(dumps());
    steps.push(json!({ "status": true }));
    // Within five minutes Jira and the pull requests are not read again.
    steps.extend([clock("15:02"), tick(false, script.clone())]);
    steps.extend(dumps());
    steps.extend([clock("15:10"), tick(false, json!({ "jira": { "fail": "sin red" }, "prs_fail": "gh caído", "roots_fail": "Slack caído" }))]);
    steps.extend(dumps());
    steps.extend([clock("15:12"), tick(false, json!({}))]);
    steps.extend(dumps());
    // One ticket is gone, and the owner took the thread on.
    let less = json!({ "pages": [{ "site": SITE, "issues": [issue("ABC-2", "Informe", "In Progress", "indeterminate")] }] });
    let taken = json!({ "jira": less, "assessment": assessment, "work": done, "roots": ["100.1"], "threads": { "100.1": thread("100.1", "Voy a revisarlo hoy", "U11", true, "f2") } });
    steps.extend([clock("15:20"), tick(true, taken)]);
    steps.extend(dumps());
    // The thread is gone.
    steps.extend([
        clock("15:30"),
        tick(true, json!({ "jira": less, "roots": ["100.1"] })),
    ]);
    steps.extend(dumps());
    // Without a model the automatic work is not collected.
    steps.extend([clock("15:40"), tick(true, json!({ "jira": board, "gap": "disabled", "roots": ["200.1"], "threads": { "200.1": thread("200.1", "Urgente, ayuda", "U5", false, "g1") } }))]);
    steps.extend(dumps());
    steps.push(json!({ "status": true }));
    steps.push(tick(true, json!({ "gap": "local" })));
    steps.push(json!({ "status": true }));
    for (at, off) in [
        ("15:50", json!(["agents"])),
        ("16:00", json!(["connections"])),
        ("16:10", json!(["mcp"])),
        ("16:20", json!(["memory"])),
        ("16:30", json!([])),
    ] {
        steps.push(json!({ "off": off }));
        steps.extend([clock(at), tick(true, script.clone())]);
        steps.extend(dumps());
    }
    // What the owner answered becomes a follow up only when it takes something on.
    let with = |threads: Vec<(&str, Value)>, gap: Value| {
        let roots: Vec<&str> = threads.iter().map(|(root, _)| *root).collect();
        let threads: serde_json::Map<String, Value> = threads
            .iter()
            .map(|(root, read)| ((*root).to_owned(), read.clone()))
            .collect();
        json!({ "jira": board, "assessment": assessment, "work": done, "roots": roots, "threads": threads, "gap": gap })
    };
    let open = |root: &str| thread(root, "¿Alguna novedad?", "U5", false, root);
    let closed = |root: &str, text: &str, author: &str| thread(root, text, author, true, "h");
    steps.extend([
        clock("16:35"),
        tick(
            true,
            with(
                vec![
                    ("500.1", open("500.1")),
                    ("600.1", open("600.1")),
                    ("700.1", open("700.1")),
                ],
                Value::Null,
            ),
        ),
    ]);
    steps.extend([
        clock("16:40"),
        tick(
            true,
            with(
                vec![
                    ("500.1", closed("500.1", "Gracias, visto", "U11")),
                    ("600.1", closed("600.1", "Voy a mirarlo", "U5")),
                    ("700.1", open("700.1")),
                ],
                Value::Null,
            ),
        ),
    ]);
    let promised = thread("950.1", "Voy a mirarlo", "U11", false, "p1");
    for at in ["16:42", "16:43"] {
        let script = with(vec![("950.1", promised.clone())], Value::Null);
        steps.extend([clock(at), tick(true, script)]);
    }
    steps.extend([
        clock("16:45"),
        tick(
            true,
            with(
                vec![("700.1", closed("700.1", "Voy a mirarlo", "U11"))],
                json!("disabled"),
            ),
        ),
    ]);
    steps.extend(dumps());
    // Tasks that waited for a model are dropped while there is none.
    for (key, summary) in [
        ("attention/x", MODEL_REQUIRED),
        ("followup/y", LOCAL_MODEL_REQUIRED),
        ("child/z", "Otro motivo"),
        ("manual/w", MODEL_REQUIRED),
    ] {
        let id = format!("{}-1111-4111-8111-111111111111", key.replace('/', "-"));
        steps.push(sql(format!("INSERT INTO assistant_work(id,project_id,role,objective,request_key,state,result,scope,updated_at) VALUES('{id}','{ALFA}','pm','{key}','{key}','blocked','{{\"summary\":\"{summary}\"}}','{{}}','2000-01-02T00:00:00.000Z')")));
    }
    steps.extend([
        clock("16:50"),
        tick(true, json!({ "jira": board, "gap": "local" })),
    ]);
    steps.extend(dumps());
    // With the agents off nothing is queued or taken from the queue.
    steps.push(sql(format!("INSERT INTO assistant_work(id,project_id,role,objective,request_key,state,scope,updated_at) VALUES('queued-1111-4111-8111-111111111111','{ALFA}','pm','En cola','manual/queued','queued','{{}}','2000-01-02T00:00:00.000Z')")));
    steps.push(json!({ "off": ["agents"] }));
    steps.extend([
        clock("16:55"),
        tick(true, with(vec![("800.1", open("800.1"))], Value::Null)),
    ]);
    steps.extend(dumps());
    steps.push(json!({ "off": [] }));
    // A thread that cannot be read leaves the channel to be read again.
    steps.extend([
        clock("17:10"),
        tick(
            true,
            with(vec![("900.1", json!({ "fail": "se cortó" }))], Value::Null),
        ),
    ]);
    steps.extend(dumps());
    // Only the tasks of an account that is not known cannot be told apart.
    steps.push(sql(format!("UPDATE assistant_profiles SET config=json_set(config,'$.jira_assignee_scope','mine') WHERE project_id='{ALFA}'")));
    steps.extend([clock("17:20"), tick(true, json!({ "jira": board }))]);
    steps.extend(dumps());
    steps.push(sql(format!("UPDATE assistant_profiles SET config=json_set(config,'$.jira_assignee_scope','project') WHERE project_id='{ALFA}'")));
    // A meeting that left the project.
    steps.push(sql(format!("DELETE FROM links WHERE from_id='{event}'")));
    steps.extend([clock("17:25"), tick(true, json!({ "jira": board }))]);
    steps.extend(dumps());
    steps.push(sql(format!("UPDATE assistant_profiles SET config=json_set(config,'$.night_work',json('false')) WHERE project_id='{ALFA}'")));
    // Out of hours a thread is kept without asking the model.
    let night = json!({ "jira": board, "assessment": assessment, "work": done, "roots": ["300.1"], "threads": { "300.1": thread("300.1", "¿Está?", "U5", false, "n1") } });
    steps.extend([clock("23:00"), tick(true, night)]);
    steps.extend(dumps());
    steps.push(json!({ "scan": BETA, "force": true }));
    steps.push(json!({ "scan": ALFA, "force": true, "script": script }));
    steps.push(json!({ "changed": ALFA }));
    steps.push(json!({ "scan": ALFA, "force": false, "script": script }));
    steps.extend(dumps());
    steps.extend(talks(&profile, &board, &assessment, &done));
    steps.extend(interruptions(&board, &assessment, &done));
    steps.extend(progress(&assessment, &done));
    steps.extend(edges());
    steps.extend(chat_edges(&profile, &board, &assessment, &done));
    steps.extend(follow_edges(&board, &assessment, &done));
    steps.push(json!({ "off": ["assistants"] }));
    steps.push(json!({ "scan": ALFA, "force": true }));
    steps.push(tick(true, script));
    steps.push(json!({ "stop": true }));
    steps
}

/// The cases, imported threads and repeated requests at the edges of one scan.
fn edges() -> Vec<Value> {
    let at = |time: &str| json!({ "clock": format!("2026-09-09T{time}:00.000Z") });
    let quiet = |key: &str, owner: &str| json!({ "key": key, "fields": { "summary": key, "status": { "name": "To Do", "statusCategory": { "key": "new" } }, "assignee": { "accountId": owner, "displayName": owner }, "updated": "2026-09-08T10:00:00.000Z" } });
    let board = json!({ "pages": [{ "site": SITE, "issues": [quiet("ABC-7", "me"), quiet("ABC-10", "other"), quiet("ABC-11", "me")] }] });
    let script = json!({ "jira": board });
    let case = |n: u32, kind: &str, key: String, state: &str, source: Value| {
        let id = format!("{n:08}-1111-4111-8111-111111111111");
        sql(format!(
            "INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,notify_after,updated_at) VALUES('{id}','{ALFA}','{key}','{kind}','{key}',4,'Motivo','{state}','{source}','[]','f','2000-01-01T00:00:00.000Z','2000-01-01T00:00:00.000Z')"
        ))
    };
    let ticket = |n: u32, key: &str, state: &str, dismissed: bool| {
        let mut source = json!({ "url": format!("{SITE}/browse/{key}") });
        if dismissed {
            source["owner_dismissed"] = json!(true);
        }
        case(n, "jira", format!("jira/{SITE}/{key}"), state, source)
    };
    let mut steps = vec![
        sql("DELETE FROM assistant_portfolio_policy"),
        sql(format!(
            "UPDATE assistant_profiles SET config=json_set(config,'$.active',json('false')) WHERE project_id='{GAMMA}'"
        )),
        ticket(9, "ABC-9", "open", false),
        at("10:00"),
        tick(true, json!({ "jira": { "fail": "uno" } })),
        tick(true, json!({ "jira": { "fail": "dos" } })),
    ];
    steps.extend(dumps());
    steps.extend([
        ticket(7, "ABC-7", "open", false),
        ticket(8, "ABC-8", "closed", true),
        case(12, "contract", "contract/ido".to_owned(), "open", json!({})),
        case(
            13,
            "pr",
            "pr/acme/web/7".to_owned(),
            "open",
            json!({ "repo": "acme/web" }),
        ),
        case(
            14,
            "pr",
            "pr/acme/otro/7".to_owned(),
            "open",
            json!({ "repo": "acme/otro" }),
        ),
    ]);
    // Only an active source of the watched connector brings its thread.
    for (n, connector, status) in [
        (1, format!("'{CONNECTOR}'"), "active"),
        (2, format!("'{CONNECTOR}'"), "removed"),
        (3, "NULL".to_owned(), "active"),
    ] {
        let id = format!("{n:08}-2222-4111-8111-111111111111");
        steps.push(sql(format!("INSERT INTO entities(id,kind,title,updated_at,data) VALUES('{id}','message','m{n}','2026-09-09T09:00:00.000Z','{{\"channel\":\"C11\",\"thread_ts\":\"200{n}.1\"}}')")));
        steps.push(sql(format!("INSERT INTO sources(id,entity_id,connector_id,provider,account,external_id,status) VALUES('{id}','{id}',{connector},'slack','a','t{n}','{status}')")));
    }
    steps.extend([at("10:10"), tick(true, script.clone())]);
    steps.extend(dumps());
    steps.push(sql(format!("UPDATE assistant_profiles SET config=json_set(config,'$.jira_assignee_scope','mine','$.jira_owner','me'),source_overrides=json_set(source_overrides,'$.jira_owner','me') WHERE project_id='{ALFA}'")));
    steps.extend([
        ticket(10, "ABC-10", "closed", true),
        ticket(11, "ABC-11", "open", false),
        at("10:20"),
        tick(true, script.clone()),
    ]);
    steps.extend(dumps());
    // Jira is due again at its interval, and at once when the scan is asked for.
    steps.extend([
        at("10:25"),
        tick(false, script.clone()),
        at("10:27"),
        json!({ "now": true, "script": script }),
        at("10:40"),
        json!({ "pair": ALFA, "script": script }),
    ]);
    steps.extend(dumps());
    steps
}

/// The conversations at the edges of what they read, share, rewrite and cancel.
fn chat_edges(profile: &Value, board: &Value, assessment: &Value, done: &Value) -> Vec<Value> {
    let answered = json!({ "reply": "Va bien.", "delegate": null });
    let script = |more: Value| {
        let mut script =
            json!({ "jira": board, "assessment": assessment, "work": done, "chat": answered });
        for (name, value) in more.as_object().into_iter().flatten() {
            script[name] = value.clone();
        }
        script
    };
    let read = |root: &str| {
        script(
            json!({ "roots": [root], "threads": { root: thread(root, "¿Confirmás ABC-7?", "U5", false, root) } }),
        )
    };
    let plain = script(json!({}));
    let outside = script(json!({ "external": true }));
    let silent = script(json!({ "chat": null }));
    let chat = |project: &str, source: Option<&str>, text: &str, more: Value, script: &Value| {
        let mut asked = json!({ "project": project, "source": source, "text": text });
        for (key, value) in more.as_object().into_iter().flatten() {
            asked[key] = value.clone();
        }
        json!({ "chat": asked, "script": script })
    };
    let overview = |asked: Value, script: &Value| json!({ "overview": asked, "script": script });
    let rows = |count: u32, insert: &str| {
        sql(format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{count}) {insert} FROM n"
        ))
    };
    let slack = "slack/T11/C11/3100.1";
    let jira = format!("jira/{SITE}/ABC-7");
    let now = "2026-09-09T11:00:00.000Z";
    let mut steps = vec![
        sql(format!(
            "UPDATE assistant_profiles SET config=json_set(config,'$.jira_assignee_scope','project'),source_overrides=json_remove(source_overrides,'$.jira_owner') WHERE project_id='{ALFA}'"
        )),
        json!({ "clock": now }),
        sql("DELETE FROM assistant_overview_messages"),
        sql("DELETE FROM assistant_messages"),
        sql("DELETE FROM assistant_work"),
        sql(format!(
            "UPDATE assistant_cases SET state='open' WHERE source_key='{jira}'"
        )),
        tick(true, read("3100.1")),
    ];
    // Cases that tie are ordered by the clock of each process: they get one of their own.
    let settled = sql(
        "UPDATE assistant_cases SET updated_at=printf('2000-01-01T00:00:00.%03dZ',(SELECT count(*) FROM assistant_cases o WHERE o.source_key<assistant_cases.source_key))",
    );
    steps.push(settled.clone());
    let again = |text: &str| json!({ "project": ALFA, "source": slack, "text": text, "mode": "rewrite", "revision": "current" });
    steps.extend([
        chat(ALFA, Some(slack), "Más corto", json!({ "mode": "rewrite", "revision": "current" }), &read("3100.1")),
        overview(again("Más amable"), &read("3100.1")),
        overview(json!({ "text": "¿Cómo va?", "source": slack }), &plain),
        chat(ALFA, Some(slack), "¿Y ABC-10?", json!({}), &plain),
        chat(ALFA, Some(&jira), "¿Qué le contesto?", json!({}), &silent),
        chat(ALFA, Some(&jira), "¿Cómo está?", json!({}), &silent),
        chat(ALFA, Some("meeting/g1"), "¿Y esto?", json!({}), &plain),
        overview(json!({ "text": "¿Cómo va?", "source": "meeting/g1" }), &plain),
        sql(format!("INSERT INTO assistant_work(id,project_id,case_id,role,objective,request_key,state,scope,updated_at) VALUES('foreign','{GAMMA}',(SELECT id FROM assistant_cases WHERE source_key='{jira}'),'pm','Ajeno','w/foreign','done','{{}}','{now}')")),
        overview(json!({ "text": "¿Cómo va?", "work": "w/foreign" }), &plain),
        json!({ "off": ["mcp"] }),
        chat(ALFA, None, "¿Qué está pendiente?", json!({}), &plain),
        overview(json!({ "text": "¿Qué está pendiente?" }), &plain),
        json!({ "off": [] }),
    ]);
    // More messages and tasks than one turn reads, of this and of other conversations.
    steps.push(rows(130, &format!("INSERT INTO assistant_messages(project_id,case_id,role,body,created_at) SELECT '{ALFA}',NULL,'owner','acceso '||i,'{now}'")));
    steps.push(rows(20, &format!("INSERT INTO assistant_messages(project_id,case_id,role,body,created_at) SELECT '{BETA}',NULL,'owner','acceso ajeno '||i,'{now}'")));
    steps.push(rows(20, &format!("INSERT INTO assistant_messages(project_id,case_id,role,body,created_at) SELECT '{ALFA}',(SELECT id FROM assistant_cases WHERE source_key='{slack}'),'owner','acceso del hilo '||i,'{now}'")));
    steps.push(rows(12, &format!("INSERT INTO assistant_work(id,project_id,role,objective,request_key,state,scope,updated_at) SELECT 'n'||i,'{ALFA}','pm','Tarea '||i,'w/n'||i,'done','{{}}',printf('2026-09-09T10:%02d:00.000Z',i)")));
    steps.push(settled.clone());
    steps.push(chat(
        ALFA,
        None,
        "¿Qué pasó con el acceso?",
        json!({}),
        &plain,
    ));
    steps.push(chat(
        ALFA,
        Some(slack),
        "¿Qué pasó con el acceso?",
        json!({}),
        &plain,
    ));
    steps.push(rows(70, &format!("INSERT INTO assistant_overview_messages(role,body,projects,remote,created_at) SELECT 'owner','vieja '||i,'[\"{ALFA}\"]',1,'{now}'")));
    steps.push(sql(format!(
        "UPDATE entities SET data=json_set(data,'$.memory_state','archived') WHERE id='{BETA}'"
    )));
    steps.push(rows(3, &format!("INSERT INTO assistant_overview_messages(role,body,projects,remote,created_at) SELECT 'owner','archivada '||i,'[\"{BETA}\"]',1,'{now}'")));
    steps.push(settled.clone());
    steps.push(overview(json!({}), &plain));
    // Only the earlier messages of the same matter, and all of them fit to leave, leave.
    let kept = |body: &str, case: &str, work: &str, key: &str, project: &str, remote: u8| {
        sql(format!(
            "INSERT INTO assistant_overview_messages(role,body,case_id,work_id,jira_key,projects,remote,created_at) VALUES('owner','{body}',{case},{work},{key},'[\"{project}\"]',{remote},'{now}')"
        ))
    };
    let of_case = format!("(SELECT id FROM assistant_cases WHERE source_key='{jira}')");
    steps.extend([
        kept("del asunto", &of_case, "NULL", "NULL", ALFA, 1),
        kept("de otro asunto", "'otro'", "NULL", "NULL", ALFA, 1),
        kept("de una tarea", &of_case, "'otra'", "NULL", ALFA, 1),
        kept("de un ticket", &of_case, "NULL", "'ABC-99'", ALFA, 1),
        kept("de otro proyecto", &of_case, "NULL", "NULL", GAMMA, 1),
        overview(json!({ "text": "¿Cómo va?", "source": jira }), &plain),
        sql("UPDATE assistant_overview_messages SET remote=0 WHERE body='del asunto'"),
        overview(json!({ "text": "¿Y ahora?", "source": jira }), &plain),
        overview(json!({ "text": "¿Qué hay?" }), &plain),
        sql(format!("UPDATE entities SET data=json_set(data,'$.remote_processing','false') WHERE id='{ALFA}'")),
        overview(json!({ "text": "¿Qué hay en Alfa?" }), &outside),
        sql(format!("UPDATE entities SET data=json_remove(data,'$.remote_processing') WHERE id='{ALFA}'")),
    ]);
    // The clock and the score exactly at the limits of a notice.
    let source = json!({ "connector_id": CONNECTOR, "channel": "C11", "team": "T11", "owner": "U11", "root": "3200.1", "ts": "3200.11", "at": "2026-09-09T10:50:00.000Z", "question": true, "channel_name": "soporte" });
    steps.push(sql(format!("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,notify_after,updated_at) VALUES('00000020-1111-4111-8111-111111111111','{ALFA}','slack/T11/C11/3200.1','slack','Justo',5,'Motivo','open','{source}','[]','f','{now}','{now}')")));
    let mut proposed = profile.clone();
    proposed["threshold"] = json!(5);
    proposed["delay_minutes"] = json!(10);
    steps.push(json!({ "shadow": { "project": ALFA, "profile": proposed } }));
    // A draft of a channel with a name is sent.
    let mut cited = assessment.clone();
    cited["citations"] = json!(["m1"]);
    let memory = json!([{ "id": "m1", "title": "Nota", "text": "El acceso de Alfa se revisa los lunes", "remote": true }]);
    let found = |receipt: Value| {
        script(
            json!({ "assessment": cited, "memory": memory, "receipt": receipt, "roots": ["3300.1"],
            "threads": { "3300.1": thread("3300.1", "¿Lo confirmás?", "U5", false, "3300.1") } }),
        )
    };
    steps.push(tick(true, found(Value::Null)));
    steps.push(sql("UPDATE assistant_cases SET source=json_set(source,'$.channel_name','soporte') WHERE source_key='slack/T11/C11/3300.1'"));
    let accepted = json!({ "project": ALFA, "source": "slack/T11/C11/3300.1", "text": "enviar", "revision": "current" });
    steps.push(json!({ "overview": accepted, "script": found(json!("1800.1")) }));
    // An earlier message that stays on this machine keeps the next turn about everything here.
    steps.push(sql("DELETE FROM assistant_messages"));
    steps.push(sql("DELETE FROM assistant_overview_messages"));
    steps.push(sql(format!("UPDATE assistant_cases SET evidence='[]',source=json_remove(source,'$.remote') WHERE project_id='{ALFA}'")));
    steps.push(sql(format!("INSERT INTO assistant_overview_messages(role,body,projects,remote,created_at) VALUES('owner','privada','[\"{ALFA}\"]',0,'{now}')")));
    steps.push(overview(json!({ "text": "¿Qué más hay?" }), &plain));
    // Two earlier messages of one role about one matter.
    steps.push(overview(
        json!({ "text": "¿Cómo va?", "source": slack }),
        &plain,
    ));
    steps.push(overview(
        json!({ "text": "¿Y ahora qué?", "source": slack }),
        &plain,
    ));
    steps.push(overview(
        json!({ "text": "¿Algo más?", "source": slack }),
        &plain,
    ));
    // A failed answer about a matter whose ticket was verified says why.
    steps.push(chat(
        ALFA,
        Some(slack),
        "¿Cómo está ABC-2?",
        json!({}),
        &silent,
    ));
    steps.push(chat(
        ALFA,
        Some(&jira),
        "¿Cuál es el estado?",
        json!({}),
        &silent,
    ));
    steps.extend(dumps());
    steps.push(json!({ "dump": "SELECT project_id,role,body,evidence FROM assistant_messages ORDER BY seq" }));
    steps.push(json!({ "dump": "SELECT role,body,evidence,remote,projects,jira_key FROM assistant_overview_messages ORDER BY seq" }));
    // A stop while the model answers keeps nothing of the turn, whether it answers or fails.
    for answer in [answered.clone(), Value::Null] {
        let held = script(json!({ "hold": "chat", "chat": answer }));
        for (source, everything) in [(None, false), (Some(slack), false), (None, true)] {
            let asked = json!({ "project": ALFA, "source": source, "text": "¿Seguimos?", "overview": everything });
            steps.push(json!({ "cut": asked, "script": held }));
        }
    }
    steps.push(json!({ "dump": "SELECT role,body FROM assistant_overview_messages ORDER BY seq DESC LIMIT 3" }));
    steps.push(json!({ "dump": "SELECT project_id,role,body FROM assistant_messages ORDER BY seq DESC LIMIT 3" }));
    steps
}

/// What a cycle leaves alone: low scores, archived projects, failed sources and joined requests.
fn follow_edges(board: &Value, assessment: &Value, done: &Value) -> Vec<Value> {
    let script = |more: Value| {
        let mut script = json!({ "jira": board, "assessment": assessment, "work": done });
        for (name, value) in more.as_object().into_iter().flatten() {
            script[name] = value.clone();
        }
        script
    };
    let at = |time: &str| json!({ "clock": format!("2026-09-10T{time}:00.000Z") });
    let open = |root: &str| json!({ "roots": [root], "threads": { root: thread(root, "¿Seguimos?", "U5", false, root) } });
    let threshold = |value: u32| {
        sql(format!(
            "UPDATE assistant_profiles SET config=json_set(config,'$.threshold',{value}) WHERE project_id='{ALFA}'"
        ))
    };
    let now = "2026-09-10T10:00:00.000Z";
    let mut steps = vec![
        sql("DELETE FROM assistant_work"),
        sql("DELETE FROM assistant_cases"),
        sql(format!(
            "UPDATE assistant_profiles SET config=json_set(config,'$.active',json('true')) WHERE project_id='{BETA}'"
        )),
        // Nothing is queued for a case under the threshold of its project.
        threshold(10),
        at("10:00"),
        tick(true, script(open("4100.1"))),
    ];
    steps.extend(dumps());
    steps.push(json!({ "status": true, "script": script(json!({ "gap": "disabled" })) }));
    steps.push(threshold(5));
    // Sources that fail are reported, and contracts that cannot be read close none.
    let policy = json!({ "version": 1, "config": { "notion_contracts": { "database": "collection://aaaaaaaa-1111-4111-8111-111111111111", "areas": ["DevOps"], "area_property": "" } } });
    steps.extend([
        sql(format!("INSERT INTO assistant_portfolio_policy(singleton,value) VALUES(1,'{policy}') ON CONFLICT(singleton) DO UPDATE SET value=excluded.value")),
        sql(format!("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,notify_after,updated_at) VALUES('00000030-1111-4111-8111-111111111111','{ALFA}','contract/x','contract','x',4,'Motivo','open','{{}}','[]','f','{now}','{now}')")),
        at("10:30"),
        tick(true, script(json!({ "prs_fail": "gh caído", "roots_fail": "Slack caído", "notion": [] }))),
    ]);
    steps.extend(dumps());
    steps.push(sql("DELETE FROM assistant_portfolio_policy"));
    // A handled thread settles the case of its own project and root, and no other.
    for (n, project, key) in [
        (31, ALFA, "slack/T11/C11/4200.1"),
        (32, ALFA, "slack/T11/C11/4300.1"),
        (33, GAMMA, "slack/T11/C11/4200.1"),
    ] {
        steps.push(sql(format!("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,notify_after,updated_at) VALUES('000000{n}-1111-4111-8111-111111111111','{project}','{key}','slack','{key}',4,'Motivo','closed','{{\"archive_recheck\":1}}','[]','f','{now}','{now}')")));
    }
    let settled = json!({ "roots": ["4200.1"], "threads": { "4200.1": thread("4200.1", "Gracias", "U11", true, "s1") } });
    steps.extend([at("11:00"), tick(true, script(settled))]);
    steps.extend(dumps());
    // A request joins the one that runs: only a forced one that follows an unforced one reads again.
    // The gap of a project is dropped from the status once the project is archived.
    let archived = |on: bool| {
        let state = if on { "archived" } else { "active" };
        sql(format!(
            "UPDATE entities SET data=json_set(data,'$.memory_state','{state}') WHERE id='{GAMMA}'"
        ))
    };
    let disabled = script(json!({ "gap": "disabled" }));
    steps.push(sql(format!("UPDATE assistant_profiles SET config=json_set(config,'$.active',json('true')) WHERE project_id='{GAMMA}'")));
    steps.extend([archived(false), at("11:30"), tick(true, disabled.clone())]);
    steps.push(json!({ "status": true, "script": disabled }));
    steps.push(archived(true));
    steps.push(json!({ "status": true }));
    // Within the interval of Jira an unforced request joined to another reads nothing again.
    steps.extend([
        at("11:31"),
        json!({ "joined": ALFA, "force": [false, false], "script": script(json!({})) }),
    ]);
    for (time, force) in [
        ("12:00", [false, false]),
        ("13:00", [true, true]),
        ("14:00", [false, true]),
    ] {
        steps.extend([
            at(time),
            json!({ "joined": ALFA, "force": force, "script": script(json!({})) }),
        ]);
    }
    let mut held = script(open("4400.1"));
    held["hold"] = json!("assessment");
    steps.extend([
        at("15:00"),
        json!({ "joined": ALFA, "force": [false, true], "script": held }),
    ]);
    steps.extend(dumps());
    steps
}

#[tokio::test(flavor = "multi_thread")]
async fn scans_of_the_assistants_match() {
    let folder = std::env::temp_dir().join(format!("hub-runtime-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let steps = steps();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(&steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-runtime-reference.mjs"))
        .arg(&theirs)
        .arg(&file)
        .env("REPOSITORY", repository())
        .env("TZ", "America/Argentina/Buenos_Aires")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|text| line(&parse(text).unwrap().to_serde()))
        .collect();
    let ours = ours(&mine, &steps).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(ours, expected, "line {at}: {}", steps[at]);
    }
    assert_eq!(ours.len(), expected.len());
}
