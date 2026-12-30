//! The memory from its opening to its close. What it answers is compared with 1.0.3, that needs
//! `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{AllOn, context, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::JsValue;
use hub_memory::service::admission::{Admission, Work};
use hub_memory::service::revisions::Revisions;
use hub_memory::service::{Config, Memory, ROUTES, Wiring};
use hub_memory::skills::Skills;
use hub_memory::{
    Body, Busy, Call, Cancel, Clock, Doors, Host, Module, Reply, Request, Response, Signals,
    Switches, SystemClock,
};
use hub_store::snapshot::SnapshotOptions;
use hub_store::vault::Vault;
use hub_store::{Database, DatabaseOptions, Param, Secret};
use serde_json::{Value, json};

struct Session;

impl Doors for Session {
    fn session<'a>(&'a self, request: &'a Request) -> Reply<'a, String> {
        Box::pin(async {
            match request.header("authorization") {
                Some("session") => Ok("user".to_owned()),
                _ => Err(ContractError::new(401, "sin sesión")),
            }
        })
    }
    fn update<'a>(&'a self, _: &'a Request) -> Reply<'a, ()> {
        Box::pin(async { Err(ContractError::internal()) })
    }
}

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let id = std::process::id();
        let folder = std::env::temp_dir().join(format!("hub-service-{name}-{id}"));
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
    fn file(&self) -> PathBuf {
        self.0.join("memory-v1.sqlite")
    }
    fn sql(&self, statements: &[&str]) {
        let db = Database::open(&self.file(), DatabaseOptions::default()).unwrap();
        for statement in statements {
            db.query(*statement, vec![]).wait().unwrap();
        }
        db.close();
    }
    fn json(&self, query: &str) -> Value {
        let db = Database::open(&self.file(), DatabaseOptions::default()).unwrap();
        let rows = db.query(query, vec![]).wait().unwrap();
        db.close();
        rows[0].json("value").unwrap().unwrap().to_serde()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(folder: &Path, switches: Arc<dyn Switches>) -> Config {
    Config {
        directory: folder.to_owned(),
        logs: folder.join("logs"),
        host: Host {
            version: "1.0.3".to_owned(),
            system: "SYSTEM".to_owned(),
            home: std::env::home_dir().unwrap(),
        },
        switches,
        google_redirect_url: "http://127.0.0.1:1/api/memory/google/callback".to_owned(),
        snapshots: SnapshotOptions {
            hub_database: Some(folder.join("hub.db")),
            ..SnapshotOptions::default()
        },
    }
}

fn skills(_: &Wiring) -> Vec<Arc<dyn Module>> {
    vec![Arc::new(Skills)]
}

fn memory(folder: &Folder) -> Memory {
    Memory::new(config(&folder.0, Arc::new(AllOn)), skills)
}

/// The request of the fixture, with the route it goes to.
fn request(asked: &Value) -> (&'static hub_memory::Route, Request) {
    let url = asked["url"].as_str().unwrap();
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let mut params = Vec::new();
    let route = ROUTES.iter().find(|route| {
        params.clear();
        let (ours, theirs) = (route.path.split('/'), path.split('/'));
        route.method == asked["method"]
            && ours.clone().count() == theirs.clone().count()
            && ours.zip(theirs).all(|(ours, theirs)| {
                let name = ours.strip_prefix(':');
                params.extend(name.map(|name| (name.to_owned(), theirs.to_owned())));
                name.is_some() || ours == theirs
            })
    });
    let query = query.split('&').filter_map(|pair| pair.split_once('='));
    let query = query.map(|(key, value)| (key.into(), JsValue::String(value.into())));
    let session = ("authorization".to_owned(), "session".to_owned());
    let known = asked.get("nobody").is_none();
    let request = Request {
        query: JsValue::Object(query.collect()),
        headers: known.then_some(session).into_iter().collect(),
        body: asked.get("body").map(JsValue::from),
        actor: None,
        cancel: Cancel::never(),
        params,
    };
    (route.unwrap(), request)
}

async fn ask(memory: &Memory, asked: &Value) -> (u16, Value) {
    let (route, request) = request(asked);
    match memory.handle(route, request, &Session).await {
        Ok(Response { status, body, .. }) => {
            let Body::Json(value) = body else { panic!() };
            (status, value.to_serde())
        }
        Err(error) => (error.status, serde_json::to_value(&error).unwrap()),
    }
}

fn get(url: &str) -> Value {
    json!({ "method": "GET", "url": url })
}

fn post(url: &str, body: Value) -> Value {
    json!({ "method": "POST", "url": url, "body": body })
}

const JOB: &str = "00000000-0000-4000-8000-000000000001";

/// Two folders with the same content, and what is asked over each.
struct World {
    ours: Folder,
    theirs: Folder,
    requests: Vec<Value>,
}

fn world(name: &str, requests: Vec<Value>, prepare: impl Fn(&Folder)) -> World {
    let ours = Folder::new(&format!("{name}-ours"));
    let theirs = Folder::new(&format!("{name}-theirs"));
    prepare(&ours);
    prepare(&theirs);
    World {
        ours,
        theirs,
        requests,
    }
}

fn worlds() -> Vec<World> {
    let status = || get("/api/memory/status");
    let report = |id: &str| get(&format!("/api/memory/jobs/{id}/report"));
    let since = |value: &str| get(&format!("/api/memory/revision{value}"));
    let ack = |body| post("/api/memory/restore-warnings/ack", body);
    let call = |body| post("/api/memory/call", body);
    let all = vec![
        status(),
        json!({ "method": "GET", "url": "/api/memory/status", "nobody": true }),
        since(""),
        since("?since=0"),
        since("?since=-1"),
        since("?since=1.5"),
        since("?since=x"),
        report(JOB),
        report("00000000-0000-4000-8000-000000000002"),
        report("00000000-0000-4000-8000-000000000009"),
        report("nope"),
        ack(json!({ "ids": ["one", "missing"] })),
        ack(json!({ "ids": ["one"] })),
        ack(json!({ "ids": [""] })),
        ack(json!({ "ids": "one", "other": 1 })),
        status(),
        call(json!({ "operation": "skill_reference", "input": { "section": "inter-hub" } })),
        call(json!({ "operation": "skill_reference", "input": { "section": "nope" } })),
        call(json!({ "operation": "nope" })),
        call(json!({ "operation": 1 })),
        call(json!({ "operation": "x".repeat(101), "input": null, "more": 1 })),
        json!({ "method": "POST", "url": "/api/memory/call", "body": { "operation": "nope" },
            "nobody": true }),
    ];
    // They are forgotten in a month.
    let now = hub_js::iso_string(SystemClock.now_ms()).unwrap();
    let filled = |folder: &Folder| {
        folder.sql(&[
            "INSERT INTO entities(id,kind,title) VALUES('00000000-0000-4000-8000-0000000000a1','project','A'),\
             ('00000000-0000-4000-8000-0000000000a2','person','B'),\
             ('00000000-0000-4000-8000-0000000000a3','person','C')",
            "INSERT INTO jobs(id,dedupe_key,kind,state,attempts,max_attempts,error,progress,created_at,updated_at) VALUES\
             ('00000000-0000-4000-8000-000000000001','a','process','failed',2,5,'token=abc123def ```falla```',\
             '{\"stage\":\"extract\",\"provider\":\"ollama\",\"model\":\"m\"}','2026-03-01T10:00:00.000Z','2026-03-01T11:00:00.000Z'),\
             ('00000000-0000-4000-8000-000000000002','b','process','waiting',0,5,NULL,'{}','2026-03-01T10:00:00.000Z','2026-03-01T11:00:00.000Z')",
            "INSERT OR REPLACE INTO settings(key,value) VALUES('worker','{\"heartbeat\":\"2026-03-01T10:00:00.000Z\",\"state\":\"old\"}'),\
             ('ai','{\"extraction\":\"ollama\",\"embedding_model\":\"other\"}'),\
             ('ai_defaults','{\"target\":\"embeddinggemma-2-native-q8-v1\",\"embedding_state\":\"downloading\"}')",
        ]);
        let logs = folder.0.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let of_job = (0..70).map(|n| format!("2026-03-01T10:00:00.000Z [job] {JOB} paso {n}\n"));
        let other = (0..15).map(|n| format!("2026-03-01T10:00:00.000Z [supervisor] cierre {n}\n"));
        std::fs::write(
            logs.join("core.log"),
            of_job.chain(other).collect::<String>(),
        )
        .unwrap();
        let warning = |id: &str| {
            json!({ "id": id, "code": "restore_sidecar_quarantined", "status": "quarantined",
                "created_at": now, "logged_at": now })
        };
        let warnings = json!({ "version": 1, "warnings": [warning("one"), warning("two")] });
        let diagnostics = folder.0.join("backups");
        std::fs::create_dir_all(&diagnostics).unwrap();
        for place in [&folder.0, &diagnostics] {
            let file = place.join("restore-diagnostics.json");
            std::fs::write(file, warnings.to_string()).unwrap();
        }
        std::fs::create_dir_all(folder.0.join("secrets")).unwrap();
        std::fs::write(folder.0.join("secrets/deepseek.json"), "{}").unwrap();
    };
    let marked = |state: &'static str| {
        move |folder: &Folder| {
            let value = json!({ "state": state, "detail": "row 3 missing", "attempts": 3 });
            folder.sql(&[&format!(
                "INSERT OR REPLACE INTO settings(key,value) VALUES('migration_quick_check_pending','{value}')"
            )]);
        }
    };
    let revision = since("?since=0");
    let short = vec![status(), revision, call(json!({ "operation": "nope" }))];
    vec![
        world("filled", all, filled),
        world("failed", vec![status()], marked("failed")),
        world("claimed", vec![status()], marked("claimed")),
        world("empty", vec![status()], |_| {}),
        world("folder", vec![status()], |folder| {
            std::fs::create_dir(folder.file()).unwrap();
        }),
        world("orphan", short, |folder| {
            std::fs::write(folder.0.join("memory-v1.sqlite-wal"), "pages").unwrap();
        }),
    ]
}

