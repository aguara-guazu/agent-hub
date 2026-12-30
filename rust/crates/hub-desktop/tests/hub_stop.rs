//! The coordinated stop against `hub-stop.ts` and `stop-intent.ts` of 1.0.3.

#![allow(clippy::unwrap_used)]

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use common::reference;
use hub_contracts::Secret;
use hub_desktop::BoxFuture;
use hub_desktop::hub_stop::{
    Client, CoreProcess, Input, Limits, Outcome, Phase, Quitting, Reason, Release, StopRun,
    StopView, countdown, guarded_quit_stop, is_terminal, parse_view, quit_phase, reasons_of,
    reconcile_quit_stop, report_of,
};
use hub_desktop::process_identity::Identity;
use hub_desktop::session::{Answered, Call, Core};
use hub_desktop::stop_intent::{self, StopIntent};
use hub_js::JsValue;
use serde_json::{Value, json};

#[derive(Default)]
struct Trace {
    calls: Mutex<Vec<Value>>,
    logs: Mutex<Vec<String>>,
    views: Mutex<Vec<String>>,
    holds: AtomicU32,
    releases: Arc<AtomicU32>,
    before_commit: AtomicU32,
}

impl Trace {
    fn line(self: &Arc<Self>) -> hub_desktop::Log {
        let trace = self.clone();
        Arc::new(move |line| trace.logs.lock().unwrap().push(line.to_owned()))
    }

    fn json(&self) -> Value {
        json!({
            "calls": *self.calls.lock().unwrap(),
            "logs": *self.logs.lock().unwrap(),
            "views": *self.views.lock().unwrap(),
            "holds": self.holds.load(Ordering::Relaxed),
            "releases": self.releases.load(Ordering::Relaxed),
            "beforeCommit": self.before_commit.load(Ordering::Relaxed),
        })
    }
}

/// The scripted core: what it answers and how its process looks.
struct Fake {
    trace: Arc<Trace>,
    routes: Mutex<HashMap<String, VecDeque<Value>>>,
    pid: u32,
    running: AtomicBool,
    identities: Mutex<VecDeque<Value>>,
    gone: AtomicBool,
    run: OnceLock<Arc<StopRun>>,
    runs: Mutex<Vec<Arc<StopRun>>>,
}

