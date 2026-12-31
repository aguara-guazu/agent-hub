//! The routes of the assistants against 1.0.3, with the module on, off and on again. Needs `node`
//! and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Nobody, context, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::ai::QueryVectors;
use hub_memory::assistants::close_shadow::CloseSources;
use hub_memory::assistants::model::{AgentModel, Turn};
use hub_memory::assistants::module::{Assistants, ResidentTeams, Surroundings};
use hub_memory::assistants::portfolio::Origins;
use hub_memory::assistants::project_model::Gap;
use hub_memory::assistants::runtime::{ModelGaps, Wake};
use hub_memory::assistants::signals::Gh;
use hub_memory::projects::operations::Tracking;
use hub_memory::schedules::git::{Git, Probe};
use hub_memory::service::admission::Admission;
use hub_memory::sql::write;
use hub_memory::store::Store;
use hub_memory::{Cancel, Clock, Error, Module, Reply, Request};
use hub_store::Database;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

const ONE: &str = "11111111-1111-4111-8111-111111111111";
const TWO: &str = "22222222-1111-4111-8111-111111111111";
const CASE: &str = "33333333-1111-4111-8111-111111111111";
const OTHER: &str = "44444444-1111-4111-8111-111111111111";
const ZONE: &str = "America/Argentina/Buenos_Aires";
const AT: &str = "2026-09-07T10:00:00.000Z";

