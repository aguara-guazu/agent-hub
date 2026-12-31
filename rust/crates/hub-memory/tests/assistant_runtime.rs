//! The scan of the assistants against 1.0.3: what it reads of each source, the cases and the work it
//! leaves and how its failures show. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::assistants::attention::{Attention, Desk, Exclude};
use hub_memory::assistants::jira::{AssistantJira, LiveEvidence, LiveIssue};
use hub_memory::assistants::model::{AgentModel, Expected, Turn};
use hub_memory::assistants::notifications::{Enabled, NotificationQueue};
use hub_memory::assistants::notion::ContractTracker;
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
    fn run<'a>(&'a self, turn: Turn<'a>, _: &'a Cancel) -> Reply<'a, JsValue, Error> {
        self.call(
            "model",
            json!({ "role": turn.role, "project": turn.project, "prompt": turn.prompt, "input": turn.input.to_serde(), "remoteAllowed": turn.remote_allowed }),
        );
        let name = match turn.expected {
            Expected::Work { .. } => "work",
            _ => "assessment",
        };
        let answer = self.script()[name].clone();
        Box::pin(async move {
            match answer.is_null() {
                true => Err(refused(500, "sin respuesta")),
                false => Ok(JsValue::from(&answer)),
            }
        })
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
        Box::pin(async { Err(refused(500, "sin envíos")) })
    }
}

/// What the attention and the work read, as the module will give it to them.
struct Sources {
    world: Arc<World>,
    jira: Arc<AssistantJira>,
}

impl Desk for Sources {
    fn lookup<'a>(
        &'a self,
        project: &'a str,
        _: &'a str,
        _: Exclude,
    ) -> Reply<'a, Vec<JsValue>, Error> {
        self.world.call("lookup", json!({ "project": project }));
        Box::pin(async { Ok(Vec::new()) })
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
    fn contract_evidence<'a>(&'a self, _: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn contracts_enabled(&self) -> bool {
        false
    }
    fn activities<'a>(&'a self, _: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async { Ok(Vec::new()) })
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

fn resident(store: &Store, world: &Arc<World>, directory: &Path) -> Arc<Resident> {
    let switches = world.clone();
    let enabled: Enabled = Arc::new(move |id: &str| switches.on(id));
    let jira = Arc::new(AssistantJira::new(
        store.clone(),
        Some(world.clone() as Arc<dyn JiraReader>),
    ));
    let desk: Arc<dyn Desk> = Arc::new(Sources {
        world: world.clone(),
        jira: jira.clone(),
    });
    let parts = Parts {
        desk: desk.clone(),
        attention: Arc::new(Attention::new(store.clone(), world.clone(), desk.clone())),
        work: Arc::new(WorkQueue::new(
            store.clone(),
            world.clone(),
            desk,
            directory.to_owned(),
        )),
        jira,
        contracts: ContractTracker::new(store.clone(), None, Arc::new(|| false)),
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
    Resident::new(store.clone(), enabled, parts, outside)
}

/// The keys of every object in order, and the identifiers each side draws at random blanked.
fn level(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(level).collect(),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            // `now()` of the memory is the clock of each process.
            let entry = |key: &String| {
                let drawn = key == "updated_at" || key == "observed_at";
                let value = if drawn { json!("*") } else { level(&map[key]) };
                (key.clone(), value)
            };
            Value::Object(keys.into_iter().map(entry).collect())
        }
        Value::String(text)
            if text.len() == 36
                && uuid::Uuid::parse_str(text).is_ok()
                && !text.contains("-1111-4111-8111-") =>
        {
            json!("*")
        }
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

async fn ours(memory: &Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    let resident = resident(&store, &world, memory);
    let mut answers = Vec::new();
    for step in steps {
        *world.script.lock().unwrap() = step["script"].clone();
        world.calls.lock().unwrap().clear();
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
            } else if let Some(project) = step["changed"].as_str() {
                resident.tracking_changed(project);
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
    steps.push(json!({ "off": ["assistants"] }));
    steps.push(json!({ "scan": ALFA, "force": true }));
    steps.push(tick(true, script));
    steps.push(json!({ "stop": true }));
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
