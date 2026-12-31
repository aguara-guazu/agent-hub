//! The registry against 1.0.3. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::modules::{MODULES, ModuleId};
use hub_js::JsValue;
use hub_memory::{
    Access, AgentContext, Body, Call, Caller, Cancel, Doors, Module, Operation, Records, Registry,
    Reply, Request, Response, Route, Scope, Switches,
};
use serde_json::Value;

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new("node")
        .arg(manifest.join("tests/fixtures/registry-reference.mjs"))
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    hub_js::parse(&text).unwrap().to_serde()
});

#[derive(Default)]
struct World {
    off: Mutex<Vec<ModuleId>>,
    alone: Mutex<bool>,
}

impl Switches for World {
    fn enabled(&self, module: ModuleId) -> bool {
        !self.off.lock().unwrap().contains(&module)
    }
    fn collaboration(&self) -> bool {
        !*self.alone.lock().unwrap()
    }
}

struct Open;

impl Records for Open {
    fn read_scope(&self, call: Call) -> Reply<'_, Call> {
        Box::pin(async { Ok(call) })
    }
    fn writable<'a>(&'a self, _raw: Option<&'a JsValue>) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn touch_session<'a>(&'a self, _agent: &'a AgentContext) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl Doors for Open {
    fn session<'a>(&'a self, request: &'a Request) -> Reply<'a, String> {
        Box::pin(async {
            match request.header("authorization") {
                Some("session") => Ok("user".to_owned()),
                _ => Err(ContractError::new(401, "sin sesión")),
            }
        })
    }
    fn update<'a>(&'a self, request: &'a Request) -> Reply<'a, ()> {
        Box::pin(async { self.session(request).await.map(|_| ()) })
    }
}

/// Answers "reached" to everything it declares.
#[derive(Default)]
struct Everything {
    operations: &'static [Operation],
    prefixes: &'static [&'static str],
    routes: &'static [Route],
    jobs: &'static [&'static str],
    fails: bool,
    trace: Arc<Mutex<Vec<&'static str>>>,
    name: &'static str,
}

fn reached() -> JsValue {
    JsValue::String("reached".into())
}

impl Module for Everything {
    fn operations(&self) -> &'static [Operation] {
        self.operations
    }
    fn prefixes(&self) -> &'static [&'static str] {
        self.prefixes
    }
    fn routes(&self) -> &'static [Route] {
        self.routes
    }
    fn jobs(&self) -> &'static [&'static str] {
        self.jobs
    }
    fn call(&self, _call: Call) -> Reply<'_, JsValue> {
        Box::pin(async {
            match self.fails {
                true => Err(ContractError::new(422, "no")),
                false => Ok(reached()),
            }
        })
    }
    fn authorize<'a>(&'a self, _route: &'static Route, _request: &'a Request) -> Reply<'a, ()> {
        Box::pin(async { Err(ContractError::new(401, "credencial")) })
    }
    fn handle(&self, _route: &'static Route, _request: Request) -> Reply<'_, Response> {
        Box::pin(async { Ok(Response::json(200, reached())) })
    }
    fn schedule(&self) -> Reply<'_, Option<i64>> {
        Box::pin(async {
            self.trace.lock().unwrap().push(self.name);
            Ok(Some(if self.name == "second" { 5 } else { 9 }))
        })
    }
    fn modules_changed(&self, _changed: ModuleId) -> Reply<'_, ()> {
        Box::pin(async {
            self.trace.lock().unwrap().push(self.name);
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.trace.lock().unwrap().push(self.name);
            Ok(())
        })
    }
    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async {
            self.trace.lock().unwrap().push(self.name);
            Err(ContractError::new(500, self.name))
        })
    }
}

fn text(value: &Value) -> &'static str {
    Box::leak(value.as_str().unwrap().to_owned().into_boxed_str())
}

fn list(value: &Value) -> &Vec<Value> {
    value.as_array().unwrap()
}

/// The operations and routes of 1.0.3 in a single module.
fn everything() -> Everything {
    let reads: Vec<&str> = list(&REFERENCE["read"]).iter().map(text).collect();
    let operations: Vec<Operation> = list(&REFERENCE["tools"])
        .iter()
        .map(|tool| text(&tool["name"]))
        .map(|name| match reads.contains(&name) {
            true => Operation::read(name),
            false => Operation::write(name),
        })
        .collect();
    let routes: Vec<Route> = list(&REFERENCE["routes"])
        .iter()
        .map(|route| {
            let path = text(&route["path"]);
            let access = match route["guarded"].as_bool().unwrap() {
                _ if path == "/api/memory/google/callback" => Access::Open,
                _ if path == "/api/assistants/teams/call" => Access::Module,
                false => Access::Handler,
                true if path.starts_with("/api/internal/") => Access::Update,
                true => Access::Session,
            };
            Route::new(text(&route["method"]), path, access)
        })
        .collect();
    Everything {
        operations: operations.leak(),
        prefixes: &["chat_", "team_", "schedule_"],
        routes: routes.leak(),
        ..Everything::default()
    }
}

