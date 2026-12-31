//! The memory from its opening to its close. What it answers is compared with 1.0.3, that needs
//! `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;
#[path = "common/machine.rs"]
mod machine;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{AllOn, Nobody, context, fixtures, neighbors, repository};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsString, JsValue, stringify};
use hub_memory::projects::operations::Projects;
use hub_memory::service::admission::{Admission, Work};
use hub_memory::service::revisions::Revisions;
use hub_memory::service::{Config, Memory, Open, ROUTES, Wiring};
use hub_memory::skills::Skills;
use hub_memory::stop::Arrival;
use hub_memory::{
    Body, Busy, Call, Cancel, Clock, Doors, Host, Job, JobEnd, JobFailure, JobRun, Module, Reply,
    Request, Response, Route, Signals, Switches, SystemClock,
};
use hub_store::migrations::{MigrationOptions, migrate_file};
use hub_store::snapshot::SnapshotOptions;
use hub_store::vault::Vault;
use hub_store::{DEFAULT_BUSY_TIMEOUT, Database, DatabaseOptions, Param, Role, Secret};
use machine::Machine;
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
    config_with(folder, switches, Arc::new(Machine::default()))
}

fn config_with(folder: &Path, switches: Arc<dyn Switches>, engines: Arc<Machine>) -> Config {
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
        engines,
        arrival: Arrival::default(),
    }
}

fn modules(wiring: &Wiring) -> Vec<Arc<dyn Module>> {
    let projects = Projects::new(wiring.store.clone(), neighbors(Arc::new(Nobody)));
    vec![Arc::new(Skills), Arc::new(projects)]
}

fn memory(folder: &Folder) -> Memory {
    Memory::new(config(&folder.0, Arc::new(AllOn)), modules)
}

/// The parameters of the path when the request is for `route`.
fn matched(route: &Route, asked: &Value) -> Option<Vec<(String, String)>> {
    let path = asked["url"].as_str().unwrap().split('?').next().unwrap();
    let (ours, theirs) = (route.path.split('/'), path.split('/'));
    if route.method != asked["method"] || ours.clone().count() != theirs.clone().count() {
        return None;
    }
    let mut params = Vec::new();
    let same = ours.zip(theirs).all(|(ours, theirs)| {
        let name = ours.strip_prefix(':');
        params.extend(name.map(|name| (name.to_owned(), theirs.to_owned())));
        name.is_some() || ours == theirs
    });
    same.then_some(params)
}

fn request(asked: &Value, params: Vec<(String, String)>) -> Request {
    let url = asked["url"].as_str().unwrap();
    let query = url.split_once('?').map_or("", |(_, query)| query);
    let query = query.split('&').filter_map(|pair| pair.split_once('='));
    let query = query.map(|(key, value)| (key.into(), JsValue::String(value.into())));
    let session = ("authorization".to_owned(), "session".to_owned());
    let known = asked.get("nobody").is_none();
    Request {
        query: JsValue::Object(query.collect()),
        headers: known.then_some(session).into_iter().collect(),
        body: asked.get("body").map(JsValue::from),
        actor: None,
        cancel: Cancel::never(),
        params,
    }
}

async fn answer(memory: &Memory, asked: &Value) -> Result<Response, ContractError> {
    let own = ROUTES
        .iter()
        .find_map(|route| Some((route, matched(route, asked)?)));
    if let Some((route, params)) = own {
        return memory.handle(route, request(asked, params), &Session).await;
    }
    let registry = memory.open().await?.registry.clone();
    let mut routes = registry.routes();
    let found = routes.find_map(|(id, route)| Some((id, matched(route, asked)?)));
    let (id, params) = found.unwrap();
    registry.handle(id, request(asked, params), &Session).await
}

async fn ask(memory: &Memory, asked: &Value) -> (u16, Value) {
    match answer(memory, asked).await {
        Ok(Response { status, body, .. }) => {
            let Body::Json(value) = body else { panic!() };
            (status, value.to_serde())
        }
        Err(error) => (error.status, serde_json::to_value(&error).unwrap()),
    }
}

