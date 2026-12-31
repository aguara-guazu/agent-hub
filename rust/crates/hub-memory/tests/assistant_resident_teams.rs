//! The grant of a turn and its route against 1.0.3. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::agents::teams::Errand;
use hub_memory::assistants::module::ResidentTeams;
use hub_memory::assistants::resident_teams::{Reached, ResidentGrants, TeamBackend};
use hub_memory::assistants::sessions::{OpenTeams, TeamTurn};
use hub_memory::service::admission::Admission;
use hub_memory::store::Store;
use hub_memory::{Cancel, CancelHandle, Clock, Error, Module, Reply, Request};
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    off: Mutex<HashSet<ModuleId>>,
    closed: Mutex<Vec<Value>>,
    hold: AtomicBool,
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl hub_memory::Switches for World {
    fn enabled(&self, module: ModuleId) -> bool {
        !self.off.lock().unwrap().contains(&module)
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

impl TeamBackend for World {
    fn call<'a>(
        &'a self,
        errand: Errand,
        operation: &'a str,
        input: Value,
    ) -> Reply<'a, JsValue, Error> {
        Box::pin(async move {
            (errand.is_current)()?;
            if self.hold.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            let told = json!({ "project": errand.project, "cwd": errand.folder, "operation": operation, "input": input });
            Ok(JsValue::from(&told))
        })
    }
    fn close<'a>(&'a self, project: Option<&'a str>) -> Reply<'a, (), Error> {
        self.closed.lock().unwrap().push(json!(project));
        Box::pin(async { Ok(()) })
    }
}

fn open(name: &str, project: &str, cwd: &str) -> Value {
    json!({ "open": name, "project": project, "cwd": cwd })
}

fn used(name: &str, body: Value) -> Value {
    json!({ "use": name, "body": body })
}

fn steps() -> Vec<Value> {
    let list = || json!({ "operation": "list" });
    vec![
        json!({ "clock": "2026-09-07T13:00:00.000Z" }),
        open("a", "p1", "/one"),
        used("a", list()),
        used(
            "a",
            json!({ "operation": "status", "input": { "plan_id": "x" } }),
        ),
        used("a", json!({ "operation": "boss" })),
        used("a", json!({ "operation": "list", "extra": 1 })),
        used("a", json!({ "operation": "list", "input": [] })),
        json!({ "body": list() }),
        json!({ "token": "short", "body": list() }),
        json!({ "token": "A".repeat(43), "body": list() }),
        open("b", "p1", "/one"),
        used("a", list()),
        open("c", "p2", "/two"),
        open("d", "p1", "/moved"),
        used("a", list()),
        used("b", list()),
        used("c", list()),
        json!({ "abort": "c" }),
        used("c", list()),
        json!({ "drop": "d" }),
        used("d", list()),
        open("e", "p3", "/three"),
        json!({ "available": false }),
        used("e", list()),
        open("f", "p4", "/four"),
        json!({ "available": true }),
        used("e", list()),
        json!({ "door": "closes" }),
        used("e", list()),
        open("g", "p5", "/five"),
        json!({ "door": "opens" }),
        used("e", list()),
        json!({ "clock": "2026-09-07T13:59:59.000Z" }),
        used("e", list()),
        json!({ "clock": "2026-09-07T14:00:00.000Z" }),
        used("e", list()),
    ]
}

fn assembled(memory: &Path, world: &Arc<World>) -> (ResidentGrants, Arc<Admission>) {
    let mut context = context(memory, world.clone(), world.clone());
    let admission = Arc::new(Admission::new(context.clone()));
    context.clock = world.clone();
    let reached = Reached {
        origin: Arc::new(|| "http://127.0.0.1:8123/".to_owned()),
        program: "/synthetic/agenthub-core".into(),
        command: "team-client",
    };
    let store = Store::new(context);
    let grants = ResidentGrants::new(store, admission.clone(), world.clone(), reached);
    (grants, admission)
}

fn value(turn: &TeamTurn, name: &str) -> String {
    let found = turn.env.iter().find(|(known, _)| known == name);
    found.unwrap().1.clone()
}