fn registry(world: &Arc<World>, modules: Vec<Arc<dyn Module>>) -> Registry {
    Registry::new(modules, Arc::new(Open), world.clone(), || {}).unwrap()
}

/// Sets the switches of one of the recorded combinations.
fn enter(world: &World, seen: &Value) {
    *world.off.lock().unwrap() = list(&seen["off"])
        .iter()
        .map(|id| ModuleId::parse(id.as_str().unwrap()).unwrap())
        .collect();
    *world.alone.lock().unwrap() = seen["collaboration"] == Value::Bool(false);
}

fn agent(value: &Value) -> Option<AgentContext> {
    let meta = serde_json::json!({ "agenthub/agent": value });
    AgentContext::from_meta(Some(&JsValue::from(&meta)))
}

fn asked(authorization: &str) -> Request {
    Request {
        params: Vec::new(),
        query: JsValue::Null,
        headers: vec![("authorization".into(), authorization.into())],
        body: None,
        actor: None,
        cancel: Cancel::never(),
    }
}

fn call(operation: &str, raw: Option<JsValue>, caller: Caller) -> Call {
    Call {
        operation: operation.to_owned(),
        raw,
        input: Value::Null,
        caller,
        scope: Scope::default(),
        cancel: Cancel::never(),
    }
}

fn person() -> Caller {
    Caller {
        actor: "user".into(),
        agent: None,
    }
}

#[test]
fn the_embedded_tools_are_the_ones_of_the_reference() {
    let embedded = hub_js::parse(include_str!("../src/tools.json")).unwrap();
    let recorded = JsValue::from(&REFERENCE["tools"]);
    assert_eq!(hub_js::stringify(&embedded), hub_js::stringify(&recorded));
}

#[tokio::test]
async fn tools_and_calls_answer_as_1_0_3_with_every_switch() {
    let world = Arc::new(World::default());
    let registry = registry(&world, vec![Arc::new(everything())]);
    let mut compared = 0;
    for seen in list(&REFERENCE["seen"]) {
        enter(&world, seen);
        // With MCP off nobody reaches the list.
        if let Some(expected) = seen["tools"].as_array() {
            let tools: Vec<Value> = registry
                .tools()
                .iter()
                .map(|tool| tool.get("name").unwrap().to_serde())
                .collect();
            assert_eq!(&tools, expected, "{}", seen["off"]);
        }
        let mut answers = list(&seen["answers"]).iter();
        for case in list(&REFERENCE["calls"]) {
            for caller in list(&REFERENCE["callers"]) {
                let who = Caller {
                    actor: caller["actor"].as_str().unwrap().to_owned(),
                    agent: agent(&caller["agent"]),
                };
                assert_eq!(who.agent.is_some(), caller.get("agent").is_some());
                let name = case[0].as_str().unwrap();
                let answer = registry
                    .call(call(name, Some(JsValue::from(&case[1])), who))
                    .await;
                let answer = match answer {
                    Ok(_) => "reached".into(),
                    Err(error) => serde_json::json!([error.status, error.code, error.message]),
                };
                assert_eq!(
                    &answer,
                    answers.next().unwrap(),
                    "{case} {caller} {}",
                    seen["off"]
                );
                compared += 1;
            }
        }
    }
    assert!(compared > 5000, "{compared}");
}

#[tokio::test]
async fn routes_are_refused_as_in_1_0_3_with_every_switch() {
    let world = Arc::new(World::default());
    let registry = registry(&world, vec![Arc::new(everything())]);
    for seen in list(&REFERENCE["seen"]) {
        enter(&world, seen);
        let mut expected = list(&seen["refused"]).iter();
        for (id, route) in registry.routes() {
            for authorization in ["session", "nobody"] {
                let expected = expected.next().unwrap();
                // The reference does not run the handler of a route that is on.
                if expected == "reached" && authorization == "nobody" {
                    continue;
                }
                let answer = match registry.handle(id, asked(authorization), &Open).await {
                    Err(error) => error.status.into(),
                    Ok(Response { status: 200, .. }) => "reached".into(),
                    Ok(Response { status, body, .. }) => match body {
                        Body::Json(body) => serde_json::json!([status, body.to_serde()]),
                        other => unreachable!("{other:?}"),
                    },
                };
                if expected == "reached" && route.access == Access::Module {
                    continue;
                }
                assert_eq!(
                    &answer, expected,
                    "{route:?} {authorization} {}",
                    seen["off"]
                );
            }
        }
        assert!(expected.next().is_none());
    }
}