/// What does not depend on the program that answers.
fn comparable(url: &str, answer: &mut Value) {
    if url.ends_with("/report") && answer[0] == 200 {
        let report = &mut answer[1];
        let text = report["text"].as_str().unwrap().to_owned();
        let runtime =
            |line: &&str| !line.starts_with("- Electron:") && !line.starts_with("- Node:");
        let lines: Vec<&str> = text.lines().filter(runtime).collect();
        report["text"] = lines.join("\n").into();
        let url = report["url"].as_str().unwrap();
        assert!(url.starts_with("https://github.com/aguara-guazu/agent-hub/issues/new?title="));
        report["url"] = Value::Null;
    }
    // Every answer moves it a different number of times.
    if url.contains("/revision") && answer[0] == 200 {
        assert!(answer[1]["revision"].as_u64().unwrap() >= 1);
        answer[1]["revision"] = Value::Null;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_answers_as_1_0_3() {
    let worlds = worlds();
    let base = Folder::new("case");
    let case: Vec<Value> = worlds
        .iter()
        .map(|world| json!({ "directory": world.theirs.0, "requests": world.requests }))
        .collect();
    let file = base.0.join("case.json");
    std::fs::write(&file, json!(case).to_string()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("service-reference.mjs"))
        .arg(&file)
        .env("REPOSITORY", repository())
        .env("AGENTHUB_DATABASE_PATH", base.0.join("hub.db"))
        .env_remove("AGENTHUB_LOG_DIR")
        .env_remove("AGENTHUB_MEMORY_DATABASE_URL")
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(output.status.success());
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
    let system = expected["system"].as_str().unwrap();
    for (world, theirs) in worlds.iter().zip(expected["answers"].as_array().unwrap()) {
        let memory = memory(&world.ours);
        for (asked, theirs) in world.requests.iter().zip(theirs.as_array().unwrap()) {
            let url = asked["url"].as_str().unwrap();
            let theirs = theirs.to_string();
            let theirs = theirs.replace(system, "SYSTEM");
            let mut theirs: Value = serde_json::from_str(&theirs).unwrap();
            let mut ours = json!(ask(&memory, asked).await);
            comparable(url, &mut ours);
            comparable(url, &mut theirs);
            // Nobody started the queue of either.
            if url.ends_with("/status") && ours[1]["ready"] == true {
                assert_eq!(ours[1]["worker"]["state"].take(), "starting");
                assert_eq!(theirs[1]["worker"]["state"].take(), "stopped");
            }
            assert_eq!(ours, theirs, "{:?}: {asked}", world.ours.0);
        }
        memory.close().await.unwrap();
    }
}

#[tokio::test]
async fn data_it_cannot_read_stays_as_it_was() {
    let status = get("/api/memory/status");
    // 1.0.3 does not start with this one.
    let garbage = Folder::new("garbage");
    let content = "not a database".repeat(400);
    std::fs::write(garbage.file(), &content).unwrap();
    let hub = memory(&garbage);
    let (code, seen) = ask(&hub, &status).await;
    assert_eq!((code, &seen["state"]), (200, &json!("unavailable")));
    assert_eq!(seen["detail"], "No se pudo abrir la base de memoria local");
    let (code, _) = ask(&hub, &get("/api/memory/revision")).await;
    assert_eq!(code, 503);
    assert_eq!(std::fs::read(garbage.file()).unwrap(), content.as_bytes());

    let older = Folder::new("older");
    std::fs::write(older.0.join("memory.sqlite"), "old pages").unwrap();
    let postgres = Folder::new("postgres");
    let url = Secret::new(JsValue::from(&json!({ "url": "x" })));
    Vault::new(&postgres.0).save("database", &url).unwrap();
    let halfway = Folder::new("halfway");
    std::fs::write(halfway.0.join(".upgrade-v1.json"), "{}").unwrap();
    for folder in [&older, &postgres, &halfway] {
        let (code, seen) = ask(&memory(folder), &status).await;
        assert_eq!(code, 200);
        assert_eq!(seen["state"], "migration_pending");
        assert_eq!(seen["code"], "memory_older_data");
        assert!(!folder.file().exists());
    }
    let newer = Folder::new("newer");
    newer.sql(&["INSERT INTO schema_versions(version) VALUES(9999)"]);
    let (code, seen) = ask(&memory(&newer), &status).await;
    assert_eq!((code, &seen["ready"]), (200, &json!(false)));
    assert_eq!(seen["code"], "memory_schema_newer");
}

#[tokio::test(flavor = "multi_thread")]
async fn it_opens_once_and_again_after_a_failure() {
    let folder = Folder::new("open");
    let log = folder.0.join("memory-v1.sqlite-wal");
    std::fs::write(&log, "").unwrap();
    let memory = memory(&folder);
    let error = memory.open().await.err().unwrap();
    assert_eq!(error.code.as_deref(), Some("memory_aux_present"));
    std::fs::remove_file(log).unwrap();
    let (first, second) = tokio::join!(memory.open(), memory.open());
    assert!(Arc::ptr_eq(&first.unwrap(), &second.unwrap()));
    memory.close().await.unwrap();
    assert_eq!(memory.open().await.err().unwrap().status, 503);
    memory.close().await.unwrap();
}

struct AllOff;

impl Switches for AllOff {
    fn enabled(&self, _: ModuleId) -> bool {
        false
    }
    fn collaboration(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn with_every_module_off_it_still_says_how_it_is() {
    let folder = Folder::new("off");
    let memory = Memory::new(config(&folder.0, Arc::new(AllOff)), skills);
    let (status, seen) = ask(&memory, &get("/api/memory/status")).await;
    assert_eq!((status, &seen["ready"]), (200, &json!(true)));
    let asked = post("/api/memory/call", json!({ "operation": "list_entities" }));
    let (status, refused) = ask(&memory, &asked).await;
    assert_eq!((status, &refused["code"]), (409, &json!("module_disabled")));
    memory.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_change_reaches_whoever_waits_for_it() {
    let revisions = Arc::new(Revisions::default());
    let long = Duration::from_secs(25);
    assert_eq!(revisions.wait(0, long).await, 1);
    assert!(revisions.since(1).is_empty() && revisions.since(0).is_empty());
    let waiting = tokio::spawn({
        let revisions = revisions.clone();
        async move { revisions.wait(1, long).await }
    });
    tokio::task::yield_now().await;
    revisions.note("memory");
    assert_eq!(waiting.await.unwrap(), 2);
    let start = tokio::time::Instant::now();
    assert_eq!(revisions.wait(2, long).await, 2);
    assert_eq!(start.elapsed(), long);
    assert_eq!(revisions.wait(1, long).await, 2);
    assert_eq!(start.elapsed(), long);

    revisions.note("schedules");
    revisions.note("memory");
    assert_eq!(revisions.since(1), ["memory", "schedules"]);
    assert_eq!(revisions.since(2), ["schedules", "memory"]);
    for _ in 0..500 {
        revisions.note("memory-status");
    }
    assert_eq!(revisions.since(4), ["memory-status"]);
    assert_eq!(revisions.since(3).len(), 6);
    assert_eq!(revisions.since(0), ["memory-status"]);
}

#[derive(Default)]
struct Counted(AtomicUsize);

impl Signals for Counted {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn sharing_dirty(&self) {}
}

#[derive(Default)]
struct Hand(AtomicI64);

impl Clock for Hand {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn while_it_is_closed_nothing_starts() {
    let folder = Folder::new("admission");
    let (signals, clock) = (Arc::new(Counted::default()), Arc::new(Hand::default()));
    let mut context = context(&folder.0, Arc::new(AllOn), signals.clone());
    context.clock = clock.clone();
    let db = context.db.clone();
    let stored = async || {
        let query = "SELECT value FROM settings WHERE key='update_admission'";
        let rows = db.query(query, vec![]).await.unwrap();
        let value = rows
            .first()
            .map(|row| row.json("value").unwrap().unwrap().to_serde());
        value.unwrap_or(Value::Null)
    };
    let gate = Admission::new(context);
    let working = gate.enter(Work::Schedule).unwrap();
    let token = gate.close().await.unwrap();
    assert!(gate.is_closed());
    let minutes = 11 * 60_000;
    assert_eq!(stored().await, json!({ "token": token, "until": minutes }));
    let error = ContractError::from(gate.close().await.unwrap_err());
    assert_eq!(
        (error.status, error.code.as_deref()),
        (409, Some("already_draining"))
    );
    let error = gate.enter(Work::Backup).err().unwrap();
    assert_eq!(
        (error.status, error.code.as_deref()),
        (503, Some("draining"))
    );
    assert_eq!(gate.active_except(None), 1);
    assert_eq!(gate.active_except(Some(Work::Backup)), 1);
    assert_eq!(gate.active_except(Some(Work::Schedule)), 0);
    drop(working);
    assert_eq!(gate.active_except(None), 0);

    clock.0.store(5, Ordering::SeqCst);
    assert!(!gate.renew("another").await.unwrap());
    assert!(gate.renew(&token).await.unwrap());
    assert_eq!(stored().await["until"], minutes + 5);
    assert!(!gate.reopen("another").await.unwrap());
    assert!(gate.is_closed());
    assert!(gate.reopen(&token).await.unwrap());
    assert_eq!(stored().await, Value::Null);
    assert!(!gate.is_closed() && gate.enter(Work::Backup).is_ok());
    assert_eq!(signals.0.load(Ordering::SeqCst), 3);

    let token = gate.close().await.unwrap();
    clock.0.store(5 + minutes, Ordering::SeqCst);
    assert!(!gate.is_closed());
    assert!(!gate.renew(&token).await.unwrap());
    assert!(gate.close().await.is_ok());

    db.close();
    clock.0.store(5 + 2 * minutes, Ordering::SeqCst);
    assert!(gate.close().await.is_err());
    assert!(!gate.is_closed());
}

/// Notes what the service asks, and is as busy as told.
#[derive(Default)]
struct Watched {
    asked: Mutex<Vec<&'static str>>,
    busy: Mutex<Busy>,
}

impl Watched {
    fn note(&self, what: &'static str) -> Reply<'_, ()> {
        self.asked.lock().unwrap().push(what);
        Box::pin(async { Ok(()) })
    }
}

struct Watching(Arc<Watched>);

impl Module for Watching {
    fn call(&self, _: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Err(ContractError::internal()) })
    }
    fn prepare(&self) -> Reply<'_, ()> {
        self.0.note("prepare")
    }
    fn tidy(&self) -> Reply<'_, ()> {
        self.0.note("tidy")
    }
    fn pause(&self) -> Reply<'_, ()> {
        self.0.note("pause")
    }
    fn resume(&self) -> Reply<'_, ()> {
        self.0.note("resume")
    }
    fn close(&self) -> Reply<'_, ()> {
        self.0.note("close")
    }
    fn busy(&self) -> Reply<'_, Busy> {
        let busy = *self.0.busy.lock().unwrap();
        Box::pin(async move { Ok(busy) })
    }
}