#[derive(Default)]
struct World {
    now: AtomicI64,
    off: Mutex<HashSet<String>>,
    closed: Mutex<Vec<Value>>,
    /// Cycles that asked to stay awake.
    cycles: AtomicUsize,
    /// While set, a scan waits on it before reading anything.
    hold: Mutex<Option<Arc<Semaphore>>>,
    held: AtomicUsize,
    /// The next answer of the model, and the modules turned off while it was thinking.
    thought: Mutex<Option<(Vec<&'static str>, Value)>>,
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl hub_memory::Switches for World {
    fn enabled(&self, module: ModuleId) -> bool {
        !self.off.lock().unwrap().contains(module.as_str())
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
    fn run<'a>(&'a self, _: Turn<'a>, _: &'a Cancel) -> Reply<'a, JsValue, Error> {
        Box::pin(async {
            let Some((off, answer)) = self.thought.lock().unwrap().take() else {
                return Err(ContractError::internal().into());
            };
            let mut turned = self.off.lock().unwrap();
            turned.extend(off.iter().map(|module| (*module).to_owned()));
            Ok(JsValue::from(&answer))
        })
    }
}

impl ModelGaps for World {
    fn gap<'a>(&'a self, _: &'a str) -> Reply<'a, Option<Gap>, Error> {
        Box::pin(async {
            let hold = self.hold.lock().unwrap().clone();
            if let Some(hold) = hold {
                self.held.fetch_add(1, Ordering::SeqCst);
                hold.acquire().await.unwrap().forget();
            }
            Ok(None)
        })
    }
}

impl Gh for World {
    fn run<'a>(&'a self, _: &'a [&'a str]) -> Reply<'a, String, Error> {
        Box::pin(async { Err(ContractError::internal().into()) })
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
    fn keep(&self, awake: bool) {
        if awake {
            self.cycles.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl ResidentTeams for World {
    fn close<'a>(&'a self, project: Option<&'a str>) -> Reply<'a, ()> {
        self.closed.lock().unwrap().push(json!(project));
        Box::pin(async { Ok(()) })
    }
}

fn sql(query: String) -> Value {
    json!({ "sql": query })
}

fn get(url: impl AsRef<str>) -> Value {
    json!({ "method": "GET", "url": url.as_ref() })
}

fn post(url: impl AsRef<str>, body: Value) -> Value {
    json!({ "method": "POST", "url": url.as_ref(), "body": body })
}

fn put(url: impl AsRef<str>, body: Value) -> Value {
    json!({ "method": "PUT", "url": url.as_ref(), "body": body })
}

fn steps() -> Vec<Value> {
    let mut steps = vec![json!({ "clock": "2026-09-07T13:00:00.000Z" })];
    for (id, title) in [(ONE, "Uno"), (TWO, "Dos")] {
        steps.push(sql(format!("INSERT INTO entities(id,kind,title,data,created_at,updated_at) VALUES('{id}','project','{title}','{{}}','{AT}','{AT}')")));
        steps.push(sql(format!("INSERT INTO assistant_profiles(project_id,config,version) VALUES('{id}','{{\"active\":false,\"timezone\":\"{ZONE}\"}}',0)")));
    }
    for (id, key, state, score) in [(CASE, "a", "open", 8), (OTHER, "b", "closed", 5)] {
        steps.push(sql(format!("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,draft,revision,updated_at,notify_after) VALUES('{id}','{ONE}','pr/{key}','pr','Asunto {key}',{score},'Motivo','{state}','{{}}','[]','f','',1,'{AT}','{AT}')")));
    }
    steps.push(sql(format!("INSERT INTO assistant_messages(project_id,case_id,role,body,evidence,created_at) VALUES('{ONE}','{CASE}','owner','hola','[]','{AT}')")));
    steps.push(sql(format!("INSERT INTO connectors(id,provider,name,config,project_ids,enabled,updated_at) VALUES('{OTHER}','slack','Canales','{{\"channel_ids\":[\"C11\"]}}','[]',1,'{AT}')")));

    // What a process left halfway, found by the first request.
    for (row, holder) in [
        ("r1", "NULL"),
        ("r2", "999999999"),
        ("r3", "1"),
        ("r4", "0"),
    ] {
        steps.push(sql(format!("INSERT INTO assistant_work(id,project_id,request_key,role,objective,state,scope,lease_pid,updated_at) VALUES('{row}','{TWO}','{row}','pm','o','running','{{\"version\":0}}',{holder},'{AT}')")));
        steps.push(sql(format!("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,sender_pid,source,evidence,fingerprint,draft,revision,updated_at,notify_after) VALUES('{row}','{TWO}','slack/{row}','slack','Envío {row}',3,'Motivo','sending',{holder},'{{}}','[]','f','',1,'{AT}','{AT}')")));
    }

    let project = format!("/api/assistants/projects/{ONE}");
    let work = format!("/api/assistants/work/{ONE}");
    steps.push(get("/api/assistants/settings"));
    // The recovery dates its rows with the wall clock, which would decide their order.
    for table in ["assistant_work", "assistant_cases"] {
        steps.push(sql(format!(
            "UPDATE {table} SET updated_at='{AT}' WHERE id LIKE 'r_'"
        )));
    }
    steps.push(get(format!("/api/assistants/work/{TWO}")));
    steps.push(get("/api/assistants/inbox?limit=100&state=all"));
    for table in ["assistant_work", "assistant_cases"] {
        steps.push(sql(format!("DELETE FROM {table} WHERE id LIKE 'r_'")));
    }
    steps.extend([
        get("/api/assistants/settings"),
        put("/api/assistants/settings", json!({ "version": 9, "config": {} })),
        put("/api/assistants/settings", json!({ "version": 0, "config": { "threshold": 7, "timezone": ZONE } })),
        put("/api/assistants/settings", json!({ "version": 1, "config": { "threshold": 11 } })),
        post("/api/assistants/scan", json!({})),
        get("/api/assistants/projects"),
        get(&project),
        get("/api/assistants/projects/no"),
        get(format!("/api/assistants/projects/{CASE}")),
        post(&work, json!({ "role": "pm", "objective": "x", "request_id": OTHER })),
        put(&project, json!({ "version": 4, "config": { "active": true, "timezone": ZONE } })),
        put(&project, json!({ "version": 1, "config": { "active": true, "timezone": ZONE, "threshold": 7 } })),
        sql(format!("INSERT INTO assistant_work(id,project_id,request_key,role,objective,state,scope,updated_at) VALUES('{CASE}','{ONE}','k1','pm','o','blocked','{{\"version\":2}}','{AT}')")),
        get("/api/assistants/inbox"),
        get("/api/assistants/inbox?limit=1&state=all"),
        get("/api/assistants/inbox?limit=1&offset=1&state=history"),
        get("/api/assistants/inbox?limit=0"),
        get("/api/assistants/inbox?q=asunto%20a&state=attention"),
        get(format!("/api/assistants/cases/{CASE}")),
        get(format!("/api/assistants/cases/{TWO}")),
        get(format!("{project}/chat")),
        post(format!("{project}/chat"), json!({ "text": " " })),
        post(format!("{project}/chat"), json!({ "text": "a", "extra": 1 })),
        post("/api/assistants/chat", json!({ "text": "a", "mode": "rewrite" })),
        post("/api/assistants/cases/dismiss", json!({ "ids": [] })),
        post("/api/assistants/cases/dismiss", json!({ "ids": [CASE] })),
        get("/api/assistants/inbox?state=history"),
        post("/api/assistants/cases/restore", json!({ "ids": [CASE] })),
        post(format!("/api/assistants/slack/{CASE}/approve"), json!({ "revision": 0 })),
        get("/api/assistants/work"),
        get(&work),
        post(format!("{work}/{CASE}/retry"), json!({})),
        post(format!("{work}/{CASE}/retry"), json!({})),
        post(&work, json!({ "role": "pm", "objective": "Revisar", "request_id": OTHER })),
        post(&work, json!({ "role": "boss", "objective": "x", "request_id": OTHER })),
        get("/api/assistants/notices"),
        post("/api/assistants/notices/claim", json!({ "consumer": OTHER })),
        post("/api/assistants/notices/claim", json!({})),
        get(format!("/api/assistants/notices/{TWO}")),
        post(format!("/api/assistants/notices/{TWO}/seen"), json!({ "revision": 1 })),
        post(format!("/api/assistants/automations/{ONE}/close/compare"), json!({ "other": 1 })),
        json!({ "off": ["connections"], "changed": "connections" }),
        get(&project),
        post(format!("{project}/chat"), json!({ "text": "a", "mode": "rewrite" })),
        post(format!("/api/assistants/slack/{CASE}/approve"), json!({ "revision": 1 })),
        json!({ "off": ["schedules"], "changed": "schedules" }),
        post(format!("/api/assistants/automations/{ONE}/close/compare"), json!({})),
        json!({ "off": ["assistants"], "changed": "assistants" }),
        get("/api/assistants/settings"),
        get("/api/assistants/inbox"),
        post("/api/assistants/scan", json!({})),
        json!({ "off": [], "changed": "assistants" }),
        get("/api/assistants/settings"),
        get("/api/assistants/inbox"),
        put(&project, json!({ "version": 2, "config": { "active": false, "timezone": ZONE, "threshold": 7 } })),
        json!({ "tracking": ONE }),
        sql(format!("INSERT INTO project_archive_state(project_id,archived_at,version) VALUES('{TWO}','{AT}',1)")),
        json!({ "tracking": TWO }),
    ]);
    steps.extend(edges());
    steps
}

/// What the lists leave out and in which order, and what a module turned off refuses.
fn edges() -> Vec<Value> {
    let project = format!("/api/assistants/projects/{ONE}");
    let work = format!("/api/assistants/work/{ONE}");
    let chat = format!("{project}/chat");
    let early = "2026-09-07T09:00:00.000Z";
    let late = "2026-09-07T11:00:00.000Z";
    let mut steps = vec![json!({ "off": [], "changed": "connections" })];
    for (row, at) in [
        ("55555555-1111-4111-8111-111111111111", early),
        ("66666666-1111-4111-8111-111111111111", late),
        ("77777777-1111-4111-8111-111111111111", early),
    ] {
        steps.push(sql(format!("INSERT INTO assistant_work(id,project_id,request_key,role,objective,state,scope,updated_at) VALUES('{row}','{ONE}','{row}','pm','o','blocked','{{\"version\":0}}','{at}')")));
        steps.push(sql(format!("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,draft,revision,updated_at,notify_after) VALUES('{row}','{ONE}','pr/{row}','pr','Orden {row}',8,'Motivo','open','{{}}','[]','f','',1,'{at}','{at}')")));
    }
    steps.push(sql(format!("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,draft,revision,updated_at,notify_after) VALUES('88888888-1111-4111-8111-111111111111','{ONE}','jira/j1','jira','Ticket',9,'Motivo','open','{{\"jira_verification\":\"verified\",\"assignee_account_id\":\"me\"}}','[]','f','',1,'{AT}','{AT}')")));
    steps.push(sql(format!("UPDATE assistant_profiles SET config=json_set(config,'$.jira_owner','me') WHERE project_id='{ONE}'")));
    steps.push(sql(format!("INSERT INTO assistant_source_cursors(project_id,source_key,scanned_at) VALUES('{ONE}','jira/verified','2026-09-07T12:55:00.000Z') ON CONFLICT DO UPDATE SET scanned_at=excluded.scanned_at")));
    // A task of the archived project.
    steps.push(sql(format!("INSERT INTO assistant_work(id,project_id,request_key,role,objective,state,scope,updated_at) VALUES('99999999-1111-4111-8111-111111111111','{TWO}','99999999-1111-4111-8111-111111111111','pm','o','blocked','{{\"version\":0}}','{late}')")));
    for (name, provider, enabled, projects) in [
        ("apagada", "slack", 0, "[]".to_owned()),
        ("tickets", "jira", 1, "[]".to_owned()),
        ("ajena", "slack", 1, format!("[\"{TWO}\"]")),
        ("propia", "slack", 1, format!("[\"{ONE}\"]")),
    ] {
        steps.push(sql(format!("INSERT INTO connectors(id,provider,name,config,project_ids,enabled,updated_at) VALUES('{name}','{provider}','{name}','{{\"channel_ids\":[\"C22\"]}}','{projects}',{enabled},'{AT}')")));
    }
    steps.push(sql(format!("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<125) INSERT INTO assistant_messages(project_id,case_id,role,body,evidence,created_at) SELECT '{ONE}',NULL,'owner','mensaje '||i,'[]','{AT}' FROM n")));
    // Rows dated by the wall clock would be ordered by it, and ties by identifiers drawn at random.
    steps.push(sql("UPDATE assistant_work SET updated_at='2026-09-07T10:00:00.'||substr('000'||rowid,-3)||'Z' WHERE id NOT LIKE '%-1111-4111-%' OR request_key='k1'".to_owned()));
    steps.extend([
        get("/api/assistants/work"),
        get(&work),
        get(&project),
        get(&chat),
        get("/api/assistants/inbox?limit=100&state=attention"),
        json!({ "off": ["mcp"], "changed": "mcp" }),
        get("/api/assistants/inbox?limit=100&state=attention"),
        json!({ "off": [], "changed": "mcp" }),
        post("/api/assistants/cases/dismiss", json!({ "ids": ["55555555-1111-4111-8111-111111111111"] })),
        get("/api/assistants/inbox?limit=100&state=history"),
        post("/api/assistants/cases/restore", json!({ "ids": ["55555555-1111-4111-8111-111111111111"] })),
        get("/api/assistants/inbox?limit=100&state=attention"),
        post("/api/assistants/slack/66666666-1111-4111-8111-111111111111/approve", json!({ "revision": 1 })),
        post("/api/assistants/chat", json!({ "text": "hola" })),
        post(
            format!("/api/assistants/automations/{CASE}/close/compare"),
            json!({}),
        ),
        json!({ "off": ["connections"], "changed": "connections" }),
        post(&chat, json!({ "text": "hola" })),
        json!({ "off": ["memory"], "changed": "memory" }),
        get("/api/assistants/work"),
        get(&work),
        get(&chat),
        json!({ "off": [], "changed": "memory" }),
        json!({ "off": [], "changed": "connections" }),
        sql(format!("UPDATE assistant_profiles SET config=json_set(config,'$.active',json('true')) WHERE project_id='{ONE}'")),
        post(format!("{project}/scan"), json!({})),
        // A Sunday: only a scan that was asked for runs.
        json!({ "clock": "2026-09-13T13:00:00.000Z" }),
        post(format!("{project}/scan"), json!({})),
    ]);
    steps
}

/// The route of a path and the values of its parameters; a literal segment wins over a parameter.
fn matched(
    assistants: &Assistants,
    method: &str,
    path: &str,
) -> (&'static hub_memory::Route, Vec<(String, String)>) {
    let parts: Vec<_> = path.split('/').collect();
    let mut found: Vec<_> = assistants
        .routes()
        .iter()
        .filter(|route| route.method == method)
        .filter_map(|route| {
            let wanted: Vec<_> = route.path.split('/').collect();
            let mut params = Vec::new();
            let fits = wanted.len() == parts.len()
                && wanted.iter().zip(&parts).all(|(want, part)| {
                    let name = want.strip_prefix(':');
                    if let Some(name) = name {
                        params.push((name.to_owned(), (*part).to_owned()));
                    }
                    name.is_some() || want == part
                });
            fits.then_some((route, params))
        })
        .collect();
    found.sort_by_key(|(_, params)| params.len());
    found.into_iter().next().unwrap()
}

fn request(step: &Value) -> (String, Request) {
    let url = step["url"].as_str().unwrap();
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let query = url::form_urlencoded::parse(query.as_bytes())
        .map(|(key, value)| (key.as_ref().into(), JsValue::from(&json!(value))))
        .collect();
    let request = Request {
        params: Vec::new(),
        query: JsValue::Object(query),
        headers: Vec::new(),
        body: step.get("body").map(JsValue::from),
        actor: Some("owner".to_owned()),
        cancel: Cancel::never(),
    };
    (path.to_owned(), request)
}

fn assembled(memory: &Path, world: &Arc<World>) -> (Assistants, Database) {
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    let close = CloseSources {
        store: store.clone(),
        zone: Arc::new(|| ZONE.to_owned()),
        automation: None,
        jira: None,
    };
    let surroundings = Surroundings {
        model: world.clone(),
        gaps: world.clone(),
        web: Arc::new(Nobody),
        queries: Arc::new(QueryVectors::new(Arc::new(Nobody))),
        jira_reader: None,
        notion: None,
        calendar: None,
        gh: world.clone(),
        origins: Origins::new(world.clone(), world.clone()),
        wake: world.clone(),
        teams: world.clone(),
        close,
    };
    let admission = Arc::new(Admission::new(store.context.clone()));
    (Assistants::new(store, admission, surroundings), db)
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let (assistants, db) = assembled(memory, &world);
    let mut answers = Vec::new();
    for step in steps {
        world.closed.lock().unwrap().clear();
        let answer = if let Some(time) = step["clock"].as_str() {
            world.now.store(parse_date(time).unwrap(), Ordering::SeqCst);
            Value::Null
        } else if let Some(query) = step["sql"].as_str() {
            let query = query.to_owned();
            write(&db, move |sql| Ok(sql.query(&query, &[]).map(drop)?))
                .await
                .unwrap();
            Value::Null
        } else if let Some(off) = step["off"].as_array() {
            let off = off.iter().map(|id| id.as_str().unwrap().to_owned());
            *world.off.lock().unwrap() = off.collect();
            let changed = ModuleId::parse(step["changed"].as_str().unwrap()).unwrap();
            assistants.modules_changed(changed).await.unwrap();
            Value::Null
        } else if let Some(project) = step["tracking"].as_str() {
            assistants.changed(project).await.unwrap();
            Value::Null
        } else {
            let (path, mut request) = request(step);
            let method = step["method"].as_str().unwrap();
            let (route, params) = matched(&assistants, method, &path);
            request.params = params;
            match assistants.handle(route, request).await {
                Ok(response) => {
                    let hub_memory::Body::Json(body) = response.body else {
                        panic!("a body that is not JSON")
                    };
                    let body = parse(&stringify(&body)).unwrap();
                    json!([response.status, body.to_serde()])
                }
                Err(error) => json!([error.status, { "detail": error.message }]),
            }
        };
        let closed = world.closed.lock().unwrap().clone();
        answers.push(stringify(&JsValue::from(&json!([answer, closed]))));
    }
    assistants.close().await.unwrap();
    db.close();
    answers
}

/// A text without the identifiers drawn at random and the instants of the wall clock.
fn blanked(text: &str) -> String {
    let ids = "[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}";
    let instants = r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(\.\d+)?Z?";
    let mut plain = text.to_owned();
    for pattern in [ids, instants] {
        let pattern = regress::Regex::new(pattern).unwrap();
        for found in pattern.find_iter(text) {
            let found = &text[found.range()];
            if !found.contains("-1111-4111-8111-") && !found.starts_with("2026-09") {
                plain = plain.replace(found, "*");
            }
        }
    }
    plain
}

#[tokio::test(flavor = "multi_thread")]
async fn routes_answer_as_1_0_3() {
    let folder = std::env::temp_dir().join(format!("hub-routes-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let steps = steps();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(&steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-routes-reference.mjs"))
        .arg(&theirs)
        .arg(&file)
        .env("REPOSITORY", repository())
        .env("TZ", ZONE)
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
        .map(|text| stringify(&parse(text).unwrap()))
        .collect();
    let ours = ours(&mine, &steps).await;
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(ours.len(), expected.len());
    for ((step, ours), theirs) in steps.iter().zip(&ours).zip(&expected) {
        assert_eq!(blanked(ours), blanked(theirs), "{step}");
    }
}

/// The status a read of the settings answers with.
async fn status(assistants: &Assistants) -> u16 {
    let step = get("/api/assistants/settings");
    let (path, request) = request(&step);
    let (route, _) = matched(assistants, "GET", &path);
    match assistants.handle(route, request).await {
        Ok(response) => response.status,
        Err(error) => error.status,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_and_a_close_stop_the_clock_and_the_requests() {
    let folder = std::env::temp_dir().join(format!("hub-life-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    let world = Arc::new(World::default());
    let now = parse_date("2026-09-07T13:00:00.000Z").unwrap();
    world.now.store(now, Ordering::SeqCst);
    let (assistants, db) = assembled(&folder, &world);
    write(&db, |sql| Ok(sql.query("SELECT 1", &[]).map(drop)?))
        .await
        .unwrap();
    let steps = async {
        assistants.start();
        assert_eq!(status(&assistants).await, 200);
        assistants.pause().await.unwrap();
        assert_eq!(status(&assistants).await, 409);
        assistants.resume().await.unwrap();
        assert_eq!(status(&assistants).await, 200);
        assistants
            .modules_changed(ModuleId::Connections)
            .await
            .unwrap();
        assert_eq!(status(&assistants).await, 200);
        assistants.close().await.unwrap();
        assistants.close().await.unwrap();
        assert_eq!(status(&assistants).await, 409);
        assert_eq!(assistants.busy().await.unwrap().work, 0);
        assert!(world.closed.lock().unwrap().is_empty());
    };
    let limit = std::time::Duration::from_secs(20);
    tokio::time::timeout(limit, steps).await.unwrap();
    db.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Waits without leaving the runtime idle, so that a paused clock does not move on its own.
async fn until(mut done: impl FnMut() -> bool) {
    let limit = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < limit, "it never happened");
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Lets whatever was woken run to its end.
async fn settle(assistants: &Assistants) {
    let mut quiet = 0;
    let limit = Instant::now() + Duration::from_secs(20);
    while quiet < 100 {
        assert!(Instant::now() < limit, "it never settled");
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(1));
        quiet = match assistants.busy().await.unwrap().work {
            0 => quiet + 1,
            _ => 0,
        };
    }
}

async fn elapse(assistants: &Assistants, seconds: u64) {
    tokio::time::advance(Duration::from_secs(seconds)).await;
    settle(assistants).await;
}

/// The first cycle of a clock just started. Timers round up to the millisecond, so a paused clock
/// has to move for the first one to be due.
async fn begun(assistants: &Assistants) {
    settle(assistants).await;
    tokio::time::advance(Duration::from_millis(2)).await;
    settle(assistants).await;
}

/// The assistants over one followed project that asks to keep the machine awake.
async fn following(name: &str) -> (Arc<World>, Assistants, Database, PathBuf) {
    let folder = std::env::temp_dir().join(format!("hub-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    let world = Arc::new(World::default());
    let now = parse_date("2026-09-07T13:00:00.000Z").unwrap();
    world.now.store(now, Ordering::SeqCst);
    let (assistants, db) = assembled(&folder, &world);
    for query in [
        format!(
            "INSERT INTO entities(id,kind,title,data,created_at,updated_at) VALUES('{ONE}','project','Uno','{{}}','{AT}','{AT}')"
        ),
        format!(
            "INSERT INTO assistant_profiles(project_id,config,version) VALUES('{ONE}','{{\"active\":true,\"keep_awake\":true,\"timezone\":\"{ZONE}\"}}',0)"
        ),
    ] {
        write(&db, move |sql| Ok(sql.query(&query, &[]).map(drop)?))
            .await
            .unwrap();
    }
    (world, assistants, db, folder)
}

#[tokio::test]
async fn the_clock_runs_a_cycle_every_45_seconds() {
    let (world, assistants, db, folder) = following("clock").await;
    let cycles = || world.cycles.load(Ordering::SeqCst);
    tokio::time::pause();
    assistants.start();
    begun(&assistants).await;
    assert_eq!(cycles(), 1);
    elapse(&assistants, 20).await;
    // A second start keeps the clock that is running.
    assistants.start();
    begun(&assistants).await;
    assert_eq!(cycles(), 1);
    elapse(&assistants, 24).await;
    assert_eq!(cycles(), 1);
    elapse(&assistants, 1).await;
    assert_eq!(cycles(), 2);
    elapse(&assistants, 45).await;
    assert_eq!(cycles(), 3);

    assistants.pause().await.unwrap();
    elapse(&assistants, 90).await;
    assert_eq!(cycles(), 3);
    assistants.resume().await.unwrap();
    begun(&assistants).await;
    assert_eq!(cycles(), 4);

    world.off.lock().unwrap().insert("assistants".to_owned());
    assistants
        .modules_changed(ModuleId::Assistants)
        .await
        .unwrap();
    elapse(&assistants, 90).await;
    assert_eq!(cycles(), 4);
    world.off.lock().unwrap().clear();
    assistants
        .modules_changed(ModuleId::Assistants)
        .await
        .unwrap();
    begun(&assistants).await;
    assert_eq!(cycles(), 5);

    assistants.close().await.unwrap();
    elapse(&assistants, 90).await;
    assert_eq!(cycles(), 5);
    db.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn work_in_course_counts_as_busy_and_holds_a_close() {
    let (world, assistants, db, folder) = following("busy").await;
    let held = || world.held.load(Ordering::SeqCst);
    let hold = Arc::new(Semaphore::new(0));
    *world.hold.lock().unwrap() = Some(hold.clone());
    let busy = async || assistants.busy().await.unwrap().work;

    // A request that scans.
    let asking = assistants.clone();
    let request_of_scan = tokio::spawn(async move {
        let step = post(format!("/api/assistants/projects/{ONE}/scan"), json!({}));
        let (path, mut request) = request(&step);
        let (route, params) = matched(&asking, "POST", &path);
        request.params = params;
        asking
            .handle(route, request)
            .await
            .map(|answer| answer.status)
    });
    until(|| held() == 1).await;
    assert_eq!(busy().await, 1);
    hold.add_permits(1);
    assert_eq!(request_of_scan.await.unwrap().unwrap(), 200);
    assert_eq!(busy().await, 0);

    // A cycle of the clock.
    assistants.start();
    until(|| held() == 2).await;
    assert_eq!(busy().await, 1);
    assistants.pause().await.unwrap();
    assert_eq!(busy().await, 1);
    let closing = assistants.clone();
    let closing = tokio::spawn(async move { closing.close().await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!closing.is_finished());
    hold.add_permits(1);
    closing.await.unwrap().unwrap();
    assert_eq!(busy().await, 0);
    db.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_in_course_does_not_use_a_module_turned_off_meanwhile() {
    let (world, assistants, db, folder) = following("meanwhile").await;
    let answer =
        json!({ "reply": "Lo encargo.", "delegate": { "role": "pm", "objective": "Revisar" } });
    let queued = || async {
        write(&db, |sql| {
            let rows = sql.query("SELECT count(*) AS n FROM assistant_work", &[])?;
            Ok(rows[0].number("n"))
        })
        .await
        .unwrap()
    };
    for (off, tasks) in [(vec!["agents"], 0.0), (Vec::new(), 1.0)] {
        *world.thought.lock().unwrap() = Some((off, answer.clone()));
        let step = post(
            format!("/api/assistants/projects/{ONE}/chat"),
            json!({ "text": "Encargalo" }),
        );
        let (path, mut request) = request(&step);
        let (route, params) = matched(&assistants, "POST", &path);
        request.params = params;
        let status = assistants.handle(route, request).await.map(|a| a.status);
        assert_eq!(status.unwrap(), 200);
        assert!(world.thought.lock().unwrap().is_none());
        assert_eq!(queued().await, Some(tasks));
        world.off.lock().unwrap().clear();
    }
    assistants.close().await.unwrap();
    db.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Turning the module off waits for the cycle in course, as 1.0.3, and closes the resident teams.
#[tokio::test(flavor = "multi_thread")]
async fn a_module_turned_off_lets_the_cycle_in_course_end() {
    let (world, assistants, db, folder) = following("switched").await;
    let hold = Arc::new(Semaphore::new(0));
    *world.hold.lock().unwrap() = Some(hold.clone());
    assistants.start();
    until(|| world.held.load(Ordering::SeqCst) == 1).await;

    world.off.lock().unwrap().insert("assistants".to_owned());
    let switching = assistants.clone();
    let switching =
        tokio::spawn(async move { switching.modules_changed(ModuleId::Assistants).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!switching.is_finished());
    hold.add_permits(1);
    switching.await.unwrap().unwrap();
    assert_eq!(assistants.busy().await.unwrap().work, 0);
    assert!(!world.closed.lock().unwrap().is_empty());
    assistants.close().await.unwrap();
    db.close();
    std::fs::remove_dir_all(&folder).unwrap();
}