#[tokio::test]
async fn off_and_on_again_leaves_the_other_modules_running() {
    let world = Arc::new(World::default());
    let registry = registry(&world, vec![Arc::new(everything())]);
    for module in &MODULES {
        let Some(own) = module.operations.iter().find(|name| registry.is_read(name)) else {
            continue;
        };
        for off in [false, true, false] {
            *world.off.lock().unwrap() = if off { vec![module.id] } else { vec![] };
            let answer = registry.call(call(own, None, person())).await;
            assert_eq!(answer.is_err(), off, "{own}");
            registry
                .call(call("list_jobs", None, person()))
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn a_job_waits_while_a_module_it_needs_is_off() {
    let world = Arc::new(World::default());
    let module = Everything {
        jobs: &["sync", "process"],
        ..Everything::default()
    };
    let registry = registry(&world, vec![Arc::new(module)]);
    assert!(registry.job_module("sync").is_some() && registry.job_module("media").is_none());
    // What nobody here can run stays in the queue.
    let blocked = |kind| registry.blocked_jobs().contains(&kind);
    assert!(!blocked("sync") && !blocked("process") && blocked("media"));
    *world.off.lock().unwrap() = vec![ModuleId::Connections];
    assert!(!registry.job_enabled("sync") && registry.job_enabled("process"));
    assert!(blocked("sync") && !blocked("process"));
    *world.off.lock().unwrap() = vec![ModuleId::Memory];
    assert!(!registry.job_enabled("sync") && !registry.job_enabled("process"));
}

#[tokio::test]
async fn scheduling_changes_and_closing_reach_every_module_in_order() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let named = |name| {
        Arc::new(Everything {
            name,
            trace: trace.clone(),
            ..Everything::default()
        }) as Arc<dyn Module>
    };
    let world = Arc::new(World::default());
    let registry = registry(&world, vec![named("first"), named("second")]);
    let taken = || std::mem::take(&mut *trace.lock().unwrap());

    assert_eq!(registry.schedule().await.unwrap(), Some(5));
    assert_eq!(taken(), ["first", "second"]);
    *world.off.lock().unwrap() = vec![ModuleId::Memory];
    assert_eq!(registry.schedule().await.unwrap(), None);
    assert!(taken().is_empty());

    let (one, other) = tokio::join!(
        registry.modules_changed(ModuleId::Memory),
        registry.modules_changed(ModuleId::Agents)
    );
    one.and(other).unwrap();
    let turn = ["first", "first", "second", "second"];
    assert_eq!(taken(), [turn, turn].concat());

    assert_eq!(registry.close().await.unwrap_err().message, "first");
    assert_eq!(taken(), ["first", "second"]);
}

#[tokio::test]
async fn only_a_write_that_ended_well_wakes_the_queue() {
    static OPERATIONS: [Operation; 2] = [
        Operation::write("retry_job").wakes_jobs(),
        Operation::write("cancel_job"),
    ];
    for (fails, expected) in [(false, 1), (true, 0)] {
        let woken = Arc::new(AtomicUsize::new(0));
        let module = Everything {
            operations: &OPERATIONS,
            fails,
            ..Everything::default()
        };
        let count = woken.clone();
        let registry = Registry::new(
            vec![Arc::new(module)],
            Arc::new(Open),
            Arc::new(World::default()),
            move || {
                count.fetch_add(1, Ordering::SeqCst);
            },
        )
        .unwrap();
        for name in ["retry_job", "cancel_job"] {
            let _ = registry.call(call(name, None, person())).await;
        }
        assert_eq!(woken.load(Ordering::SeqCst), expected);
    }
}

#[test]
fn what_is_declared_twice_or_unknown_is_refused() {
    let build = |module: fn() -> Everything, times: usize| {
        let modules = (0..times).map(|_| Arc::new(module()) as Arc<dyn Module>);
        let world = Arc::new(World::default());
        Registry::new(modules.collect(), Arc::new(Open), world, || {}).err()
    };
    static UNKNOWN: [Operation; 1] = [Operation::read("not_a_tool")];
    static ROUTES: [Route; 1] = [Route::new("GET", "/x", Access::Session)];
    let unknown = || Everything {
        operations: &UNKNOWN,
        ..Everything::default()
    };
    assert!(build(unknown, 1).unwrap().contains("not_a_tool"));
    let routes = || Everything {
        routes: &ROUTES,
        ..Everything::default()
    };
    assert!(build(routes, 1).is_none() && build(routes, 2).is_some());
    let jobs = || Everything {
        jobs: &["sync"],
        ..Everything::default()
    };
    assert!(build(jobs, 1).is_none() && build(jobs, 2).is_some());
    assert!(build(everything, 1).is_none() && build(everything, 2).is_some());
}

#[tokio::test]
async fn a_signal_stops_the_work_and_a_lost_handle_does_not() {
    let (handle, cancel) = Cancel::pair();
    let other = cancel.clone();
    let waiting = tokio::spawn(async move { other.or(std::future::pending::<()>()).await });
    handle.cancel();
    assert_eq!(waiting.await.unwrap(), None);
    assert!(cancel.is_cancelled());
    assert_eq!(cancel.or(async { 1 }).await, None);

    let work = async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        2
    };
    assert_eq!(Cancel::never().or(work).await, Some(2));
}