fn watched(folder: &Folder) -> (Arc<Watched>, Memory) {
    let watched = Arc::new(Watched::default());
    let shared = watched.clone();
    let build =
        move |_: &Wiring| -> Vec<Arc<dyn Module>> { vec![Arc::new(Watching(shared.clone()))] };
    let memory = Memory::new(config(&folder.0, Arc::new(AllOn)), build);
    (watched, memory)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_waits_for_who_writes_and_lets_them_go_on() {
    let folder = Folder::new("backup");
    let (watched, memory) = watched(&folder);
    let open = memory.open().await.unwrap();
    let agents = |fleet: usize, work: usize| *watched.busy.lock().unwrap() = Busy { fleet, work };
    agents(1, 0);
    let receipt = open.create_snapshot(None, false).await.unwrap();
    let backups = folder.0.join("backups");
    let backup = |id: &str| {
        let files = std::fs::read_dir(&backups).unwrap().flatten();
        files
            .filter(|file| file.file_name().to_string_lossy().contains(id))
            .count()
    };
    assert!(backup(&receipt.id) > 0);
    let error = open.create_snapshot(None, true).await.unwrap_err();
    assert_eq!(error.to_string(), "backup_barrier_timeout");
    agents(0, 1);
    let error = open.create_snapshot(None, false).await.unwrap_err();
    assert_eq!(error.to_string(), "backup_barrier_timeout");
    assert!(!open.admission.is_closed());
    let asked = watched.asked.lock().unwrap().clone();
    let expected = [
        "prepare", "pause", "resume", "pause", "resume", "pause", "resume",
    ];
    assert_eq!(asked, expected);
    memory.close().await.unwrap();
    assert_eq!(watched.asked.lock().unwrap().last(), Some(&"close"));
}

#[tokio::test(start_paused = true)]
async fn after_a_migration_the_file_is_checked_once_nothing_is_going_on() {
    let folder = Folder::new("integrity");
    let marker = "SELECT value FROM settings WHERE key='migration_quick_check_pending'";
    let pending = "INSERT OR REPLACE INTO settings(key,value) VALUES('migration_quick_check_pending',\
                   '{\"migrated_at\":\"2026-03-01T10:00:00.000Z\"}')";
    folder.sql(&[
        "DELETE FROM settings WHERE key='migration_quick_check_pending'",
        pending,
    ]);
    let (watched, memory) = watched(&folder);
    watched.busy.lock().unwrap().work = 1;
    let open = memory.open().await.unwrap();
    open.start();
    let stored = async || {
        let rows = open.store.context.db.query(marker, vec![]).await.unwrap();
        rows.first()
            .map(|row| row.json("value").unwrap().unwrap().to_serde())
    };
    tokio::time::sleep(Duration::from_secs(400)).await;
    assert!(watched.asked.lock().unwrap().contains(&"tidy"));
    let kept = json!({ "migrated_at": "2026-03-01T10:00:00.000Z" });
    assert_eq!(stored().await, Some(kept));
    watched.busy.lock().unwrap().work = 0;
    while stored().await.is_some() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let log = || std::fs::read_to_string(folder.0.join("logs/hub.log")).unwrap_or_default();
    while !log().contains("quick_check") {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(log().contains("\"state\":\"ok\",\"result\":\"ok\""));
    memory.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_damaged_file_is_told_and_not_read_forever() {
    let folder = Folder::new("damaged");
    let set = |value: Value| {
        folder.sql(&[
            "DELETE FROM settings WHERE key='migration_quick_check_pending'",
            &format!(
                "INSERT OR REPLACE INTO settings(key,value) VALUES('migration_quick_check_pending','{value}')"
            ),
        ]);
    };
    // Three attempts that never came back.
    set(json!({ "state": "claimed", "attempts": 3, "owner": 1, "until": 5 }));
    let failed = async || {
        let memory = memory(&folder);
        memory.open().await.unwrap().start();
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let status = memory.status().await.unwrap().to_serde();
            if status.get("code").is_some() {
                memory.close().await.unwrap();
                return status;
            }
        }
        panic!("the check did not fail");
    };
    assert_eq!(failed().await["code"], "memory_quick_check_failed");
    let marker = "SELECT value FROM settings WHERE key='migration_quick_check_pending'";
    let stored = folder.json(marker);
    assert_eq!(stored["state"], "failed");
    assert!(stored.get("owner").is_none() && stored.get("until").is_none());

    // An index that no longer has what its table has.
    folder.sql(&[
        "CREATE TABLE damaged(value TEXT)",
        "CREATE INDEX damaged_value ON damaged(value)",
        "INSERT INTO damaged(value) VALUES('a'),('b'),('c')",
    ]);
    set(json!({}));
    let root = {
        let db = Database::open(&folder.file(), DatabaseOptions::default()).unwrap();
        let query = "SELECT rootpage,(SELECT page_size FROM pragma_page_size) AS size \
                     FROM sqlite_schema WHERE name=$1";
        let rows = db
            .query(query, vec![Param::from("damaged_value")])
            .await
            .unwrap();
        db.close();
        let number = |name: &str| rows[0].number(name).unwrap() as u64;
        (number("rootpage") - 1) * number("size")
    };
    let mut bytes = std::fs::read(folder.file()).unwrap();
    // The cell count of the leaf.
    let count = usize::try_from(root).unwrap() + 3;
    assert_eq!(bytes[count..count + 2], [0, 3]);
    bytes[count + 1] = 2;
    std::fs::write(folder.file(), bytes).unwrap();
    let status = failed().await;
    assert_eq!(status["code"], "memory_quick_check_failed");
    assert!(
        status["detail"].as_str().unwrap().contains("damaged_value"),
        "{status}"
    );
    assert_eq!(status["ready"], true);
}