async fn answered(grants: &ResidentGrants, token: Option<&str>, body: Option<&Value>) -> Value {
    let request = Request {
        params: Vec::new(),
        query: JsValue::Object(Vec::new()),
        headers: token
            .map(|token| ("authorization".to_owned(), format!("Bearer {token}")))
            .into_iter()
            .collect(),
        body: body.map(JsValue::from),
        actor: None,
        cancel: Cancel::never(),
    };
    let route = &grants.routes()[0];
    let failed = |error: hub_contracts::ContractError| json!([error.status, { "detail": error.message }, null]);
    if let Err(error) = grants.authorize(route, &request).await {
        return failed(error);
    }
    match grants.handle(route, request).await {
        Ok(response) => {
            let hub_memory::Body::Json(body) = response.body else {
                panic!("a body that is not JSON")
            };
            let cache = response
                .headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("cache-control"));
            json!([response.status, body.to_serde(), cache.map(|(_, v)| v)])
        }
        Err(error) => failed(error),
    }
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<Value> {
    let world = Arc::new(World::default());
    let (grants, admission) = assembled(memory, &world);
    let mut door = None;
    let mut turns: HashMap<String, (Option<TeamTurn>, CancelHandle)> = HashMap::new();
    let mut tokens: HashMap<String, String> = HashMap::new();
    let mut answers = Vec::new();
    for step in steps {
        let text = |key: &str| step[key].as_str();
        let answer = if let Some(time) = text("clock") {
            world.now.store(parse_date(time).unwrap(), Ordering::SeqCst);
            Value::Null
        } else if let Some(name) = text("open") {
            let (handle, cancel) = Cancel::pair();
            let cwd = Path::new(step["cwd"].as_str().unwrap());
            let turn = grants.open(step["project"].as_str().unwrap(), cwd, &cancel);
            let turn = turn.await.unwrap();
            let told = turn.as_ref().map(|turn| {
                let token = value(turn, "AGENTHUB_RESIDENT_TEAM_TOKEN");
                tokens.insert(name.to_owned(), token.clone());
                let mut names: Vec<_> = turn.env.iter().map(|(n, _)| n.clone()).collect();
                names.sort();
                json!({ "url": value(turn, "AGENTHUB_RESIDENT_TEAM_URL"), "token": token.len(), "names": names, "guidance": turn.guidance })
            });
            turns.insert(name.to_owned(), (turn, handle));
            json!(told)
        } else if let Some(name) = text("drop") {
            turns.get_mut(name).unwrap().0 = None;
            Value::Null
        } else if let Some(name) = text("abort") {
            turns[name].1.cancel();
            Value::Null
        } else if step["door"] == "closes" {
            door = Some(admission.close().await.unwrap());
            Value::Null
        } else if step["door"] == "opens" {
            admission.reopen(&door.take().unwrap()).await.unwrap();
            Value::Null
        } else if let Some(available) = step["available"].as_bool() {
            let mut off = world.off.lock().unwrap();
            off.clear();
            if !available {
                off.insert(ModuleId::Mcp);
            }
            Value::Null
        } else {
            let token = text("use")
                .map(|name| tokens[name].as_str())
                .or(text("token"));
            answered(&grants, token, step.get("body")).await
        };
        answers.push(answer);
    }
    answers
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_answers_as_1_0_3_and_ends_with_its_turn() {
    let folder = std::env::temp_dir().join(format!("hub-grant-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    let steps = steps();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(&steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-teams-reference.mjs"))
        .arg(&file)
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|text| parse(text).unwrap().to_serde())
        .collect();
    let ours = ours(&folder, &steps).await;
    assert_eq!(ours.len(), expected.len());
    for ((step, ours), theirs) in steps.iter().zip(&ours).zip(&expected) {
        let text = |value: &Value| stringify(&JsValue::from(value));
        assert_eq!(text(ours), text(theirs), "{step}");
    }

    // Closing the module or the teams of a project.
    let world = Arc::new(World::default());
    let (grants, _) = assembled(&folder, &world);
    let cancel = Cancel::never();
    let turn = grants.open("p", Path::new("/one"), &cancel).await.unwrap();
    let turn = turn.unwrap();
    assert_eq!(value(&turn, "AGENTHUB_RESIDENT_TEAM_CLI"), "team-client");
    assert_eq!(
        value(&turn, "AGENTHUB_RESIDENT_TEAM_NODE"),
        "/synthetic/agenthub-core"
    );
    ResidentTeams::close(&grants, Some("p")).await.unwrap();
    assert_eq!(*world.closed.lock().unwrap(), [json!("p")]);
    grants.pause().await.unwrap();
    let token = value(&turn, "AGENTHUB_RESIDENT_TEAM_TOKEN");
    let body = json!({ "operation": "list" });
    assert_eq!(answered(&grants, Some(&token), Some(&body)).await[0], 409);
    // A paused grant is refused before its body is read.
    let wrong = json!({ "operation": "no" });
    assert_eq!(answered(&grants, Some(&token), Some(&wrong)).await[0], 409);
    grants.resume().await.unwrap();
    assert_eq!(answered(&grants, Some(&token), Some(&body)).await[0], 200);
    world.hold.store(true, Ordering::SeqCst);
    let held = tokio::spawn({
        let (grants, token, body) = (grants.clone(), token.clone(), body.clone());
        async move { answered(&grants, Some(&token), Some(&body)).await }
    });
    while grants.busy().await.unwrap().work == 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(grants.busy().await.unwrap().work, 1);
    held.abort();
    assert!(held.await.is_err());
    assert_eq!(grants.busy().await.unwrap().work, 0);
    world.hold.store(false, Ordering::SeqCst);
    Module::close(&grants).await.unwrap();
    assert_eq!(answered(&grants, Some(&token), Some(&body)).await[0], 401);
    // Windows keeps the files of a database that is still closing.
    let _ = std::fs::remove_dir_all(&folder);
}