/// The content of a file goes in base64 and with its headers, as in the reference program.
async fn seen(memory: &Memory, asked: &Value) -> Value {
    let answer = match answer(memory, asked).await {
        Ok(answer) => answer,
        Err(error) => return json!([error.status, error]),
    };
    let names = [
        "Content-Type",
        "Content-Disposition",
        "X-Content-Type-Options",
        "Cache-Control",
    ];
    let header = |name| answer.headers.iter().find(|(own, _)| *own == name);
    let headers = names.map(|name| header(name).map(|(_, value)| value));
    match answer.body {
        Body::Bytes(content) => json!([answer.status, STANDARD.encode(content), headers]),
        Body::File(path) => {
            let content = std::fs::read(path).unwrap();
            json!([answer.status, STANDARD.encode(content), headers])
        }
        Body::Json(value) => match header("Cache-Control") {
            Some((_, kept)) => json!([answer.status, value.to_serde(), kept]),
            None => json!([answer.status, value.to_serde()]),
        },
        Body::Empty => json!([answer.status, null]),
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

/// `LAST` and `LAST_PATH` are the last copy made. Two of these end with one waiting to be put back.
fn backups() -> Vec<World> {
    // A test that is not run by `cargo` would sign with the key of whoever runs it.
    assert!(std::env::var_os("AGENTHUB_BACKUP_AUTH_KEY").is_some());
    let list = || get("/api/memory/backups");
    let copy = || post("/api/memory/backups", json!({}));
    let one = |path: &str| get(&format!("/api/memory/backups/{path}"));
    let export = |input| {
        let body = json!({ "operation": "export_backup", "input": input });
        post("/api/memory/call", body)
    };
    let restore = |body| post("/api/memory/restore", body);
    let from = |path: &str| restore(json!({ "path": path }));
    let missing = "00000000-0000-4000-8000-000000000009";
    let nobody = |mut asked: Value| {
        asked["nobody"] = true.into();
        asked
    };
    let all = vec![
        list(),
        copy(),
        list(),
        one("LAST/download"),
        one(&format!("{missing}/download")),
        one("x/download"),
        one(JOB),
        one(missing),
        one("LAST"),
        one("x"),
        export(json!({})),
        export(json!({ "reason": "a" })),
        export(Value::Null),
        list(),
        nobody(list()),
        nobody(copy()),
        nobody(one("LAST/download")),
        nobody(one(JOB)),
        nobody(from("LAST_PATH")),
        restore(json!({})),
        restore(json!({ "path": "" })),
        restore(json!({ "path": 1 })),
        restore(json!({ "path": "/".repeat(4001) })),
        restore(json!({ "path": "/a", "allow_unauthenticated": "x", "other": 1 })),
        json!({ "method": "POST", "url": "/api/memory/restore" }),
        from("copia.ahb"),
        from("DIRECTORY/nada.ahb"),
        from("DIRECTORY/notas/nada.ahb"),
        from("DIRECTORY/carpeta"),
        from("DIRECTORY/notas"),
        from("DIRECTORY/cortado.ahb"),
        from("DIRECTORY/memory-v1.sqlite"),
        from("LAST_PATH"),
        from("LAST_PATH"),
        restore(json!({ "path": "LAST_PATH", "allow_unauthenticated": true })),
        copy(),
        get("/api/memory/status"),
        list(),
    ];
    let filled = |folder: &Folder| {
        let backups = folder.0.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::create_dir_all(folder.0.join("carpeta")).unwrap();
        std::fs::write(backups.join(format!("{JOB}.json")), "{\"a\":1}").unwrap();
        std::fs::write(backups.join("roto.ahb"), "AHUBSNAP1\nroto").unwrap();
        std::fs::write(folder.0.join("cortado.ahb"), "AHUBSNAP1\n\0\0\0\u{1}").unwrap();
        std::fs::write(folder.0.join("notas"), "nada").unwrap();
        folder.sql(&["INSERT INTO entities(id,kind,title) VALUES\
             ('00000000-0000-4000-8000-0000000000a1','project','A')"]);
    };
    let worlds = vec![world("backups", all, filled)];
    #[cfg(unix)]
    let worlds = {
        use std::os::unix::fs::PermissionsExt;
        let closed = vec![copy(), from("DIRECTORY/cerrado.ahb"), from("LAST_PATH")];
        let closed = world("closed", closed, |folder| {
            let file = folder.0.join("cerrado.ahb");
            std::fs::write(&file, "AHUBSNAP1\n").unwrap();
            let nobody = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(&file, nobody).unwrap();
        });
        worlds.into_iter().chain([closed]).collect()
    };
    worlds
}

/// Puts the last copy that `seen` tells about, and the folder of its world, in a request.
fn filled_in(asked: &Value, folder: &Path, last: &Value) -> Value {
    let text = |value: &str| {
        let folder = serde_json::to_string(folder).unwrap();
        let path = last["path"].to_string();
        let id = last["id"].as_str().unwrap_or("LAST");
        let inside = |text: &str| text.trim_matches('"').to_owned();
        let value = value.replace("DIRECTORY", &inside(&folder));
        let value = match last["path"].is_string() {
            true => value.replace("LAST_PATH", &inside(&path)),
            false => value,
        };
        value.replace("LAST", id)
    };
    serde_json::from_str(&text(&asked.to_string())).unwrap()
}

async fn operation(memory: &Memory, operation: &str, input: Value) -> Value {
    let asked = json!({ "operation": operation, "input": input });
    let (status, answer) = ask(memory, &post("/api/memory/call", asked)).await;
    assert_eq!(status, 200, "{answer}");
    answer
}

/// The same files and projects in both folders, saved by this program.
async fn files_and_projects() -> World {
    let ours = Folder::new("files-ours");
    let hub = memory(&ours);
    let project = operation(
        &hub,
        "create_entity",
        json!({ "kind": "project", "title": "A" }),
    );
    let project = project.await["id"].as_str().unwrap().to_owned();
    let mut requests = Vec::new();
    let files: [(&str, &[u8]); 6] = [
        ("notas.txt", b"hola"),
        ("se\u{f1}al (1)'!*~ 50%.csv", b"a;b"),
        ("\u{1f600}\".md", b"\xef\xbb\xbftexto"),
        ("nada", b"\x00\x01"),
        ("a.pdf", b"%PDF-1.7 roto"),
        ("a.png", b"\x89PNG\r\n\x1a\n"),
    ];
    for (name, content) in files {
        let data = STANDARD.encode(content);
        let file = json!({ "data_base64": data, "filename": name, "title": name });
        let version = operation(&hub, "import_file", file).await["version_id"].take();
        let version = version.as_str().unwrap();
        requests.push(get(&format!("/api/memory/files/{version}")));
        requests.push(get(&format!("/api/memory/originals/{version}")));
        if name != "a.pdf" {
            requests.push(get(&format!("/api/memory/files/{version}/pages/1")));
        }
    }
    let plain = json!({ "kind": "document", "external_id": "a", "title": "a", "text": "a" });
    let plain = operation(&hub, "import_source", plain).await["version_id"].take();
    hub.close().await.unwrap();
    let version = plain.as_str().unwrap();
    let missing = "00000000-0000-4000-8000-000000000009";
    for version in [version, missing, "x"] {
        requests.push(get(&format!("/api/memory/files/{version}")));
        requests.push(get(&format!("/api/memory/originals/{version}")));
        requests.push(get(&format!("/api/memory/files/{version}/pages/1")));
    }
    for page in ["0", "201", "1.5", "x", "1e0", "0x1"] {
        requests.push(get(&format!("/api/memory/files/{version}/pages/{page}")));
    }
    let archive = |id: &str, body: Value| {
        let url = format!("/api/memory/projects/{id}/archive");
        json!({ "method": "PUT", "url": url, "body": body })
    };
    let to = |state: &str, version: u32| json!({ "state": state, "version": version });
    requests.extend([
        archive("x", to("archived", 0)),
        archive(missing, to("archived", 0)),
        archive(&project, json!({})),
        archive(&project, to("archived", 7)),
        archive(&project, to("archived", 0)),
        archive(&project, to("archived", 1)),
        archive(&project, to("active", 1)),
    ]);
    let search = "/api/memory/search";
    let bodies = [
        json!({}),
        json!({ "query": "hola" }),
        json!({ "query": "hola", "kind": "document", "limit": 1 }),
        json!({ "query": "nada de esto" }),
        json!({ "project_id": project }),
        json!({ "project_id": missing }),
        json!({ "limit": 51 }),
        json!({ "mode": "text" }),
        json!([]),
    ];
    let asked = bodies.map(|body| json!({ "method": "POST", "url": search, "body": body }));
    requests.extend(asked);
    requests.push(json!({ "method": "POST", "url": search }));
    let stranger =
        |url: &str, method: &str| json!({ "method": method, "url": url, "nobody": true });
    requests.push(stranger(search, "POST"));
    requests.push(stranger(&format!("/api/memory/files/{version}"), "GET"));
    requests.push(stranger(&format!("/api/memory/originals/{version}"), "GET"));
    let theirs = Folder::new("files-theirs");
    copied(&ours.0, &theirs.0);
    World {
        ours,
        theirs,
        requests,
    }
}

fn copied(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        match from.is_dir() {
            true => copied(&from, &to),
            false => drop(std::fs::copy(from, to).unwrap()),
        }
    }
}

/// Where two answers differ, with what each has.
fn apart(ours: &Value, theirs: &Value) -> Vec<String> {
    let inside = |keys: Vec<String>, at: &dyn Fn(&Value, &str) -> Value| {
        let differ = keys.into_iter().flat_map(|key| {
            let below = apart(&at(ours, &key), &at(theirs, &key));
            below.into_iter().map(move |line| format!("{key}.{line}"))
        });
        differ.collect()
    };
    match (ours, theirs) {
        (Value::Object(a), Value::Object(b)) => {
            let keys = a.keys().chain(b.keys().filter(|key| !a.contains_key(*key)));
            inside(keys.cloned().collect(), &|value, key| {
                value.get(key).cloned().unwrap_or("(nada)".into())
            })
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            let keys = (0..a.len()).map(|at| at.to_string());
            inside(keys.collect(), &|value, key| {
                value[key.parse::<usize>().unwrap()].clone()
            })
        }
        _ if ours == theirs => Vec::new(),
        _ => vec![format!(" {ours} | {theirs}")],
    }
}

/// Each program makes its own copies: only what they say has to be the same.
fn comparable_copy(copy: &mut Value) {
    let id = copy["id"].as_str().unwrap().to_owned();
    let of = |value: &mut Value| {
        let text = value.as_str().unwrap().replace(&id, "ID");
        *value = match text.rfind("backups") {
            Some(at) => text[at..].into(),
            None => text.into(),
        };
    };
    of(&mut copy["path"]);
    let made = copy["created_at"].as_str().unwrap().len();
    if copy.get("snapshot_id").is_some() {
        assert_eq!(copy["created_at"], copy["exported_at"]);
        assert_eq!(copy["generation"].take().as_str().unwrap().len(), 36);
        of(&mut copy["snapshot_id"]);
        of(&mut copy["download_url"]);
        copy["exported_at"] = Value::Null;
        for size in ["bytes", "excess"] {
            copy["retention"][size] = (copy["retention"][size].as_f64().unwrap() > 0.0).into();
        }
        for database in copy["databases"].as_array_mut().unwrap() {
            for sum in ["sha256", "raw_sha256"] {
                assert_eq!(database[sum].take().as_str().unwrap().len(), 64);
            }
            assert!(database["bytes"].take().as_f64().unwrap() > 0.0);
            assert!(database["sqlite_version"].take().is_string());
        }
    }
    // The one that is not a copy keeps the name of its file.
    if id.len() == 36 {
        copy["id"] = "ID".into();
    }
    copy["created_at"] = made.into();
    copy["bytes"] = (copy["bytes"].as_f64().unwrap() > 0.0).into();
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
    if url.ends_with("/archive") && answer[0] == 200 {
        for key in ["archived_at", "resumed_at"] {
            let at = &mut answer[1][key];
            *at = at.is_string().into();
        }
    }
    if url.ends_with("/download") && answer[0] == 200 {
        let content = STANDARD.decode(answer[1].as_str().unwrap()).unwrap();
        assert!(content.starts_with(b"AHUBSNAP1\n"));
        answer[1] = Value::Null;
        let name = answer[2][1].as_str().unwrap().len();
        answer[2][1] = name.into();
    }
    for copy in match &mut answer[1] {
        Value::Array(copies) => copies.iter_mut().collect(),
        copy => vec![copy],
    } {
        if copy.get("header_valid").is_some() || copy.get("snapshot_id").is_some() {
            comparable_copy(copy);
        }
        if copy.get("staging").is_some() {
            let (staging, generation) = (copy["staging"].take(), copy["generation"].take());
            let name = format!(".restore-{}", generation.as_str().unwrap());
            assert!(staging.as_str().unwrap().ends_with(&name));
        }
    }
    // Every answer moves it a different number of times.
    if url.contains("/revision") && answer[0] == 200 {
        assert!(answer[1]["revision"].as_u64().unwrap() >= 1);
        answer[1]["revision"] = Value::Null;
    }
}

/// What 1.0.3 answers to each of the worlds, and how it names the system.
fn reference(name: &str, case: &[Value]) -> Value {
    let base = Folder::new(name);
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
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn it_answers_as_1_0_3() {
    let mut worlds = worlds();
    worlds.push(files_and_projects().await);
    worlds.extend(backups());
    let case: Vec<Value> = worlds
        .iter()
        .map(|world| json!({ "directory": world.theirs.0, "requests": world.requests }))
        .collect();
    let expected = reference("case", &case);
    let system = expected["system"].as_str().unwrap();
    for (world, theirs) in worlds.iter().zip(expected["answers"].as_array().unwrap()) {
        let memory = memory(&world.ours);
        let mut last = Value::Null;
        for (asked, theirs) in world.requests.iter().zip(theirs.as_array().unwrap()) {
            let asked = &filled_in(asked, &world.ours.0, &last);
            let url = asked["url"].as_str().unwrap();
            let theirs = theirs.to_string();
            let theirs = theirs.replace(system, "SYSTEM");
            let mut theirs: Value = serde_json::from_str(&theirs).unwrap();
            let mut ours = seen(&memory, asked).await;
            if ours[1].get("snapshot_id").is_some() {
                last = ours[1].clone();
            }
            comparable(url, &mut ours);
            comparable(url, &mut theirs);
            let differ = apart(&ours, &theirs);
            assert!(differ.is_empty(), "{asked}: {differ:#?}");
        }
        memory.close().await.unwrap();
    }
}

/// What the settings of the engines are asked for, with the state of the engines before.
fn engines() -> Vec<(World, Vec<&'static str>)> {
    let says = |says: Value| json!({ "engines": says });
    let tick = || json!({ "tick": true });
    let asked = || json!({ "asked": true });
    let settings = || {
        let query = "SELECT key,value FROM settings WHERE key LIKE 'ai%' ORDER BY key";
        json!({ "sql": query })
    };
    let jobs = || {
        let query = "SELECT kind,payload,dedupe_key,state FROM jobs ORDER BY dedupe_key";
        json!({ "sql": query })
    };
    let ran = || [tick(), asked(), settings()];
    let put = |url: &str, body: Value| json!({ "method": "PUT", "url": url, "body": body });
    let ready = || json!({ "state": "ready" });
    let models = |ids: Value| json!({ "installed": true, "models": ids });
    let mut worlds = Vec::new();
    let mut add = |name: &str, requests: Vec<Value>, off: Vec<&'static str>, stored: &[&str]| {
        worlds.push((world(name, requests, |folder| folder.sql(stored)), off));
    };

    // From nothing, and every model as it comes.
    let mut requests = vec![says(json!({ "preferred": "claude_code",
        "claude_code": models(json!([{ "id": "a" }, { "id": "b", "default": true }])) }))];
    requests.push(get("/api/memory/status"));
    requests.extend(ran());
    requests.push(get("/api/memory/status"));
    requests.extend(ran());
    for model in ["embeddings", "ocr", "decoder", "vision", "audio", "speech"] {
        requests.push(says(json!({ model: ready() })));
        requests.extend(ran());
        requests.push(jobs());
    }
    let sources = [
        "INSERT INTO entities(id,kind,title) VALUES('00000000-0000-4000-8000-0000000000a1','document','A'),\
         ('00000000-0000-4000-8000-0000000000a2','document','B'),('00000000-0000-4000-8000-0000000000a3','document','C')",
        "INSERT INTO sources(id,entity_id,provider,account,external_id,status) VALUES\
         ('00000000-0000-4000-8000-0000000000b1','00000000-0000-4000-8000-0000000000a1','manual','','a','active'),\
         ('00000000-0000-4000-8000-0000000000b2','00000000-0000-4000-8000-0000000000a2','manual','','b','active'),\
         ('00000000-0000-4000-8000-0000000000b3','00000000-0000-4000-8000-0000000000a3','manual','','c','deleted')",
        "INSERT INTO versions(id,source_id,content_hash,original_path) VALUES\
         ('00000000-0000-4000-8000-0000000000c1','00000000-0000-4000-8000-0000000000b1','h1','p1'),\
         ('00000000-0000-4000-8000-0000000000c3','00000000-0000-4000-8000-0000000000b3','h3','p3')",
        "UPDATE sources SET current_version_id='00000000-0000-4000-8000-0000000000c1' WHERE external_id='a'",
        "UPDATE sources SET current_version_id='00000000-0000-4000-8000-0000000000c3' WHERE external_id='c'",
    ];
    add("fresh", requests, vec![], &sources);

    // The model each engine begins with.
    let first = |engine: &str, more: Value| {
        let mut requests = vec![says(json!({ "preferred": engine })), says(more)];
        requests.extend(ran());
        requests.extend(ran());
        requests
    };
    let named = |name: &str, family: &str| json!({ "name": name, "family": family });
    let cases = [
        (
            "codex_cli",
            json!({ "codex_cli": models(json!([{ "id": "x" }, { "id": "y" }])) }),
        ),
        ("codex_cli", json!({ "codex_cli": models(json!([])) })),
        (
            "codex_cli",
            json!({ "codex_cli": models(json!([{ "name": "sin id", "default": true }])) }),
        ),
        ("kiro", json!({})),
        (
            "opencode",
            json!({ "opencode": models(json!([{ "id": "p/m" }, { "id": "p/n", "default": true }])) }),
        ),
        (
            "opencode",
            json!({ "opencode": { "installed": true, "models": [], "detail": "Conectá" } }),
        ),
        (
            "ollama",
            json!({ "ollama": [named("nomic-embed-text", "nomic-bert"), named("BGE", "Bert"),
            named("Embed2", ""), named("llama", "llama"), named("otro", "")] }),
        ),
        ("ollama", json!({ "ollama": [named("bge", "bert")] })),
        ("ollama", json!({ "ollama": [] })),
        ("ollama", json!({})),
        ("deepseek", json!({})),
    ];
    for (at, (engine, more)) in cases.into_iter().enumerate() {
        add(&format!("first-{at}"), first(engine, more), vec![], &[]);
    }

    // Settings of a version that prepared nothing, or prepared another model.
    let old = "INSERT INTO settings(key,value) VALUES('ai','{\"extraction\":\"ollama\",\"extraction_model\":\"m\",\"de_mas\":1}')";
    let other = "INSERT INTO settings(key,value) VALUES('ai_defaults','{\"target\":\"viejo\",\"embedding_state\":\"ready\"}')";
    let mut requests: Vec<Value> = ran().into();
    let native = "/api/memory/embeddings/native";
    let failed = json!({ "state": "error", "error": "Sin red" });
    requests.push(says(json!({ "embeddings": failed })));
    requests.extend(ran());
    requests.push(says(json!({ "embeddings": { "state": "missing" } })));
    requests.extend(ran());
    requests.extend([
        get(native),
        post(&format!("{native}/install"), json!({})),
        asked(),
        settings(),
    ]);
    requests.extend(ran());
    requests.extend([
        post(&format!("{native}/cancel"), json!({})),
        asked(),
        settings(),
    ]);
    requests.push(says(json!({ "embeddings": { "state": "missing" } })));
    requests.extend(ran());
    requests.extend([post(&format!("{native}/install"), json!({})), asked()]);
    requests.push(says(json!({ "embeddings": { "state": "error" } })));
    requests.extend(ran());
    requests.push(says(json!({ "embeddings": ready() })));
    requests.extend(ran());
    requests.extend([post(&format!("{native}/install"), json!({})), asked()]);
    requests.extend(ran());
    requests.push(jobs());
    add("old", requests, vec![], &[old]);
    add("other", ran().into(), vec![], &[old, other]);
    add("other-only", ran().into(), vec![], &[other]);

    // The model of the search is asked for on its own while another one comes, and waits for the
    // person when it was stopped.
    let now = |state: &str| {
        let query = format!(
            "UPDATE settings SET value=json_set(value,'$.embedding_state','{state}') WHERE \
             key='ai_defaults'"
        );
        json!({ "sql": query })
    };
    let mut requests = vec![says(json!({ "ocr": { "state": "downloading" } }))];
    requests.extend(ran());
    requests.push(says(json!({ "ocr": { "state": "missing" } })));
    for state in ["paused", "error", "ready", "pending"] {
        requests.push(now(state));
        requests.extend(ran());
    }
    requests.push(says(json!({ "embeddings": { "state": "missing" } })));
    requests.extend([
        now("pending"),
        post("/api/memory/defaults/provider", json!({})),
    ]);
    requests.extend([asked(), settings()]);
    add("waiting", requests, vec![], &[]);

    // Who decides about the models of files.
    let media = |value: &str| format!("INSERT INTO settings(key,value) VALUES('media','{value}')");
    let ready_first = || {
        let mut requests = vec![says(json!({ "embeddings": ready() }))];
        requests.extend(ran());
        requests
    };
    add(
        "media-off",
        ready_first(),
        vec![],
        &[&media("{\"automatic\":false}")],
    );
    add(
        "media-wrong",
        ready_first(),
        vec![],
        &[&media("{\"language\":\"xx\"}")],
    );
    add(
        "media-more",
        ready_first(),
        vec![],
        &[&media("{\"otra\":1}")],
    );
    add("media-module", ready_first(), vec!["transcriptions"], &[]);

    // What the person saves while a slow program answers stays.
    let meanwhile =
        "UPDATE settings SET value=json_set(value,'$.extraction_model','elegido') WHERE key='ai'";
    let slow = json!({ "preferred": "kiro", "kiro": models(json!([{ "id": "a" }])), "meanwhile": meanwhile });
    let mut requests = vec![says(slow)];
    requests.extend(ran());
    requests.push(says(json!({ "meanwhile": null })));
    requests.extend(ran());
    requests.push(says(
        json!({ "preferred": "opencode", "opencode": models(json!([{ "id": "p/m" }])) }),
    ));
    requests.extend([
        post("/api/memory/defaults/provider", json!({})),
        asked(),
        settings(),
    ]);
    requests.extend(ran());
    requests.push(says(json!({ "preferred": "deepseek" })));
    requests.extend([
        post("/api/memory/defaults/provider", json!({})),
        asked(),
        settings(),
    ]);
    add("meanwhile", requests, vec![], &[]);

    // What the person saves.
    let whole = json!({ "extraction": "ollama", "extraction_model": "m", "extraction_reasoning_effort": "",
        "embeddings_enabled": false, "embedding_model": "otro", "ollama_url": "http://127.0.0.1:11434",
        "remote_processing_enabled": false, "identity_auto_merge": false, "project_auto_assign": false });
    let with = |more: Value| {
        let mut body = whole.clone();
        for (key, value) in more.as_object().unwrap() {
            match value.is_null() {
                true => drop(body.as_object_mut().unwrap().remove(key)),
                false => body[key] = value.clone(),
            }
        }
        put("/api/memory/ai", body)
    };
    let remote = |engine: &str, model: &str| {
        with(
            json!({ "extraction": engine, "extraction_model": model, "remote_processing_enabled": true,
            "extraction_reasoning_effort": "high" }),
        )
    };
    let unused = |engine: &str, model: &str| {
        with(json!({ "extraction": engine, "extraction_model": model }))
    };
    let wrong = [
        json!({ "method": "PUT", "url": "/api/memory/ai" }),
        put("/api/memory/ai", json!({})),
        with(json!({ "otra": 1 })),
        with(json!({ "extraction": "gemini" })),
        with(json!({ "extraction_model": "x".repeat(201) })),
        with(json!({ "extraction_reasoning_effort": "muy alto" })),
        with(json!({ "extraction_reasoning_effort": "x".repeat(81) })),
        with(json!({ "embedding_model": "" })),
        with(json!({ "embeddings_enabled": "true" })),
        with(json!({ "ollama_url": "127.0.0.1" })),
        with(json!({ "ollama_url": "http://192.168.0.2:11434" })),
        with(json!({ "ollama_url": "http://localhost.otra.com" })),
        with(json!({ "ollama_url": "ftp://localhost" })),
        unused("opencode", "sin barra"),
        unused("opencode", "p/"),
        unused("opencode", " p/m"),
        unused("opencode", "p/m m"),
        unused("codex_cli", "-m"),
        unused("codex_cli", "a b"),
        unused("kiro", "a\u{7f}"),
        remote("opencode", ""),
        remote("claude_code", ""),
        remote("deepseek", " "),
        remote("deepseek", ""),
        remote("ollama", ""),
    ];
    let mut requests: Vec<Value> = wrong.into();
    requests.extend([asked(), settings()]);
    let good = [
        with(json!({})),
        with(
            json!({ "extraction_reasoning_effort": null, "identity_auto_merge": null, "project_auto_assign": null }),
        ),
        with(json!({ "ollama_url": " http://[::1]:11434/ " })),
        with(json!({ "ollama_url": "https://LOCALHOST/algo/" })),
        unused("opencode", ""),
        unused("opencode", "p/m/n"),
        unused("codex_cli", ""),
        unused("codex_cli", &"\u{f1}".repeat(200)),
        remote("disabled", ""),
        remote("ollama", "m"),
        remote("deepseek", "m"),
        remote("opencode", "p/m"),
        remote("claude_code", "m"),
        remote("codex_cli", "m"),
        remote("kiro", "m"),
    ];
    for request in good {
        requests.extend([request, asked(), settings()]);
    }
    let refused = json!({ "status": 409, "detail": "El proveedor rechazó el acceso" });
    requests.push(says(json!({ "refused": refused })));
    requests.extend([
        remote("kiro", "otro"),
        remote("opencode", "p/otro"),
        unused("kiro", "otro"),
        asked(),
        settings(),
    ]);
    requests.push(says(json!({ "refused": null })));
    let program = |url: &str, body: Value| post(&format!("/api/memory/{url}/test"), body);
    requests.extend([
        program("opencode", json!({ "model": "p/m" })),
        program(
            "opencode",
            json!({ "model": "p/m", "reasoning_effort": "high" }),
        ),
        program("opencode", json!({ "model": "m" })),
        program(
            "opencode",
            json!({ "model": "", "reasoning_effort": "a b", "otra": 1 }),
        ),
        program("extraction-cli/kiro", json!({ "model": "m" })),
        program(
            "extraction-cli/claude_code",
            json!({ "model": "m", "reasoning_effort": "low" }),
        ),
        program("extraction-cli/codex_cli", json!({ "model": "-m" })),
        program("extraction-cli/opencode", json!({ "model": "m" })),
        program("extraction-cli/kiro", json!({})),
        get("/api/memory/opencode"),
        get("/api/memory/extraction-cli/kiro"),
        get("/api/memory/extraction-cli/otra"),
        asked(),
    ]);
    add("saved", requests, vec![], &[]);

    // The native model is chosen before it is here, over other settings or none, and once it is.
    let native_on = || {
        with(
            json!({ "embeddings_enabled": true, "embedding_model": "embeddinggemma-2-native-q8-v1" }),
        )
    };
    let native_off = || with(json!({ "embedding_model": "embeddinggemma-2-native-q8-v1" }));
    let other_on = || with(json!({ "embeddings_enabled": true }));
    let choose = |choices: Vec<Value>| {
        let mut requests = Vec::new();
        for choice in choices {
            requests.extend([
                choice,
                json!({ "pause": true }),
                tick(),
                asked(),
                settings(),
            ]);
        }
        requests
    };
    add(
        "chosen",
        choose(vec![native_on(), native_on()]),
        vec![],
        &[],
    );
    let mut requests = choose(vec![
        other_on(),
        native_on(),
        native_off(),
        other_on(),
        native_on(),
    ]);
    requests.push(says(json!({ "embeddings": ready() })));
    requests.extend(ran());
    requests.extend(choose(vec![
        native_on(),
        native_off(),
        native_on(),
        other_on(),
        native_on(),
    ]));
    requests.push(jobs());
    add("chosen-over", requests, vec!["transcriptions"], &[]);

    // The credentials.
    let kiro = "/api/memory/credentials/kiro";
    let deepseek = "/api/memory/credentials/deepseek";
    let kept = |key: &str| json!({ "file": format!("secrets/{key}.json") });
    let delete = |url: &str| json!({ "method": "DELETE", "url": url });
    let nobody = |mut asked: Value| {
        asked["nobody"] = true.into();
        asked
    };
    let requests = vec![
        get(kiro),
        delete(kiro),
        put(kiro, json!({ "api_key": " clave-de-prueba " })),
        kept("kiro"),
        get(kiro),
        put(kiro, json!({ "api_key": "con espacio" })),
        put(kiro, json!({ "api_key": "  " })),
        put(kiro, json!({ "api_key": "x".repeat(4001) })),
        put(kiro, json!({ "api_key": 1, "otra": 1 })),
        put(kiro, json!({})),
        kept("kiro"),
        delete(kiro),
        kept("kiro"),
        get(kiro),
        put(deepseek, json!({ "api_key": " clave de prueba " })),
        kept("deepseek"),
        put(deepseek, json!({ "api_key": "" })),
        put(deepseek, json!({ "api_key": "x".repeat(2001) })),
        json!({ "method": "PUT", "url": deepseek }),
        kept("deepseek"),
        nobody(get(kiro)),
        nobody(delete(kiro)),
        nobody(put(kiro, json!({ "api_key": "a" }))),
        nobody(put(deepseek, json!({ "api_key": "a" }))),
        nobody(native_on()),
        nobody(get(native)),
        nobody(post(&format!("{native}/install"), json!({}))),
        nobody(post("/api/memory/defaults/provider", json!({}))),
        nobody(get("/api/memory/opencode")),
        nobody(get("/api/memory/extraction-cli/kiro")),
        asked(),
    ];
    add("keys", requests, vec![], &[]);
    worlds
}

struct Without(Vec<&'static str>);

impl Switches for Without {
    fn enabled(&self, module: ModuleId) -> bool {
        !self.0.contains(&module.as_str())
    }
    fn collaboration(&self) -> bool {
        true
    }
}

/// Neither program has the same clock.
fn undated(value: &mut Value) {
    match value {
        Value::String(text) if hub_js::parse_date(text).is_some() && text.len() == 24 => {
            *value = "FECHA".into();
        }
        Value::Array(items) => items.iter_mut().for_each(undated),
        Value::Object(fields) => fields.values_mut().for_each(undated),
        _ => {}
    }
}

/// Everything the memory holds, with the bytes as text.
async fn dump(memory: &Memory) -> Value {
    let db = memory.open().await.unwrap().store.context.db.clone();
    let rows = async |query: String| db.query(query, vec![]).await.unwrap();
    let text = |row: &hub_store::Row, name: &str| row.text(name).unwrap().to_owned();
    let names = "SELECT name FROM sqlite_schema WHERE type='table' AND sql NOT LIKE \
                 'CREATE VIRTUAL%' AND name NOT GLOB '*_fts*' AND name NOT GLOB '*_substrings*' AND name NOT IN \
                 ('legacy_import_commits','sqlite_sequence','settings','schema_versions','vector_versions') ORDER BY name";
    let mut dump = json!({});
    for table in rows(names.to_owned()).await {
        let table = text(&table, "name");
        let columns = format!("SELECT name,type FROM pragma_table_info('{table}')");
        let columns = rows(columns).await;
        let columns = columns.iter().map(|column| {
            let name = text(column, "name");
            match text(column, "type").as_str() {
                "BLOB" => format!("hex(\"{name}\") AS \"{name}\""),
                _ => format!("\"{name}\""),
            }
        });
        let columns: Vec<String> = columns.collect();
        let order: Vec<String> = (1..=columns.len()).map(|at| at.to_string()).collect();
        let (columns, order) = (columns.join(","), order.join(","));
        let query = format!("SELECT {columns} FROM \"{table}\" ORDER BY {order}");
        dump[table] = hub_memory::sql::jsons(&rows(query).await)
            .unwrap()
            .to_serde();
    }
    dump
}

fn texts_of(folder: &Path) -> Value {
    let files = std::fs::read_dir(folder).into_iter().flatten();
    let files = files.map(|file| {
        let path = file.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        (name, json!(std::fs::read_to_string(path).unwrap()))
    });
    Value::Object(files.collect())
}

/// What is not a request.
async fn step(world: &World, memory: &Memory, machine: &Machine, step: &Value) -> Option<Value> {
    Some(if let Some(says) = step.get("engines") {
        machine.says(says);
        Value::Null
    } else if step.get("asked").is_some() {
        json!(std::mem::take(&mut *machine.asked.lock().unwrap()))
    } else if step.get("tick").is_some() {
        let done = memory.open().await.unwrap().setup.tick().await;
        json!(done.err().map(|error| error.to_string()))
    } else if step.get("pause").is_some() {
        tokio::time::sleep(Duration::from_millis(50)).await;
        Value::Null
    } else if let Some(query) = step["sql"].as_str() {
        let db = memory.open().await.unwrap().store.context.db.clone();
        let rows = db.query(query.to_owned(), vec![]).await.unwrap();
        hub_memory::sql::jsons(&rows).unwrap().to_serde()
    } else if step.get("dump").is_some() {
        dump(memory).await
    } else if let Some(name) = step["folder"].as_str() {
        texts_of(&world.ours.0.join(name))
    } else {
        let name = step["file"].as_str()?;
        json!(std::fs::read_to_string(world.ours.0.join(name)).ok())
    })
}

/// The steps of each world in both programs; `alike` leaves out what may differ.
async fn compare(
    name: &str,
    worlds: Vec<(World, Vec<&'static str>)>,
    alike: impl Fn(&Value, &mut Value, &mut Value),
) {
    let case = worlds.iter().map(|(world, off)| {
        json!({ "directory": world.theirs.0, "requests": world.requests, "off": off })
    });
    let expected = reference(name, &case.collect::<Vec<_>>());
    let expected = expected["answers"].as_array().unwrap();
    let mut different = Vec::new();
    for ((world, off), theirs) in worlds.iter().zip(expected) {
        let machine = Arc::new(Machine {
            database: world.ours.file(),
            says: Mutex::new(json!({})),
            asked: Mutex::default(),
        });
        let switches = Arc::new(Without(off.clone()));
        let config = config_with(&world.ours.0, switches, machine.clone());
        let memory = Memory::new(config, modules);
        for (asked, theirs) in world.requests.iter().zip(theirs.as_array().unwrap()) {
            let mut ours = match step(world, &memory, &machine, asked).await {
                Some(done) => json!([200, done]),
                None => seen(&memory, asked).await,
            };
            let mut theirs = theirs.clone();
            alike(asked, &mut ours, &mut theirs);
            let differ = apart(&ours, &theirs);
            if !differ.is_empty() {
                different.push(format!("{:?} {asked}: {differ:#?}", world.ours.0));
            }
        }
        memory.close().await.unwrap();
    }
    assert!(different.is_empty(), "{}", different.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_engines_are_set_up_as_in_1_0_3() {
    let alike = |_: &Value, ours: &mut Value, theirs: &mut Value| {
        undated(ours);
        undated(theirs);
    };
    compare("engines", engines(), alike).await;
}

/// A copy with every table and every state, as 1.0.3 writes it.
fn old_copy(folder: &Folder) -> JsValue {
    let output = Command::new("node")
        .arg(fixtures().join("legacy-export.mjs"))
        .arg(&folder.0)
        .env("REPOSITORY", repository())
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(output.status.success());
    hub_js::parse(&std::fs::read_to_string(folder.0.join("copy.json")).unwrap()).unwrap()
}

/// The entries of the object under `path`, that goes through objects and lists.
fn entries<'a>(value: &'a mut JsValue, path: &[&str]) -> &'a mut Vec<(JsString, JsValue)> {
    match (value, path.split_first()) {
        (JsValue::Object(entries), None) => entries,
        (JsValue::Object(own), Some((key, path))) => {
            let entry = own.iter_mut().find(|(name, _)| *name == (*key).into());
            entries(&mut entry.unwrap().1, path)
        }
        (JsValue::Array(items), Some((at, path))) => {
            entries(&mut items[at.parse::<usize>().unwrap()], path)
        }
        _ => panic!(),
    }
}

fn put(value: &mut JsValue, path: &[&str], new: Value) {
    let (key, path) = path.split_last().unwrap();
    let entries = entries(value, path);
    entries.retain(|(name, _)| *name != (*key).into());
    entries.push(((*key).into(), JsValue::from(&new)));
}

fn take(value: &mut JsValue, path: &[&str]) -> JsValue {
    let (key, path) = path.split_last().unwrap();
    let entries = entries(value, path);
    let at = entries.iter().position(|(name, _)| *name == (*key).into());
    entries.remove(at.unwrap()).1
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_copy_comes_in_as_in_1_0_3() {
    let base = Folder::new("old-copy");
    let copy = old_copy(&base);
    let files = AtomicUsize::new(0);
    let written = |text: String| {
        let file = files.fetch_add(1, Ordering::Relaxed);
        let file = base.0.join(format!("copy-{file}.json"));
        std::fs::write(&file, text).unwrap();
        file.to_str().unwrap().to_owned()
    };
    let import = |path: &str| post("/api/memory/restore/legacy", json!({ "path": path }));
    let changed = |change: &dyn Fn(&mut JsValue)| {
        let mut copy = copy.clone();
        change(&mut copy);
        import(&written(stringify(&copy)))
    };
    let set = |path: &[&str], new: Value| changed(&|copy| put(copy, path, new.clone()));
    let without = |path: &[&str]| changed(&|copy| drop(take(copy, path)));
    let text = stringify(&copy);
    let same = || import(&written(text.clone()));
    let found = |index: &str, text: &str| {
        let query = format!("SELECT count(*) AS n FROM {index} WHERE {index} MATCH '\"{text}\"'");
        json!({ "sql": query })
    };
    let everything = || {
        [
            json!({ "dump": true }),
            json!({ "folder": "originals" }),
            found("fragments_fts", "uno"),
            found("fragments_substrings", "uatr"),
            found("entities_fts", "title"),
            found("entities_substrings", "itle"),
        ]
    };
    let mut worlds = Vec::new();
    let mut add = |name: &str, requests: Vec<Value>, before: &dyn Fn(&Folder)| {
        worlds.push((world(name, requests, before), vec![]));
    };

    // The ones that do not come in leave nothing.
    let mut originals = copy.clone();
    let originals = entries(&mut originals, &["originals"]);
    let original = originals[0].0.to_string_lossy();
    let first = originals[0].1.as_str_units().unwrap().to_string_lossy();
    let one = "6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b";
    let fresh = "00000000-0000-4000-8000-000000000001";
    let outside = |text: &str, with: &str| import(&written(text.replacen(with, "", 1)));
    let refused = vec![
        set(&["format"], "otro".into()),
        set(&["schema_version"], 0.into()),
        set(&["schema_version"], 32.into()),
        set(&["schema_version"], 1.5.into()),
        set(&["schema_version"], "uno".into()),
        without(&["schema_version"]),
        without(&["exported_at"]),
        without(&["format"]),
        without(&["tables"]),
        without(&["originals"]),
        without(&["tables", "changes"]),
        set(&["otra"], 1.into()),
        set(&["tables", "settings"], json!([])),
        set(&["tables", "rules"], json!([[1]])),
        set(&["tables", "rules"], json!([null])),
        set(&["tables", "rules"], json!({})),
        set(&["tables", "entities", "0", "otra"], 1.into()),
        set(&["tables", "entities", "0", "rid"], 1.into()),
        set(&["tables", "entities", "0", "kind"], "otro".into()),
        set(&["tables", "fragments", "0", "version_id"], fresh.into()),
        set(
            &["tables", "embeddings", "0", "embedding"],
            "[1,2,3]".into(),
        ),
        set(
            &["tables", "versions", "0", "original_path"],
            "../a.json".into(),
        ),
        set(&["tables", "versions", "0", "content_hash"], one.into()),
        set(&["originals", &original], "{}".into()),
        set(&["originals", &original], 1.into()),
        set(&["originals", &original], "{".into()),
        set(&["originals", &format!("{one}.json")], "1".into()),
        set(&["originals", "a.json"], "1".into()),
        without(&["originals", &original]),
        import(&written(text.replacen(
            "\"originals\":{",
            &format!("\"originals\":{{\"{original}\":{},", json!(first)),
            1,
        ))),
        import(&written(text[..text.len() / 2].to_owned())),
        import(&written(format!("{text} 1"))),
        import(&written(format!("{},}}", &text[..text.len() - 1]))),
        outside(&text, ":"),
        outside(&text, ","),
        import(&written(String::new())),
        import(&written("{}".to_owned())),
        import(&written("[]".to_owned())),
        import(base.0.join("no-esta.json").to_str().unwrap()),
        import(base.0.to_str().unwrap()),
        import("copy.json"),
        import(""),
        post(
            "/api/memory/restore/legacy",
            json!({ "path": "/a", "otra": 1 }),
        ),
        json!({ "method": "POST", "url": "/api/memory/restore/legacy" }),
        json!({ "method": "POST", "url": "/api/memory/restore/legacy", "nobody": true,
            "body": { "path": "/a" } }),
    ];
    let mut requests = Vec::new();
    for request in refused {
        requests.push(request);
        requests.push(json!({ "folder": "originals" }));
    }
    requests.extend(everything());
    requests.push(same());
    requests.extend(everything());
    requests.extend([
        same(),
        get("/api/memory/revision"),
        get("/api/memory/status"),
    ]);
    add("refused", requests, &|_| {});

    let came_in = |request: Value| {
        let mut requests = vec![request];
        requests.extend(everything());
        requests
    };
    // The states that the triggers of 1.0.3 did not let into its copy.
    let alive = changed(&|copy| {
        for at in ["1", "2", "3"] {
            put(
                copy,
                &["tables", "assistant_cases", at, "state"],
                "open".into(),
            );
            put(
                copy,
                &["tables", "assistant_work", at, "state"],
                "running".into(),
            );
        }
        put(
            copy,
            &["tables", "assistant_cases", "1", "send_id"],
            Value::Null,
        );
        put(
            copy,
            &["tables", "chat_channels", "1", "closed_at"],
            Value::Null,
        );
        put(
            copy,
            &["tables", "chat_channels", "2", "closed_at"],
            Value::Null,
        );
    });
    add("alive", came_in(alive), &|_| {});
    for version in [6, 7, 28, 29] {
        let request = set(&["schema_version"], version.into());
        add(&format!("version-{version}"), came_in(request), &|_| {});
        // As an object keeps its order, the version is now after the tables.
        let request = changed(&|copy| {
            take(copy, &["schema_version"]);
            entries(copy, &[]).insert(
                0,
                ("schema_version".into(), JsValue::Number(version.into())),
            );
        });
        add(
            &format!("version-{version}-first"),
            came_in(request),
            &|_| {},
        );
    }
    // The first version had only the tables that are always asked for.
    let least = changed(&|copy| {
        let required = [
            "entities",
            "connectors",
            "sources",
            "versions",
            "identities",
            "fragments",
            "fragment_projects",
            "links",
            "evidence",
            "link_evidence",
            "embeddings",
            "collection_records",
            "record_evidence",
            "rules",
            "rule_runs",
            "changes",
        ];
        entries(copy, &["tables"]).retain(|(name, _)| required.contains(&&*name.to_string_lossy()));
        put(copy, &["schema_version"], 2.into());
    });
    add("least", came_in(least.clone()), &|_| {});
    // Other ways to write the same.
    let spaced = changed(&|_| {});
    let path = spaced["body"]["path"].as_str().unwrap();
    let pretty = format!("\u{feff}{}\n", hub_js::pretty(&copy));
    std::fs::write(path, pretty).unwrap();
    add("spaced", came_in(spaced), &|_| {});
    let backwards = changed(&|copy| entries(copy, &[]).reverse());
    add("backwards", came_in(backwards), &|_| {});
    let rewritten = changed(&|copy| {
        for (_, content) in entries(copy, &["originals"]) {
            let own = hub_js::parse(&content.as_str_units().unwrap().to_string_lossy()).unwrap();
            *content = JsValue::String(hub_js::pretty(&own).as_str().into());
        }
    });
    add("rewritten", came_in(rewritten), &|_| {});
    // Values as other programs could write them.
    let odd = changed(&|copy| {
        put(copy, &["tables", "rules", "0", "enabled"], "sí".into());
        put(copy, &["tables", "rules", "1", "enabled"], 0.into());
        put(copy, &["tables", "rules", "0", "revision"], " 7 ".into());
        put(copy, &["tables", "rules", "1", "revision"], true.into());
        put(copy, &["tables", "rules", "0", "name"], 12.into());
        put(
            copy,
            &["tables", "entities", "0", "search_text"],
            "x".into(),
        );
        put(copy, &["tables", "entities", "0", "data"], "texto".into());
        put(
            copy,
            &["tables", "embeddings", "0", "embedding"],
            json!([5, "12"]),
        );
        take(copy, &["tables", "connectors", "0", "enabled"]);
    });
    add("odd", came_in(odd), &|_| {});
    // A file with the name of an original gives way to it.
    let over = |folder: &Folder| {
        std::fs::create_dir_all(folder.0.join("originals")).unwrap();
        std::fs::write(folder.0.join("originals").join(&original), "roto").unwrap();
        std::fs::write(folder.0.join("originals/otro.txt"), "ajeno").unwrap();
    };
    let mut requests = vec![set(&["format"], "otro".into())];
    requests.extend(everything());
    requests.extend(came_in(same()));
    add("over", requests, &over);

    // What a person may have without any entity stays as it was.
    for (name, own) in [
        (
            "with-chat",
            "INSERT INTO chat_channels(id,scope_key,name,path,kind,created_at,updated_at) \
             VALUES('00000000-0000-4000-8000-0000000000a1','mine','mine','/mine','workspace',\
             '2026-01-01T10:00:00.000Z','2026-01-01T10:00:00.000Z')",
        ),
        (
            "with-connector",
            "INSERT INTO connectors(id,provider,name,created_at,updated_at) \
             VALUES('00000000-0000-4000-8000-0000000000a2','slack','mine',\
             '2026-01-01T10:00:00.000Z','2026-01-01T10:00:00.000Z')",
        ),
    ] {
        let used = |folder: &Folder| {
            let file = folder.0.join("memory-v1.sqlite");
            migrate_file(&file, MigrationOptions::default()).unwrap();
            let engine = hub_store::Engine::open(&file, Role::Writer, DEFAULT_BUSY_TIMEOUT);
            let engine = engine.unwrap();
            engine.exec(own).unwrap();
        };
        let mut requests = came_in(same());
        requests.extend(came_in(least.clone()));
        add(name, requests, &used);
    }

    let alike = |_: &Value, ours: &mut Value, theirs: &mut Value| {
        // Dates of the opening and of the build, that no copy brings.
        for answer in [&mut *ours, &mut *theirs] {
            for (table, date) in [
                ("entity_index_dirty", "changed_at"),
                ("index_models", "created_at"),
                ("p2p_sequence_state", "updated_at"),
            ] {
                let rows = answer[1].get_mut(table).and_then(Value::as_array_mut);
                for row in rows.into_iter().flatten() {
                    row[date].take();
                }
            }
        }
        if ours[1]["imported"] == true {
            ours[1]["duration_ms"].take();
            theirs[1]["duration_ms"].take();
        }
        // 1.0.3 keeps a damaged original that was already there.
        if theirs[1][&original] == "roto" && ours[1][&original] == first {
            theirs[1][&original] = first.clone().into();
        }
        // A file that is not a copy, that 1.0.3 takes for a failure of its own.
        if theirs[0] == 500 && ours[0] == 422 {
            ours.take();
            theirs.take();
        }
    };
    compare("old-copies", worlds, alike).await;
}

/// What stays of 0.15 after its data were brought to this version.
#[tokio::test(flavor = "multi_thread")]
async fn the_data_of_an_earlier_version_are_told_and_removed_as_in_1_0_3() {
    const ATTEMPT: &str = "11111111-1111-4111-8111-111111111111";
    let brought = |folder: &Folder| {
        let file = folder.0.join("memory.sqlite");
        let engine = hub_store::Engine::open(&file, Role::Writer, DEFAULT_BUSY_TIMEOUT);
        let engine = engine.unwrap();
        let last = i64::try_from(hub_store::migrations::migration_count()).unwrap();
        let skipped: Vec<i64> = (49..=last).collect();
        let versions = "PRAGMA mmap_size=0;
            CREATE TABLE schema_versions (version INTEGER PRIMARY KEY, applied_at TIMESTAMP);
            BEGIN IMMEDIATE";
        engine.exec(versions).unwrap();
        hub_store::migrations::apply(&engine, &skipped, &mut || Ok(())).unwrap();
        engine.exec("COMMIT").unwrap();
        drop(engine);
        let options = SnapshotOptions {
            hub_database: Some(folder.0.join("hub.db")),
            ..SnapshotOptions::default()
        };
        let report = Arc::new(|_: &str, _: u8, _: Option<&Path>| {});
        hub_store::upgrade::upgrade_memory(&folder.0, &folder.0, &options, report).unwrap();
        // The same one in both, for the same requests to name it.
        let file = folder.0.join(".upgrade-v1.json");
        let mut receipt: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        receipt["attempt"] = ATTEMPT.into();
        std::fs::write(file, receipt.to_string()).unwrap();
    };
    let ask = |kind: &str, body: Value| post(&format!("/api/memory/backups/previous/{kind}"), body);
    let status = || get("/api/memory/backups/previous");
    let other = "22222222-2222-4222-8222-222222222222";
    let hash = "a".repeat(64);
    let requests = || {
        vec![
            status(),
            json!({ "method": "GET", "url": "/api/memory/backups/previous", "nobody": true }),
            ask("notice", json!({ "attempt": ATTEMPT })),
            ask("notice", json!({ "attempt": other })),
            ask("notice", json!({ "attempt": "x" })),
            ask("notice", json!({})),
            ask("retire", json!({ "attempt": ATTEMPT, "confirmation": "x" })),
            ask("retire", json!({ "attempt": ATTEMPT, "more": 1 })),
            ask("retire", json!({ "attempt": other })),
            ask(
                "retire",
                json!({ "attempt": ATTEMPT, "confirmation": hash }),
            ),
            status(),
            ask("retire", json!({ "attempt": ATTEMPT })),
            status(),
            ask("retire", json!({ "attempt": ATTEMPT })),
            get("/api/memory/backups"),
        ]
    };
    let worlds = vec![
        (world("previous-none", requests(), |_: &Folder| {}), vec![]),
        (world("previous", requests(), brought), vec![]),
    ];
    let told = AtomicUsize::new(0);
    let alike = |_: &Value, ours: &mut Value, theirs: &mut Value| {
        for answer in [ours, theirs] {
            let Some(state) = answer[1].get_mut("backup") else {
                continue;
            };
            if state.is_object() {
                assert!(state["bytes"].take().as_u64().unwrap() > 0);
                assert!(state["delete_at"].take().is_string());
                told.fetch_add(1, Ordering::Relaxed);
            }
        }
    };
    // 1.0.3 gives PowerShell 5 s to open the old data, less than its first start may take.
    #[cfg(windows)]
    Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg("[IO.File]::Open($env:SystemRoot + '\\win.ini', 'Open', 'Read').Dispose()")
        .status()
        .unwrap();
    compare("previous", worlds, alike).await;
    // Before it is removed, twice in each one.
    assert_eq!(told.into_inner(), 4);
}

/// 1.0.3 draws the page itself, so only what goes around it is known here.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_of_a_pdf_goes_as_an_image() {
    let folder = Folder::new("page");
    let hub = memory(&folder);
    let content = b"%PDF-1.7 tres";
    let file =
        json!({ "data_base64": STANDARD.encode(content), "filename": "a.pdf", "title": "a" });
    let saved = operation(&hub, "import_file", file).await;
    let version = saved["version_id"].as_str().unwrap();
    let image = STANDARD.encode(b"%PDF-1.7 tres2");
    let url = format!("/api/memory/files/{version}/pages/2");
    let headers = json!(["image/png", null, "nosniff", "no-store"]);
    assert_eq!(seen(&hub, &get(&url)).await, json!([200, image, headers]));
    let ask = |inline: bool| {
        let input = json!({ "version_id": version, "page": 2, "include_content": inline });
        operation(&hub, "get_file", input)
    };
    let mut expected = json!({
        "filename": "a.pdf.page-2.png", "mime_type": "image/png", "size": 14,
        "sha256": "082b6ed75303908cb3c76308d998e572032c96db8a3889864e91e16a9ec5595c",
        "version_id": version, "source_sha256": saved["attachment"]["sha256"], "page": 2,
        "pages": 3, "download_url": url,
    });
    assert_eq!(ask(false).await, expected);
    expected["data_base64"] = image.into();
    assert_eq!(ask(true).await, expected);
    hub.close().await.unwrap();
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

/// One that stopped with the gate closed left the job queue closed too.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_previous_hub_closed_is_open_again() {
    let folder = Folder::new("left-closed");
    let before = memory(&folder);
    let open = before.open().await.unwrap();
    open.admission.close().await.unwrap();
    let query = "SELECT count(*) AS n FROM settings WHERE key='update_admission'";
    let left = async |open: &Open| {
        let rows = open.store.context.db.query(query, vec![]).await.unwrap();
        rows[0].number("n")
    };
    assert_eq!(left(&open).await, Some(1.0));
    before.close().await.unwrap();
    let after = memory(&folder);
    assert_eq!(left(&after.open().await.unwrap()).await, Some(0.0));
    after.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn it_does_not_repeat_the_numbers_of_what_it_shared() {
    let folder = Folder::new("numbers");
    memory(&folder).open().await.unwrap();
    folder.sql(&[
        "INSERT INTO p2p_signer_positions(signer,kind,origin_seq,at,event_id,updated_at) \
         VALUES('one','shared_events',7,'2026-01-01T00:00:00.000Z','gone','2026-01-01')",
    ]);
    let hub = memory(&folder);
    let open = hub.open().await.unwrap();
    // The event of that position went away with the copy that was restored.
    let left = "SELECT count(*) AS n FROM p2p_signer_positions";
    let left = open.store.context.db.query(left, vec![]).await.unwrap();
    assert_eq!(left[0].number("n"), Some(0.0));
    hub.close().await.unwrap();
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
    let memory = Memory::new(config(&folder.0, Arc::new(AllOff)), modules);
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
    let receipt = open.backups.create(None, false).await.unwrap();
    let backups = folder.0.join("backups");
    let backup = |id: &str| {
        let files = std::fs::read_dir(&backups).unwrap().flatten();
        files
            .filter(|file| file.file_name().to_string_lossy().contains(id))
            .count()
    };
    assert!(backup(&receipt.id) > 0);
    let copying = open.backups.create(None, true);
    let during = async {
        while !open.admission.is_closed() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        open.backups.busy(None).await.unwrap().work
    };
    let (copied, during) = tokio::join!(copying, during);
    let error = copied.unwrap_err();
    assert_eq!(
        (during, open.backups.busy(None).await.unwrap().work),
        (1, 0)
    );
    assert_eq!(error.to_string(), "backup_barrier_timeout");
    agents(0, 1);
    let error = open.backups.create(None, false).await.unwrap_err();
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
    open.start(true);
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
        memory.open().await.unwrap().start(true);
        // The clock of the test runs ahead of the thread that reads the file.
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(60) {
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

/// Its job ends only when it is cut, and takes a moment to leave.
#[derive(Default)]
struct Waiting {
    running: AtomicUsize,
    together: AtomicUsize,
    runs: AtomicUsize,
}

impl Module for Waiting {
    fn jobs(&self) -> &'static [&'static str] {
        &["sync"]
    }

    fn call(&self, _: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Err(ContractError::internal()) })
    }

    fn run_job<'a>(&'a self, _: &'a Job, run: &'a dyn JobRun) -> Reply<'a, JobEnd, JobFailure> {
        Box::pin(async move {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.together.fetch_max(now, Ordering::SeqCst);
            self.runs.fetch_add(1, Ordering::SeqCst);
            run.cancel().cancelled().await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            Err(run.check().unwrap_err())
        })
    }
}

struct Toggled(ModuleId, AtomicBool);

impl Switches for Toggled {
    fn enabled(&self, module: ModuleId) -> bool {
        module != self.0 || !self.1.load(Ordering::SeqCst)
    }
    fn collaboration(&self) -> bool {
        true
    }
}

async fn becomes(memory: &Memory, state: &str) -> Value {
    let db = memory.open().await.unwrap().store.context.db.clone();
    let query = "SELECT state,attempts FROM jobs WHERE kind='sync'";
    let limit = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let rows = db.query(query.to_owned(), vec![]).await.unwrap();
        let job = hub_memory::sql::jsons(&rows).unwrap().to_serde()[0].clone();
        if job["state"] == state || std::time::Instant::now() > limit {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An open memory running a job of the module `connections`.
async fn working(name: &str) -> (Folder, Arc<Toggled>, Arc<Waiting>, Memory) {
    let folder = Folder::new(name);
    let switches = Arc::new(Toggled(ModuleId::Connections, AtomicBool::new(false)));
    let waiting = Arc::new(Waiting::default());
    let module = waiting.clone();
    let memory = Memory::new(config(&folder.0, switches.clone()), move |_| {
        vec![module.clone()]
    });
    let open = memory.open().await.unwrap();
    let queued = "INSERT INTO jobs(id,dedupe_key,kind,state,attempts,max_attempts,created_at,updated_at) \
                  VALUES('00000000-0000-4000-8000-0000000000c1','one','sync','queued',0,3,now(),now())";
    let db = open.store.context.db.clone();
    db.query(queued.to_owned(), vec![]).await.unwrap();
    open.start(true);
    assert_eq!(becomes(&memory, "running").await["state"], "running");
    (folder, switches, waiting, memory)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_of_a_module_turned_off_goes_back_to_the_queue() {
    let (_folder, switches, _, memory) = working("switched-job").await;
    let open = memory.open().await.unwrap();
    switches.1.store(true, Ordering::SeqCst);
    open.modules_changed(ModuleId::Connections).await.unwrap();
    let job = becomes(&memory, "queued").await;
    assert_eq!(job, json!({ "state": "queued", "attempts": 0 }));
    memory.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_cut_and_turned_on_again_is_taken_once_at_a_time() {
    let (_folder, switches, waiting, memory) = working("switched-back").await;
    let open = memory.open().await.unwrap();
    switches.1.store(true, Ordering::SeqCst);
    open.modules_changed(ModuleId::Connections).await.unwrap();
    switches.1.store(false, Ordering::SeqCst);
    open.modules_changed(ModuleId::Connections).await.unwrap();
    let limit = std::time::Instant::now() + Duration::from_secs(20);
    while waiting.runs.load(Ordering::SeqCst) < 2 {
        assert!(std::time::Instant::now() < limit, "it never ran again");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(waiting.runs.load(Ordering::SeqCst), 2);
    assert_eq!(waiting.together.load(Ordering::SeqCst), 1);
    let job = becomes(&memory, "running").await;
    assert_eq!(job, json!({ "state": "running", "attempts": 1 }));
    memory.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_of_a_module_turned_off_stops_downloading() {
    let media = [
        "ocr",
        "decoder",
        "vision",
        "audio",
        "speech",
        "speech_small",
        "diarization",
    ];
    for (name, module, expected) in [
        (
            "switched-media",
            ModuleId::Transcriptions,
            media.map(|model| format!("cancel {model}")).to_vec(),
        ),
        (
            "switched-embeddings",
            ModuleId::Memory,
            vec!["cancel embeddings".into(), "unload embeddings".into()],
        ),
    ] {
        let folder = Folder::new(name);
        let switches = Arc::new(Toggled(module, AtomicBool::new(false)));
        let machine = Arc::new(Machine::default());
        machine.says(&json!({ "speech": { "state": "downloading" },
                              "embeddings": { "state": "downloading" } }));
        let memory = Memory::new(
            config_with(&folder.0, switches.clone(), machine.clone()),
            |_| Vec::new(),
        );
        let open = memory.open().await.unwrap();
        open.modules_changed(module).await.unwrap();
        assert!(machine.asked.lock().unwrap().is_empty(), "{name}: on");
        switches.1.store(true, Ordering::SeqCst);
        open.modules_changed(module).await.unwrap();
        assert_eq!(*machine.asked.lock().unwrap(), expected, "{name}");
        memory.close().await.unwrap();
    }
}