impl Fake {
    fn new(scenario: &Value, trace: Arc<Trace>) -> Arc<Self> {
        let routes = scenario["routes"]
            .as_object()
            .map(|routes| {
                routes
                    .iter()
                    .map(|(key, steps)| {
                        (
                            key.clone(),
                            steps.as_array().unwrap().iter().cloned().collect(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let identities = scenario["core"]["identities"]
            .as_array()
            .map_or_else(|| vec![json!("start-1")], Clone::clone);
        Arc::new(Self {
            trace,
            routes: Mutex::new(routes),
            pid: 42,
            running: AtomicBool::new(scenario["core"]["running"] != json!(false)),
            identities: Mutex::new(identities.into()),
            gone: AtomicBool::new(false),
            run: OnceLock::new(),
            runs: Mutex::default(),
        })
    }

    fn latest(&self) -> Option<Arc<StopRun>> {
        self.runs.lock().unwrap().last().cloned()
    }
}

impl Core for Fake {
    fn call(&self, call: Call) -> BoxFuture<'_, Result<Answered, String>> {
        Box::pin(async move {
            let header = |name: &str| {
                call.headers
                    .iter()
                    .find(|(found, _)| *found == name)
                    .map(|(_, value)| value.clone())
            };
            self.trace.calls.lock().unwrap().push(json!([
                if call.post { "POST" } else { "GET" },
                call.path,
                call.body,
                header("Content-Type"),
                header("x-agenthub-update-secret"),
            ]));
            let key = call.path.replace("/api/internal/hub-stop", "");
            let key = key.split('?').next().unwrap().to_owned();
            let step = {
                let mut routes = self.routes.lock().unwrap();
                match routes.get_mut(&key) {
                    Some(queue) if queue.len() > 1 => queue.pop_front().unwrap(),
                    Some(queue) => queue[0].clone(),
                    None => json!({ "error": "sin guion" }),
                }
            };
            if let (Some(reason), Some(run)) = (step["cancel"].as_str(), self.latest()) {
                run.cancel(reason);
            }
            if step["retry"] == json!(true)
                && let Some(run) = self.latest()
            {
                tokio::spawn(async move { run.retry().await });
            }
            if step["stops"] == json!(true) {
                self.running.store(false, Ordering::Relaxed);
            }
            if step["gone"] == json!(true) {
                self.gone.store(true, Ordering::Relaxed);
            }
            if let Some(error) = step["error"].as_str() {
                return Err(error.to_owned());
            }
            let body = step["raw"]
                .as_str()
                .map_or_else(|| step["body"].to_string(), str::to_owned);
            let status = step["status"].as_u64().unwrap_or(200);
            Ok(Answered {
                status: u16::try_from(status).unwrap(),
                body,
            })
        })
    }
}

impl CoreProcess for Fake {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn identity(&self, _: u32) -> BoxFuture<'_, Identity> {
        Box::pin(async move {
            if self.gone.load(Ordering::Relaxed) {
                return Identity::Gone;
            }
            let found = {
                let mut queue = self.identities.lock().unwrap();
                if queue.len() > 1 {
                    queue.pop_front().unwrap()
                } else {
                    queue[0].clone()
                }
            };
            match found.as_str() {
                None => Identity::Gone,
                Some("unknown") => Identity::Unknown,
                Some(start) => Identity::Alive(start.to_owned()),
            }
        })
    }

    fn hold(&self) -> Release {
        self.trace.holds.fetch_add(1, Ordering::Relaxed);
        let releases = self.trace.releases.clone();
        Box::new(move || {
            releases.fetch_add(1, Ordering::Relaxed);
        })
    }
}

fn start(scenario: &Value, fake: &Arc<Fake>, client: &Arc<Client>) -> Arc<StopRun> {
    let input = &scenario["input"];
    let text = |name: &str| input[name].as_str().map(str::to_owned);
    let reason = Reason::of(input["reason"].as_str().unwrap()).unwrap();
    let mut wanted = Input::new(text("sourceId").unwrap(), reason);
    wanted.target_version = text("targetVersion");
    wanted.transaction_id = text("transactionId");
    let trace = fake.trace.clone();
    wanted.on_view = Some(Arc::new(move |view: &StopView| {
        trace
            .views
            .lock()
            .unwrap()
            .push(view.state.name().to_owned());
    }));
    if let Some(before) = text("beforeCommit") {
        let trace = fake.trace.clone();
        wanted.before_commit = Some(Arc::new(move || {
            trace.before_commit.fetch_add(1, Ordering::Relaxed);
            let fails = before == "fail";
            Box::pin(async move {
                if fails {
                    Err("instalador roto".to_owned())
                } else {
                    Ok(())
                }
            })
        }));
    }
    let mut limits = Limits {
        poll: Duration::from_millis(1),
        exit_wait: Duration::from_millis(300),
        ..Limits::default()
    };
    let limit = |name: &str| {
        scenario["limits"][name]
            .as_u64()
            .map(|limit| u32::try_from(limit).unwrap())
    };
    limits.max_unreachable = limit("maxUnreachable");
    limits.max_identity_failures = limit("maxIdentityFailures");
    limits.max_commit_rounds = limit("maxCommitRounds").unwrap_or(limits.max_commit_rounds);
    limits.max_cancel_attempts = limit("maxCancelAttempts").unwrap_or(limits.max_cancel_attempts);
    limits.max_commit_attempts = limit("maxCommitAttempts").unwrap_or(limits.max_commit_attempts);
    let run = StopRun::start(client.clone(), fake.clone(), limits, wanted);
    let _ = fake.run.set(run.clone());
    fake.runs.lock().unwrap().push(run.clone());
    run
}

fn client(fake: &Arc<Fake>) -> Arc<Client> {
    Arc::new(Client::new(
        fake.clone(),
        Secret::new("drain-secret"),
        fake.trace.line(),
    ))
}

fn outcome_json(outcome: &Outcome) -> Value {
    let mut found = json!({
        "kind": "", "code": null, "uncertain": false, "stopId": null, "pid": null,
        "start": null, "view": null,
    });
    match outcome {
        Outcome::Committed {
            stop_id,
            pid,
            start,
        } => {
            found["kind"] = json!("committed");
            found["stopId"] = json!(stop_id);
            found["pid"] = json!(pid);
            found["start"] = json!(start);
        }
        Outcome::Postponed(view) => {
            found["kind"] = json!("postponed");
            found["view"] = json!(view.state.name());
        }
        Outcome::Cancelled(view) => {
            found["kind"] = json!("cancelled");
            found["view"] = json!(view.as_ref().map(|view| view.state.name()));
        }
        Outcome::Failed {
            code,
            view,
            uncertain,
        } => {
            found["kind"] = json!("failed");
            found["code"] = json!(code);
            found["uncertain"] = json!(uncertain);
            found["view"] = json!(view.as_ref().map(|view| view.state.name()));
        }
    }
    found
}

fn view(state: &str) -> Value {
    json!({ "stop_id": "stop 1/a", "source_id": "src-1", "reason": "update", "state": state })
}

fn answer(state: &str) -> Value {
    json!({ "body": view(state) })
}

fn lease() -> Value {
    json!({ "body": {
        "lease": "lease-1", "generation": 3, "boot_id": "boot-1", "expires_in_ms": 600_000,
    } })
}

fn update(routes: Value) -> Value {
    json!({
        "input": {
            "sourceId": "src-1", "reason": "update", "targetVersion": "2.0.0",
            "transactionId": "tx-1",
        },
        "limits": {},
        "routes": routes,
    })
}

fn with(mut scenario: Value, path: &str, value: Value) -> Value {
    let mut at = &mut scenario;
    for part in path.split('.') {
        at = &mut at[part];
    }
    *at = value;
    scenario
}

fn scenarios() -> Vec<(&'static str, Value)> {
    let committed = json!({ "body": view("applied"), "stops": true });
    let happy = json!({ "": [answer("ready")], "/drain": [lease()], "/commit": [committed] });
    let waiting = |state: &str| json!({ "": [answer("requested")], "/status": [answer(state)] });
    let ready = |drain: Value, commit: Value| {
        json!({
            "": [answer("ready")], "/status": [answer("ready")], "/drain": drain,
            "/commit": commit, "/cancel": [answer("cancelled")],
        })
    };
    let conflict = |code: &str| json!({ "status": 409, "body": { "reasons": [{ "code": code }] } });
    let failing = |status: u16| json!({ "status": status, "body": { "detail": "no" } });
    let mut applied = view("ready");
    applied["error"] = json!({ "code": "x", "actions": ["commit", "nope"] });
    vec![
        ("happy", update(happy.clone())),
        (
            "leaves by identity",
            update(json!({
                "": [answer("ready")], "/drain": [lease()],
                "/commit": [{ "body": view("applied"), "gone": true }],
            })),
        ),
        (
            "pid taken by another",
            with(
                update(ready(json!([lease()]), json!([answer("applied")]))),
                "core",
                json!({ "identities": ["start-1", "unknown", "start-2"] }),
            ),
        ),
        (
            "waits and then ready",
            update(json!({
                "": [answer("requested")],
                "/status": [answer("notifying"), answer("waiting_members"), answer("ready")],
                "/drain": [lease()], "/commit": [committed],
            })),
        ),
        ("postponed", update(waiting("postponed"))),
        ("cancelled by the core", update(waiting("cancelled"))),
        ("resumed", update(waiting("resumed"))),
        (
            "never created",
            update(json!({ "": [{ "error": "fetch failed" }] })),
        ),
        (
            "created on the last try",
            update(json!({
                "": [failing(500), { "raw": "nope" }, { "body": null }, answer("cancelled")],
            })),
        ),
        (
            "view without source",
            update(
                json!({ "": [{ "body": { "stop_id": "s", "reason": "update", "state": "ready" } }] }),
            ),
        ),
        (
            "unreachable",
            with(
                update(json!({ "": [answer("requested")], "/status": [{ "error": "timeout" }] })),
                "limits",
                json!({ "maxUnreachable": 4 }),
            ),
        ),
        (
            "unreachable to quit",
            with(
                update(json!({ "": [answer("requested")], "/status": [failing(503)] })),
                "input.reason",
                json!("quit"),
            ),
        ),
        (
            "unreachable to update",
            update(json!({ "": [answer("requested")], "/status": [failing(503)] })),
        ),
        (
            "cancelled by the person",
            update(json!({
                "": [answer("requested")],
                "/status": [{ "body": view("notifying"), "cancel": "cancelled_by_user" }],
                "/cancel": [failing(409), answer("notifying"), answer("cancelled")],
            })),
        ),
        (
            "cancellation not confirmed",
            with(
                update(json!({
                    "": [{ "body": view("requested"), "cancel": "cancelled_by_user" }],
                    "/status": [answer("notifying")], "/cancel": [failing(409)],
                })),
                "limits",
                json!({ "maxCancelAttempts": 3 }),
            ),
        ),
        (
            "retry asked",
            update(json!({
                "": [answer("requested")],
                "/status": [{ "body": view("notifying"), "retry": true }, answer("cancelled")],
                "/retry": [answer("notifying")],
            })),
        ),
        (
            "drain converges",
            update(ready(
                json!([
                    conflict("jobs_nonresumable"),
                    conflict("mcp_inflight"),
                    lease()
                ]),
                json!([committed]),
            )),
        ),
        (
            "drain refused",
            update(ready(
                json!([
                    conflict("other"),
                    { "status": 409, "body": { "reasons": [
                        { "code": "jobs_nonresumable" }, {}, { "code": "other" },
                    ] } },
                    { "status": 409, "body": {} }, failing(500),
                    { "error": "down" },
                    { "body": { "lease": "l", "generation": 1, "boot_id": "b", "expires_in_ms": 1000 } },
                    { "body": { "lease": "l", "generation": 1, "boot_id": "b", "expires_in_ms": 60_000 } },
                    { "raw": "nope" },
                    lease(),
                ]),
                json!([committed]),
            )),
        ),
        (
            "without a transaction",
            with(update(happy.clone()), "input.transactionId", Value::Null),
        ),
        (
            "without identity",
            with(
                with(
                    update(ready(json!([lease()]), json!([committed]))),
                    "input.reason",
                    json!("quit"),
                ),
                "core",
                json!({ "identities": [null] }),
            ),
        ),
        (
            "without identity to update",
            with(
                with(
                    update(ready(json!([lease()]), json!([committed]))),
                    "core",
                    json!({ "running": false }),
                ),
                "limits",
                json!({ "maxIdentityFailures": 4 }),
            ),
        ),
        (
            "commit not scheduled yet",
            update(ready(
                json!([lease()]),
                json!([failing(503), failing(503), committed]),
            )),
        ),
        (
            "commit refused",
            update(ready(json!([lease()]), json!([failing(409)]))),
        ),
        (
            "commit not confirmed",
            with(
                update(ready(json!([lease()]), json!([{ "error": "reset" }]))),
                "limits",
                json!({ "maxCommitRounds": 3 }),
            ),
        ),
        (
            "commit not confirmed with 500",
            with(
                update(ready(json!([lease()]), json!([failing(500)]))),
                "limits",
                json!({ "maxCommitRounds": 2, "maxCommitAttempts": 3 }),
            ),
        ),
        (
            "cancel after the commit started",
            with(
                update(ready(
                    json!([lease()]),
                    json!([{ "error": "reset", "cancel": "late" }, committed]),
                )),
                "limits",
                json!({ "maxCommitRounds": 3 }),
            ),
        ),
        (
            "core does not leave",
            update(ready(json!([lease()]), json!([answer("applied")]))),
        ),
        (
            "before commit",
            with(update(happy.clone()), "input.beforeCommit", json!("ok")),
        ),
        (
            "before commit fails",
            with(
                update(ready(json!([lease()]), json!([committed]))),
                "input.beforeCommit",
                json!("fail"),
            ),
        ),
        (
            "cancelled while leasing",
            update(ready(
                json!([{ "body": lease()["body"], "cancel": "cancelled_by_user" }]),
                json!([committed]),
            )),
        ),
        (
            "already applied",
            update(json!({ "": [answer("applied")], "/commit": [committed] })),
        ),
        (
            "offers the commit",
            update(json!({ "": [{ "body": applied }], "/commit": [committed] })),
        ),
    ]
}

#[tokio::test(start_paused = true)]
async fn runs_as_the_reference() {
    let scenarios = scenarios();
    let inputs: Vec<&Value> = scenarios.iter().map(|(_, scenario)| scenario).collect();
    let expected = reference(&json!({ "mode": "run", "scenarios": inputs }));
    let expected = expected.as_array().unwrap();
    assert_eq!(expected.len(), scenarios.len());
    for ((name, scenario), expected) in scenarios.iter().zip(expected) {
        let trace = Arc::new(Trace::default());
        let fake = Fake::new(scenario, trace.clone());
        let outcome = start(scenario, &fake, &client(&fake)).done().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut found = trace.json();
        found["outcome"] = outcome_json(&outcome);
        assert_eq!(&found, expected, "{name}");
    }
}

/// The app around a close.
struct App {
    scenario: Value,
    fake: Arc<Fake>,
    client: Arc<Client>,
    forced: AtomicBool,
    cleared: AtomicU32,
    running: Mutex<Vec<&'static str>>,
    update: Option<Arc<StopRun>>,
    core_running: Mutex<VecDeque<bool>>,
}

impl App {
    fn new(scenario: Value, trace: Arc<Trace>) -> Self {
        let core = scenario.get("run").unwrap_or(&scenario).clone();
        let fake = Fake::new(&core, trace);
        let client = client(&fake);
        let update =
            (scenario["activeUpdate"] == json!(true)).then(|| start(&core, &fake, &client));
        let core_running = scenario["coreRunning"]
            .as_array()
            .map(|all| all.iter().map(|on| on.as_bool().unwrap()).collect())
            .unwrap_or_default();
        Self {
            forced: AtomicBool::new(scenario["forced"] == "already"),
            scenario,
            fake,
            client,
            cleared: AtomicU32::new(0),
            running: Mutex::default(),
            update,
            core_running: Mutex::new(core_running),
        }
    }
}

impl Quitting for App {
    fn active_update(&self) -> Option<Arc<StopRun>> {
        self.update.clone()
    }

    fn start_quit(&self) -> Result<Arc<StopRun>, String> {
        if let Some(why) = self.scenario["startFails"].as_str() {
            return Err(why.to_owned());
        }
        Ok(start(&self.scenario["run"], &self.fake, &self.client))
    }

    fn forced(&self) -> bool {
        self.forced.load(Ordering::Relaxed)
    }

    fn core_running(&self) -> bool {
        let mut queue = self.core_running.lock().unwrap();
        if queue.len() > 1 {
            queue.pop_front().unwrap()
        } else {
            queue[0]
        }
    }

    fn clear_intent(&self) -> Result<(), String> {
        if self.scenario["clearFails"] == json!(true) {
            return Err("disco lleno".to_owned());
        }
        self.cleared.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn running(&self, run: Option<&Arc<StopRun>>) {
        let what = if run.is_some() { "run" } else { "none" };
        self.running.lock().unwrap().push(what);
    }
}

#[tokio::test(start_paused = true)]
async fn closes_as_the_reference() {
    let quit = |routes: Value| {
        with(
            update(routes),
            "input",
            json!({ "sourceId": "src-1", "reason": "quit" }),
        )
    };
    let mine = |state: &str| {
        let mut view = view(state);
        view["reason"] = json!("quit");
        json!({ "body": view })
    };
    let committed = json!({ "body": view("applied"), "stops": true });
    let happy = quit(json!({ "": [mine("ready")], "/drain": [lease()], "/commit": [committed] }));
    let ends = |state: &str, cancel: Value, status: Value| {
        quit(
            json!({ "": [mine("requested")], "/status": [mine(state), status], "/cancel": [cancel] }),
        )
    };
    let waiting = quit(json!({
        "": [mine("requested")], "/status": [mine("notifying")], "/cancel": [mine("cancelled")],
    }));
    let no = json!({ "status": 409, "body": {} });
    let scenarios = vec![
        ("committed", json!({ "run": happy })),
        (
            "cancelled by the person",
            json!({ "run": ends("cancelled", no.clone(), no.clone()) }),
        ),
        (
            "postponed and settled by the cancellation",
            json!({ "run": ends("postponed", mine("postponed"), no.clone()) }),
        ),
        (
            "resumed and settled by the status",
            json!({ "run": ends("resumed", no.clone(), mine("applied")) }),
        ),
        (
            "not settled",
            json!({ "run": ends("postponed", no.clone(), mine("ready")) }),
        ),
        (
            "never created",
            json!({ "run": quit(json!({ "": [{ "error": "down" }] })) }),
        ),
        (
            "signal already",
            json!({ "run": happy, "forced": "already" }),
        ),
        (
            "signal while waiting",
            json!({ "run": waiting, "forced": "soon" }),
        ),
        (
            "over an update",
            json!({
                "run": quit(json!({
                    "": [mine("requested"), mine("ready")], "/status": [mine("notifying")],
                    "/cancel": [mine("cancelled")], "/drain": [lease()], "/commit": [committed],
                })),
                "activeUpdate": true,
            }),
        ),
        (
            "cannot start",
            json!({ "run": happy, "startFails": "sin permiso" }),
        ),
        (
            "cannot clear",
            json!({ "run": ends("cancelled", no.clone(), no.clone()), "clearFails": true }),
        ),
    ];
    let inputs: Vec<&Value> = scenarios.iter().map(|(_, scenario)| scenario).collect();
    let expected = reference(&json!({ "mode": "quit", "scenarios": inputs }));
    let expected = expected.as_array().unwrap();
    assert_eq!(expected.len(), scenarios.len());
    for ((name, scenario), expected) in scenarios.iter().zip(expected) {
        let trace = Arc::new(Trace::default());
        let app = Arc::new(App::new(scenario.clone(), trace.clone()));
        if scenario["forced"] == "soon" {
            let app = app.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                app.forced.store(true, Ordering::Relaxed);
            });
        }
        let decision = guarded_quit_stop(&app.client, app.as_ref()).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut found = trace.json();
        found["decision"] = json!(format!("{decision:?}").to_lowercase());
        found["cleared"] = json!(app.cleared.load(Ordering::Relaxed));
        found["running"] = json!(*app.running.lock().unwrap());
        let mut expected = expected.clone();
        // While it waits for the signal the number of turns of the poll depends on the clock.
        if scenario["forced"] == "soon" {
            for side in [&mut found, &mut expected] {
                let calls = side["calls"].as_array_mut().unwrap();
                calls.dedup();
                let views = side["views"].as_array_mut().unwrap();
                views.dedup();
            }
        }
        assert_eq!(found, expected, "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn reconciles_as_the_reference() {
    let base = |status: Value, cancel: Value| {
        json!({
            "sourceId": "src-1", "stopId": "stop 1/a", "coreRunning": [true],
            "routes": { "/status": status, "/cancel": cancel },
        })
    };
    let mine = |state: &str| {
        let mut view = view(state);
        view["reason"] = json!("quit");
        json!({ "body": view })
    };
    let no = json!({ "status": 409, "body": {} });
    let mut other = mine("notifying");
    other["body"]["source_id"] = json!("src-2");
    let scenarios = vec![
        ("not found", base(json!([{ "status": 404 }]), json!([no]))),
        ("no stop", base(json!([{ "body": null }]), json!([no]))),
        (
            "of an update",
            base(json!([answer("notifying")]), json!([no])),
        ),
        ("of another", base(json!([other]), json!([no]))),
        ("terminal", base(json!([mine("postponed")]), json!([no]))),
        (
            "cancelled",
            base(json!([mine("notifying")]), json!([mine("cancelled")])),
        ),
        (
            "seen on the status",
            base(json!([mine("notifying"), mine("cancelled")]), json!([no])),
        ),
        ("kept", base(json!([mine("notifying")]), json!([no]))),
        (
            "not understood",
            base(json!([{ "raw": "nope" }]), json!([no])),
        ),
        (
            "core down and then up",
            with(
                base(json!([{ "status": 404 }]), json!([no])),
                "coreRunning",
                json!([false, false, true]),
            ),
        ),
        (
            "core always down",
            with(
                base(json!([{ "status": 404 }]), json!([no])),
                "coreRunning",
                json!([false]),
            ),
        ),
        (
            "without a stop id",
            with(
                base(json!([{ "status": 404 }]), json!([no])),
                "stopId",
                Value::Null,
            ),
        ),
    ];
    let inputs: Vec<&Value> = scenarios.iter().map(|(_, scenario)| scenario).collect();
    let expected = reference(&json!({ "mode": "reconcile", "scenarios": inputs }));
    let expected = expected.as_array().unwrap();
    assert_eq!(expected.len(), scenarios.len());
    for ((name, scenario), expected) in scenarios.iter().zip(expected) {
        let trace = Arc::new(Trace::default());
        let app = App::new(scenario.clone(), trace.clone());
        let removed = reconcile_quit_stop(
            &app.client,
            &app,
            scenario["sourceId"].as_str().unwrap(),
            scenario["stopId"].as_str(),
        )
        .await
        .unwrap();
        let found = json!({
            "calls": *trace.calls.lock().unwrap(),
            "logs": *trace.logs.lock().unwrap(),
            "cleared": app.cleared.load(Ordering::Relaxed),
            "removed": removed,
        });
        assert_eq!(&found, expected, "{name}");
    }
}

#[test]
fn reads_views_as_the_reference() {
    let now = 1_767_000_000_000_i64;
    let full = json!({
        "stop_id": "s", "source_id": "src", "reason": "update", "state": "applied",
        "transaction_id": "tx-9", "target_version": "2.0.0",
        "deadline_at": "2025-12-29T09:21:30.500Z", "force_at": "2025-12-29T09:25:00Z",
        "retry_not_before": "2025-12-29T10:00:00Z", "backup_pending": true, "ready": true,
        "waiting_for": {
            "coordinators": ["a", 1, "b"], "leaders_in_turn": ["c"],
            "members": [{ "member_id": "m" }, { "member_id": "" }, "x", null],
        },
        "error": { "code": "legacy_gateways", "detail": "{\"count\":3}", "actions": ["retry", "cancel", "z"] },
    });
    let mut views = vec![full.clone(), json!(null), json!([]), json!("x"), json!({})];
    let change = |path: &str, value: Value| with(full.clone(), path, value);
    for state in [
        "requested",
        "notifying",
        "waiting_confirmations",
        "waiting_members",
        "stopping_fleet",
        "ready",
        "applied",
        "resumed",
        "postponed",
        "cancelled",
        "other",
    ] {
        let plain = json!({ "stop_id": "s", "source_id": "src", "reason": "quit", "state": state,
            "deadline_at": "2025-12-29T09:21:30.500Z" });
        views.push(with(
            plain.clone(),
            "grace_started_at",
            json!("2025-12-29T09:00:00Z"),
        ));
        views.push(plain);
    }
    views.extend([
        change("stop_id", json!("")),
        change("source_id", json!(5)),
        change("reason", json!("other")),
        change("forced", json!(true)),
        change("forced", json!("true")),
        change("state", json!("notifying")),
        change("deadline_at", json!("not a date")),
        change("error", json!({ "code": "", "actions": ["retry"] })),
        change("error", json!("x")),
        change("error", json!({ "code": "c", "detail": "{\"count\":-1}" })),
        change(
            "error",
            json!({ "code": "legacy_gateways", "detail": "{\"count\":1.5}" }),
        ),
        change(
            "error",
            json!({ "code": "legacy_gateways", "detail": "nope" }),
        ),
        change("error", json!({ "code": "legacy_gateways" })),
        change("waiting_for", json!(3)),
        change("target_version", json!("3.0.0")),
    ]);
    let expected =
        reference(&json!({ "mode": "views", "views": views, "now": now, "running": "2.0.0" }));
    let expected = expected.as_array().unwrap();
    assert_eq!(expected.len(), views.len());
    for (body, expected) in views.iter().zip(expected) {
        let found = parse_view(&JsValue::from(body)).map(|view| {
            let (phase, left) = quit_phase(&view, now);
            let phase = match phase {
                Phase::Waiting => "waiting",
                Phase::Grace => "grace",
                Phase::Forced => "forced",
                Phase::Closing => "closing",
            };
            let rebuilt = stop_intent::from_active_stop(Some(&view), "2.0.0");
            json!({
                "ids": [view.stop_id, view.source_id, view.transaction_id, view.target_version,
                    view.retry_not_before, view.reason.name()],
                "flags": [view.backup_pending, view.ready, view.forced],
                "report": report_of(&view),
                "reasons": reasons_of(&view),
                "phase": [phase, left],
                "countdown": countdown(left),
                "terminal": is_terminal(Some(&view)),
                "rebuilt": rebuilt.map(|intent| intent.to_js().to_serde()),
            })
        });
        assert_eq!(&found.unwrap_or(Value::Null), expected, "{body}");
    }
}

#[test]
fn keeps_intents_as_the_reference() {
    let source = "0F8FAD5B-d9cb-469f-a165-70867728950e";
    let update = json!({ "schema": 1, "source_id": source, "reason": "update", "strategy": "dmg",
        "transaction_id": "tx-1", "target_version": "2.0.0" });
    let quit = json!({ "schema": 1, "source_id": source, "reason": "quit" });
    let change = |path: &str, value: Value| with(update.clone(), path, value);
    let without = |key: &str| {
        let mut value = update.clone();
        value.as_object_mut().unwrap().remove(key);
        value
    };
    let nsis = change("strategy", json!("nsis"));
    let mut values = vec![
        update.clone(),
        quit.clone(),
        nsis.clone(),
        change("strategy", json!("appimage")),
        with(nsis.clone(), "recovery_version", json!("1.9.0")),
        change("recovery_version", json!("1.9.0")),
        change("stop_id", json!("s-1")),
        change("stop_id", json!("a b")),
        change("stop_id", Value::Null),
        change("cooldown_until", json!("2026-01-01T00:00:00Z")),
        change("cooldown_until", json!("soon")),
        change("cooldown_until", Value::Null),
        change("schema", json!(2)),
        change("schema", json!("1")),
        change("source_id", json!("nope")),
        change("source_id", json!(format!("{source}0"))),
        change("reason", json!("other")),
        change("strategy", json!("msi")),
        change("strategy", Value::Null),
        change("transaction_id", json!("x".repeat(101))),
        change("transaction_id", json!("x".repeat(100))),
        change("transaction_id", json!("")),
        change("target_version", json!(2)),
        change("extra", json!(1)),
        without("transaction_id"),
        without("target_version"),
        without("strategy"),
        without("schema"),
        with(quit.clone(), "strategy", json!("dmg")),
        with(quit.clone(), "stop_id", json!("s")),
        with(quit.clone(), "transaction_id", json!("t")),
        with(quit.clone(), "target_version", json!("2")),
        with(
            quit.clone(),
            "cooldown_until",
            json!("2026-01-01T00:00:00Z"),
        ),
        with(quit.clone(), "recovery_version", json!("2")),
        json!(null),
        json!([]),
        json!("x"),
    ];
    values.push(with(nsis, "recovery_version", json!("a b")));
    let versions = ["2.0.0", "1.9.0"];
    let journals = ["tx-1", "tx-2", ""];
    let now = 1_767_000_000_000_i64;
    let outcomes = [
        None,
        Some(json!(null)),
        Some(json!("2026-06-01T00:00:00Z")),
        Some(json!("2020-01-01T00:00:00Z")),
        Some(json!("nope")),
    ];
    let expected = reference(
        &json!({ "mode": "intents", "values": values, "versions": versions,
        "journals": journals, "outcomes": outcomes, "now": now }),
    );
    let written = |intent: &StopIntent| intent.to_js().to_serde();
    assert_eq!(expected["parsed"].as_array().unwrap().len(), values.len());
    for (value, expected) in values.iter().zip(expected["parsed"].as_array().unwrap()) {
        let found = StopIntent::parse(&JsValue::from(value)).map(|intent| {
            json!({
                "intent": written(&intent),
                "cooldown": intent.cooldown_until_ms(),
                "opens": versions.map(|version| intent.opens_core(version)),
                "startup": versions.iter().flat_map(|version| journals.map(|journal| {
                    stop_intent::startup_transaction(Some(&intent), journal, version)
                })).collect::<Vec<_>>(),
                "failed": versions.map(|version| written(&intent.clone().with_installer_failure(version))),
            })
        });
        assert_eq!(&found.unwrap_or(Value::Null), expected, "{value}");
    }
    let none = journals.map(|journal| stop_intent::startup_transaction(None, journal, "2.0.0"));
    assert_eq!(json!(none), expected["without"]);
    let waits = outcomes.map(|retry| {
        let outcome = match retry {
            None => Outcome::Cancelled(None),
            Some(retry) => {
                let mut body = view("postponed");
                body["retry_not_before"] = retry;
                Outcome::Postponed(parse_view(&JsValue::from(&body)).unwrap())
            }
        };
        stop_intent::cooldown_after(&outcome, now)
    });
    assert_eq!(json!(waits), expected["cooldowns"]);
}

struct Memory {
    stored: Mutex<Option<StopIntent>>,
    failures: AtomicU32,
    lost: AtomicU32,
}

impl stop_intent::Store for Memory {
    fn read(&self) -> Option<StopIntent> {
        self.stored.lock().unwrap().clone()
    }

    fn write(&self, intent: &StopIntent) -> Result<(), String> {
        let take = |left: &AtomicU32| {
            left.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        };
        if take(&self.failures) {
            return Err("disco lleno".to_owned());
        }
        if !take(&self.lost) {
            *self.stored.lock().unwrap() = Some(intent.clone());
        }
        Ok(())
    }

    fn clear(&self) -> Result<(), String> {
        *self.stored.lock().unwrap() = None;
        Ok(())
    }
}

fn memory(stored: &Value) -> Memory {
    Memory {
        stored: Mutex::new(StopIntent::parse(&JsValue::from(stored))),
        failures: AtomicU32::new(0),
        lost: AtomicU32::new(0),
    }
}

#[tokio::test]
async fn changes_the_stored_intent_as_the_reference() {
    let nsis = json!({ "schema": 1, "source_id": "0f8fad5b-d9cb-469f-a165-70867728950e",
        "reason": "update", "strategy": "nsis", "transaction_id": "tx-1",
        "target_version": "2.0.0" });
    let mut dmg = nsis.clone();
    dmg["strategy"] = json!("dmg");
    let mark = |stored: &Value, transaction: &str| json!({ "op": "mark", "stored": stored, "transaction": transaction });
    let clear = |stored: &Value, admitted: Value| json!({ "op": "clear", "stored": stored, "admitted": admitted });
    let other_source = with(
        nsis.clone(),
        "source_id",
        json!("1f8fad5b-d9cb-469f-a165-70867728950e"),
    );
    let cases = [
        mark(&nsis, "tx-1"),
        mark(&nsis, "tx-2"),
        mark(&dmg, "tx-1"),
        mark(&Value::Null, "tx-1"),
        with(mark(&nsis, "tx-1"), "failures", json!(2)),
        with(mark(&nsis, "tx-1"), "failures", json!(3)),
        with(mark(&nsis, "tx-1"), "lost", json!(2)),
        with(mark(&nsis, "tx-1"), "lost", json!(3)),
        clear(&nsis, nsis.clone()),
        clear(&nsis, other_source),
        clear(&nsis, with(nsis.clone(), "transaction_id", json!("tx-2"))),
        clear(&Value::Null, nsis.clone()),
        json!({ "op": "before", "stored": nsis, "transaction": "tx-1" }),
        json!({ "op": "before", "stored": nsis, "transaction": "tx-1", "invalid": true }),
        json!({ "op": "before", "stored": nsis, "transaction": "tx-2" }),
    ];
    let expected = reference(&json!({ "mode": "store", "cases": cases }));
    let expected = expected.as_array().unwrap();
    assert_eq!(expected.len(), cases.len());
    for (scenario, expected) in cases.iter().zip(expected) {
        let store = memory(&scenario["stored"]);
        let count = |name: &str| u32::try_from(scenario[name].as_u64().unwrap_or(0)).unwrap();
        store.failures.store(count("failures"), Ordering::Relaxed);
        store.lost.store(count("lost"), Ordering::Relaxed);
        let logs = Mutex::new(Vec::new());
        let log = |line: &str| logs.lock().unwrap().push(line.to_owned());
        let transaction = scenario["transaction"].as_str().unwrap_or_default();
        let result = match scenario["op"].as_str().unwrap() {
            "mark" => json!(stop_intent::mark_installer_recovery(
                &store,
                transaction,
                "1.9.0",
                &log
            )),
            "clear" => {
                let admitted = StopIntent::parse(&JsValue::from(&scenario["admitted"])).unwrap();
                json!(stop_intent::clear_if_same(&store, &admitted).unwrap())
            }
            _ => {
                let invalid = scenario["invalid"] == json!(true);
                let revalidate = Box::pin(async move {
                    if invalid {
                        Err("instalador cambiado".to_owned())
                    } else {
                        Ok(())
                    }
                });
                let done =
                    stop_intent::nsis_before_commit(revalidate, &store, transaction, "1.9.0", &log)
                        .await;
                json!(done.err())
            }
        };
        let stored = store.stored.lock().unwrap().clone();
        let found = json!({
            "result": result,
            "stored": stored.map(|intent| intent.to_js().to_serde()),
            "logs": *logs.lock().unwrap(),
        });
        assert_eq!(&found, expected, "{scenario}");
    }
}

#[test]
fn a_new_attempt_is_stored_before_its_stop() {
    let store = memory(&Value::Null);
    let wanted = stop_intent::Wanted {
        reason: Reason::Update,
        strategy: Some(stop_intent::Strategy::Dmg),
        transaction_id: Some("tx-1"),
        target_version: Some("2.0.0"),
    };
    let first = stop_intent::attempt(&store, wanted).unwrap();
    assert_eq!(StopIntent::parse(&first.to_js()), Some(first.clone()));
    assert_eq!(stop_intent::Store::read(&store), Some(first.clone()));
    assert_eq!(stop_intent::attempt(&store, wanted).unwrap(), first);
    let mut cooling = first.clone();
    cooling.cooldown_until = Some("2030-01-01T00:00:00Z".to_owned());
    stop_intent::Store::write(&store, &cooling).unwrap();
    let after = stop_intent::attempt(&store, wanted).unwrap();
    assert_ne!(after.source_id, first.source_id);
    for other in [
        stop_intent::Wanted {
            reason: Reason::Quit,
            ..wanted
        },
        stop_intent::Wanted {
            strategy: None,
            ..wanted
        },
        stop_intent::Wanted {
            transaction_id: Some("tx-2"),
            ..wanted
        },
        stop_intent::Wanted {
            target_version: Some("3.0.0"),
            ..wanted
        },
    ] {
        assert!(!other.continues(&after));
    }
    assert!(wanted.continues(&after));
}
