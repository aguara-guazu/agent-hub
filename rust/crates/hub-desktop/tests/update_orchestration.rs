//! The update orchestration against `main.ts` of 1.0.3, scenario by scenario: the same journal,
//! state and core answers on both sides, then the calls, the effects on the app, the log, the
//! reports and the files are compared. Needs `node` and `desktop/dist`.

#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used)]

mod common;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::{Scratch, repository};
use hub_contracts::Secret;
use hub_desktop::command::{self, Failed, Runner, Spawner};
use hub_desktop::hub_stop::{self, CoreProcess, Limits, Quitting, Release, StopRun};
use hub_desktop::session::{Answered, Call, Core};
use hub_desktop::stop_intent;
use hub_desktop::update::apply::{Application, Setup, Shell};
use hub_desktop::update::bookkeeping::Timing;
use hub_desktop::update::contract::{Identity, Phase, TrustAuth};
use hub_desktop::update::hint;
use hub_desktop::update::journal;
use hub_desktop::update::lease::{self, DrainClient, DrainPorts};
use hub_desktop::update::silent::Applied;
use hub_desktop::update::store::Store;
use hub_desktop::update::text::Language;
use hub_desktop::update::updater::{AutoUpdater, Downloaded, Options, Platform, Stage, Strategy};
use hub_desktop::update::watchdog::{record_launch, same_process};
use hub_desktop::{BoxFuture, Log, process_identity};
use hub_gateway::platform::{Signal, kill_tree};
use serde_json::{Value, json};

const VERSION: &str = "2.0.0";
const PREVIOUS: &str = "1.9.0";
const NEXT: &str = "2.1.0";
const TX: &str = "lq3x9-0a1b2c3d";
const KEPT: &str = "lq000-1a1a1a1a";
const SOURCE: &str = "11111111-1111-4111-8111-111111111111";

#[derive(Default)]
struct Trace {
    calls: Mutex<Vec<Value>>,
    effects: Mutex<Vec<String>>,
    logs: Mutex<Vec<String>>,
    reports: Mutex<Vec<String>>,
    /// The app ended: the process would be gone, so nothing that follows is recorded.
    exited: AtomicBool,
}

impl Trace {
    fn record<T>(&self, list: &Mutex<Vec<T>>, entry: T) {
        if !self.exited.load(Ordering::Relaxed) {
            list.lock().unwrap().push(entry);
        }
    }
}

struct Fake {
    trace: Arc<Trace>,
    routes: Mutex<BTreeMap<String, VecDeque<Value>>>,
    running: AtomicBool,
    gone: AtomicBool,
    recording: bool,
    quitting: bool,
    application: OnceLock<Arc<Application>>,
}

impl Fake {
    fn effect(&self, name: &str) {
        self.trace.record(&self.trace.effects, name.to_owned());
    }

    fn snapshot(&self) {
        let Some(application) = self.application.get() else {
            return;
        };
        if self.trace.exited.load(Ordering::Relaxed) {
            return;
        }
        let found = serde_json::to_string(&application.report()).unwrap();
        let mut reports = self.trace.reports.lock().unwrap();
        if reports.last() != Some(&found) {
            reports.push(found);
        }
    }

    async fn answer(
        &self,
        method: &str,
        path: &str,
        body: Option<String>,
    ) -> Result<Answered, String> {
        tokio::task::yield_now().await;
        self.trace
            .record(&self.trace.calls, json!([method, path, body]));
        self.snapshot();
        let step = {
            let mut routes = self.routes.lock().unwrap();
            match routes.get_mut(path.split('?').next().unwrap()) {
                Some(queue) if queue.len() > 1 => queue.pop_front().unwrap(),
                Some(queue) => queue[0].clone(),
                None => json!({ "error": "sin guion" }),
            }
        };
        if step["stops"] == json!(true) {
            self.running.store(false, Ordering::Relaxed);
        }
        if step["gone"] == json!(true) {
            self.gone.store(true, Ordering::Relaxed);
        }
        if let Some(wait) = step["wait"].as_u64() {
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
        if let Some(error) = step["error"].as_str() {
            return Err(error.to_owned());
        }
        Ok(Answered {
            status: u16::try_from(step["status"].as_u64().unwrap_or(200)).unwrap(),
            body: step["raw"]
                .as_str()
                .map_or_else(|| step["body"].to_string(), str::to_owned),
        })
    }
}

impl Core for Fake {
    fn call(&self, call: Call) -> BoxFuture<'_, Result<Answered, String>> {
        Box::pin(async move {
            self.answer(call.method.as_str(), &call.path, call.body)
                .await
        })
    }
}

impl DrainPorts for Fake {
    fn call(&self, request: lease::Request) -> BoxFuture<'_, Result<hint::Answer, String>> {
        Box::pin(async move {
            let found = self
                .answer(request.method, request.path, request.body)
                .await?;
            Ok(hint::Answer {
                status: found.status,
                body: found.body,
            })
        })
    }

    fn core(&self) -> (Option<u32>, bool) {
        (Some(42), self.running.load(Ordering::Relaxed))
    }

    fn start_time(&self, pid: u32) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            if self.gone.load(Ordering::Relaxed) {
                None
            } else if pid == 42 {
                Some("start-1".to_owned())
            } else {
                process_identity::start_time(&command::System, pid).await
            }
        })
    }
}

impl CoreProcess for Fake {
    fn pid(&self) -> Option<u32> {
        Some(42)
    }

    fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn identity(&self, _: u32) -> BoxFuture<'_, process_identity::Identity> {
        Box::pin(async move {
            if self.gone.load(Ordering::Relaxed) {
                process_identity::Identity::Gone
            } else {
                process_identity::Identity::Alive("start-1".to_owned())
            }
        })
    }

    fn hold(&self) -> Release {
        self.effect("hold");
        let trace = self.trace.clone();
        Box::new(move || trace.record(&trace.effects, "release".to_owned()))
    }
}

impl Shell for Fake {
    fn recording(&self) -> bool {
        self.recording
    }

    fn quitting(&self) -> bool {
        self.quitting
    }

    fn stop_checks(&self) {
        self.effect("stop_checks");
    }

    fn stop_daemon(&self) -> BoxFuture<'_, ()> {
        self.effect("stop_daemon");
        Box::pin(async {})
    }

    fn daemon_running(&self) -> bool {
        true
    }

    fn session_ready(&self) -> bool {
        true
    }

    fn exit(&self) {
        self.effect("exit");
        self.snapshot();
        self.trace.exited.store(true, Ordering::Relaxed);
    }

    fn quit_to_install(&self, _: Downloaded) -> BoxFuture<'_, ()> {
        self.effect("quit_to_install");
        Box::pin(async {})
    }
}

struct Tools {
    bridges: Value,
}

impl Runner for Tools {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: Vec<OsString>,
    ) -> BoxFuture<'a, Result<String, Failed>> {
        Box::pin(async move {
            if command.ends_with("powershell.exe") {
                return match self.bridges.as_u64() {
                    Some(count) => {
                        Ok(serde_json::to_string(&(1..=count).collect::<Vec<_>>()).unwrap())
                    }
                    None => Ok("sin respuesta".to_owned()),
                };
            }
            command::System.run(command, args).await
        })
    }
}

impl Spawner for Tools {
    fn spawn(&self, _: &Path, _: &[&str]) -> Result<(), String> {
        Ok(())
    }
}

/// One side of a scenario: a synthetic installation with its state folder.
struct Side {
    root: Scratch,
    state_dir: PathBuf,
    installed: PathBuf,
    incoming: PathBuf,
    artifact: PathBuf,
}

fn bundle(path: &Path, version: &str) {
    fs::create_dir_all(path.join("Contents/MacOS")).unwrap();
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"#
    );
    fs::write(path.join("Contents/Info.plist"), plist).unwrap();
}

impl Side {
    fn new() -> Self {
        let root = Scratch::new();
        let state_dir = root.0.join("state");
        fs::create_dir_all(state_dir.join("update")).unwrap();
        let installed = root.0.join("apps/Hub.app");
        bundle(&installed, VERSION);
        let incoming = root.0.join(format!("apps/Hub.app.incoming-{TX}"));
        // What the updater takes for an installation of NSIS.
        fs::write(
            installed.join("Contents/MacOS/Uninstall Agent Hub.exe"),
            b"",
        )
        .unwrap();
        let artifact = root.0.join("installer.bin");
        fs::write(&artifact, b"installer").unwrap();
        Self {
            root,
            state_dir,
            installed,
            incoming,
            artifact,
        }
    }

    fn executable(&self) -> String {
        self.installed
            .join("Contents/MacOS/Agent Hub")
            .to_str()
            .unwrap()
            .to_owned()
    }

    fn state(&self) -> &str {
        self.state_dir.to_str().unwrap()
    }

    /// Writes a file of `update/`, with the folder of this side in place of `<root>`.
    fn write(&self, name: &str, value: &Value) {
        let text = value
            .to_string()
            .replace("<root>", self.root.0.to_str().unwrap());
        fs::write(self.state_dir.join("update").join(name), text).unwrap();
    }

    fn runtime_copy(&self) {
        bundle(
            &self
                .state_dir
                .join("runtime/versions")
                .join(VERSION)
                .join("Hub.app"),
            VERSION,
        );
        std::os::unix::fs::symlink(
            self.state_dir.join("runtime/versions").join(VERSION),
            self.state_dir.join("runtime/current"),
        )
        .unwrap();
    }

    /// Every file of `update/` and of the folder of the app, without what changes per run.
    fn files(&self) -> BTreeMap<String, String> {
        let mut found = BTreeMap::new();
        for folder in ["state/update", "apps"] {
            for entry in fs::read_dir(self.root.0.join(folder)).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let text = if entry.path().is_dir() {
                    "<dir>".to_owned()
                } else {
                    self.normal(&fs::read_to_string(entry.path()).unwrap_or_default())
                };
                found.insert(format!("{folder}/{name}"), text);
            }
        }
        found
    }

    /// Ids, times and the folder of this side out of a text; JSON with its keys in order.
    fn normal(&self, text: &str) -> String {
        let text = text.replace(self.root.0.to_str().unwrap(), "<root>");
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => normal_value(value).to_string(),
            Err(_) => normal_times(&text),
        }
    }
}

fn normal_times(text: &str) -> String {
    let mut found = String::new();
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        let iso = rest.len() >= 24
            && rest[..24]
                .iter()
                .zip(b"0000-00-00T00:00:00.000Z")
                .all(|(byte, shape)| {
                    if *shape == b'0' {
                        byte.is_ascii_digit()
                    } else {
                        byte == shape
                    }
                });
        if iso {
            found.push_str("<time>");
            at += 24;
        } else {
            let next = text[at..].chars().next().unwrap();
            found.push(next);
            at += next.len_utf8();
        }
    }
    found
}

fn normal_value(value: Value) -> Value {
    match value {
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| {
                    let value = match key.as_str() {
                        "source_id" if value.as_str().is_some_and(|id| id != SOURCE) => {
                            json!("<uuid>")
                        }
                        // One made in this run; the given ones are compared as they are.
                        "transaction_id"
                            if value.as_str().is_some_and(|id| id != TX && id != KEPT) =>
                        {
                            json!("<new>")
                        }
                        _ => normal_value(value),
                    };
                    (key, value)
                })
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        Value::Array(entries) => Value::Array(entries.into_iter().map(normal_value).collect()),
        Value::String(text) => match serde_json::from_str::<Value>(&text) {
            Ok(inner @ Value::Object(_)) => json!(normal_value(inner).to_string()),
            _ => json!(normal_times(&text)),
        },
        other => other,
    }
}

struct Scenario {
    name: &'static str,
    flow: &'static str,
    strategy: Strategy,
    routes: Value,
    recording: bool,
    quitting: bool,
    bridges: Value,
    publisher_keys: bool,
    /// Whether a confirmed start removes what 1.0.x left.
    drop_legacy: bool,
    /// Whether the updater of the port looks for updates at all.
    updater: bool,
    /// The installer on disk is not the one that was downloaded.
    tampered: bool,
    /// Between two looks for a rollback; 1.0.3 looks every two seconds.
    observe: u64,
    /// Writes what the side starts with.
    seed: fn(&Side, &Identity),
}

impl Scenario {
    fn new(name: &'static str, flow: &'static str) -> Self {
        Self {
            name,
            flow,
            strategy: Strategy::AppImage,
            routes: json!({}),
            recording: false,
            quitting: false,
            bridges: json!(0),
            publisher_keys: false,
            drop_legacy: false,
            updater: true,
            tampered: false,
            observe: 2000,
            seed: |_, _| {},
        }
    }
}

fn update_of(side: &Side, scenario: &Scenario) -> Downloaded {
    let strategy = scenario.strategy;
    let dmg = strategy == Strategy::Dmg;
    Downloaded {
        version: NEXT.to_owned(),
        path: if dmg {
            side.incoming.clone()
        } else {
            side.artifact.clone()
        },
        strategy,
        sha256: if scenario.tampered {
            "1".repeat(64)
        } else {
            journal::sha256_file(&side.artifact).unwrap()
        },
        size: 9,
        trust: TrustAuth::IntegrityOnly,
        next_trust: None,
        stage: dmg.then(|| Stage {
            id: TX.to_owned(),
            path: side.incoming.clone(),
        }),
    }
}

fn strategy_name(strategy: Strategy) -> &'static str {
    match strategy {
        Strategy::Dmg => "dmg",
        Strategy::Nsis => "nsis",
        Strategy::AppImage => "appimage",
        Strategy::Notify => "notify",
    }
}

fn reference(scenario: &Scenario, side: &Side) -> Value {
    let update = update_of(side, scenario);
    let mut update_js = json!({
        "version": update.version,
        "path": update.path,
        "strategy": strategy_name(update.strategy),
        "sha256": update.sha256,
        "size": update.size,
        "trust": "integrity_only",
    });
    if let Some(stage) = &update.stage {
        update_js["stage"] = json!({ "id": stage.id, "path": stage.path });
    }
    let input = json!({
        "flow": scenario.flow,
        "stateDir": side.state(),
        "executable": side.executable(),
        "version": VERSION,
        "pid": std::process::id(),
        "baseUrl": "http://hub.test",
        "routes": scenario.routes,
        "recording": scenario.recording,
        "quitting": scenario.quitting,
        "bridges": scenario.bridges,
        "publisherKeys": scenario.publisher_keys,
        "update": update_js,
        "observe": scenario.observe,
    });
    let mut child = Process::new("node")
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/orchestration-reference.mjs"),
        )
        .env("REPOSITORY", repository())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}: the reference failed",
        scenario.name
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// The close of the person, which these scenarios never start.
struct NotClosing;

impl Quitting for NotClosing {
    fn active_update(&self) -> Option<Arc<StopRun>> {
        None
    }

    fn start_quit(&self) -> Result<Arc<StopRun>, String> {
        Err("sin cierre".to_owned())
    }

    fn forced(&self) -> bool {
        false
    }

    fn core_running(&self) -> bool {
        true
    }

    fn clear_intent(&self) -> Result<(), String> {
        Ok(())
    }
}

async fn port(scenario: &Scenario, side: &Side) -> Value {
    let trace = Arc::new(Trace::default());
    let routes = scenario.routes.as_object().unwrap();
    let fake = Arc::new(Fake {
        trace: trace.clone(),
        routes: Mutex::new(
            routes
                .iter()
                .map(|(path, steps)| {
                    (
                        path.clone(),
                        steps.as_array().unwrap().iter().cloned().collect(),
                    )
                })
                .collect(),
        ),
        running: AtomicBool::new(true),
        gone: AtomicBool::new(false),
        recording: scenario.recording,
        quitting: scenario.quitting,
        application: OnceLock::new(),
    });
    let written = trace.clone();
    let log: Log = Arc::new(move |line: &str| written.record(&written.logs, line.to_owned()));
    let store = Arc::new(Store::new(&side.state_dir));
    let tools = Arc::new(Tools {
        bridges: scenario.bridges.clone(),
    });
    let platform = match scenario.strategy {
        Strategy::Nsis => Platform::Windows,
        Strategy::AppImage => Platform::Linux,
        _ => Platform::Macos,
    };
    let updater = Arc::new(AutoUpdater::new(Options {
        current_version: VERSION.to_owned(),
        platform,
        arch: "arm64".to_owned(),
        executable: side.executable(),
        appimage: (platform == Platform::Linux).then(|| side.artifact.to_str().unwrap().to_owned()),
        no_auto_update: false,
        system_root: None,
        bundle_id: "io.craftech.agenthub".to_owned(),
        enabled: scenario.updater,
        repo: None,
        api_base: Some("http://127.0.0.1:9".to_owned()),
        temporary: side.root.0.join("tmp"),
        min_asset_bytes: 1,
        download_timeout: Duration::from_secs(1),
        idle_timeout: Duration::from_secs(1),
        swap_helper: side.root.0.join("agenthub-swap"),
        trust: None,
        gate: Some(store.clone()),
        runner: tools.clone(),
        spawner: tools.clone(),
        alive: Arc::new(|_| true),
        new_id: Arc::new(|| TX.to_owned()),
        language: Arc::new(|| Language::Es),
        on_progress: Arc::new(|_| {}),
        log: log.clone(),
    }));
    let secret = Secret::new("drain-secret");
    let application = Application::new(Setup {
        state_dir: side.state().to_owned(),
        executable: side.executable(),
        version: VERSION.to_owned(),
        log_file: side.state_dir.join("logs/core.log"),
        language: Arc::new(|| Language::Es),
        store: store.clone(),
        updater,
        stops: Arc::new(hub_stop::Client::new(
            fake.clone(),
            Secret::new("drain-secret"),
            log.clone(),
        )),
        limits: Limits {
            poll: Duration::from_millis(1),
            exit_wait: Duration::from_millis(300),
            ..Limits::default()
        },
        drain: Arc::new(DrainClient::new(fake.clone(), secret, log.clone())),
        core: fake.clone(),
        runner: tools,
        shell: fake.clone(),
        base_url: "http://127.0.0.1:9".to_owned(),
        calls: fake.clone(),
        drain_secret: Secret::new("drain-secret"),
        publisher_keys: scenario.publisher_keys,
        drop_legacy: scenario.drop_legacy,
        timing: Timing {
            poll: Duration::from_millis(10),
            stable: Duration::from_millis(30),
            announce: Duration::from_millis(60),
            give_up: Duration::from_millis(1500),
            observe: Duration::from_millis(scenario.observe),
        },
        log,
    });
    assert!(fake.application.set(application.clone()).is_ok());

    let mut result = Value::Null;
    let mut error = Value::Null;
    let failed = |found: hub_desktop::Error| json!(found.to_string());
    match scenario.flow {
        "apply" => {
            let mut update = update_of(side, scenario);
            match application.apply_update(&mut update).await {
                Ok(Applied::Done) => result = json!(true),
                Ok(Applied::Waiting) => result = json!(false),
                Ok(Applied::Bridges) => result = json!("mcp_bridges"),
                Err(found) => error = failed(found),
            }
        }
        "watch" => application.watch_again().await,
        "check" => match application.check().await {
            Ok(status) => {
                assert_eq!(status, hub_desktop::update::updater::Status::Disabled);
                result = json!("disabled");
            }
            Err(found) => error = failed(found),
        },
        "disable" => {
            store.set_enabled(false).unwrap();
            if let Err(found) = application.cancel_update_stops().await {
                error = failed(found);
            }
        }
        "reconcile" => {
            let intent = stop_intent::Store::read(store.as_ref());
            if let Err(found) = application
                .reconcile_inherited_intent(intent.as_ref(), &NotClosing)
                .await
            {
                error = failed(found);
            }
        }
        flow => {
            assert_eq!(flow, "bookkeeping");
            application.start_update_bookkeeping().await;
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
    }
    // The other copies of the bundle are removed without being waited for.
    tokio::time::sleep(Duration::from_millis(300)).await;
    fake.snapshot();
    let calls = trace.calls.lock().unwrap().clone();
    json!({
        "calls": calls,
        "effects": *trace.effects.lock().unwrap(),
        "logs": *trace.logs.lock().unwrap(),
        "reports": *trace.reports.lock().unwrap(),
        "result": result,
        "error": error,
    })
}

/// What both sides have to agree on. The observations of a start poll a number of times that
/// depends on the clock, so what they call, note and report counts once.
fn outcome(scenario: &Scenario, side: &Side, mut found: Value) -> Value {
    let calls: Vec<String> = found["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| side.normal(&call.to_string()))
        .collect();
    let polled = scenario.flow == "bookkeeping";
    let gathered = |found: Vec<String>| {
        if polled {
            json!(found.into_iter().collect::<BTreeSet<_>>())
        } else {
            json!(found)
        }
    };
    let calls = gathered(calls);
    let lines = |found: &Value| -> Vec<String> {
        found
            .as_array()
            .unwrap()
            .iter()
            .map(|line| side.normal(line.as_str().unwrap()))
            .collect()
    };
    found["logs"] = gathered(lines(&found["logs"]));
    found["reports"] = gathered(lines(&found["reports"]));
    found["calls"] = calls;
    found["files"] = json!(side.files());
    // The collection of runtimes is the one of `gateway_runtime`, which has its own tests.
    found["effects"]
        .as_array_mut()
        .unwrap()
        .retain(|effect| effect != "collect");
    found
}

async fn own_identity() -> Identity {
    let pid = std::process::id();
    Identity {
        pid,
        start: process_identity::start_time(&command::System, pid)
            .await
            .unwrap(),
    }
}

async fn compare(scenarios: Vec<Scenario>) {
    let me = own_identity().await;
    let mut differences = Vec::new();
    for scenario in scenarios {
        let (theirs, ours) = (Side::new(), Side::new());
        (scenario.seed)(&theirs, &me);
        (scenario.seed)(&ours, &me);
        let expected = outcome(&scenario, &theirs, reference(&scenario, &theirs));
        let found = outcome(&scenario, &ours, port(&scenario, &ours).await);
        for part in [
            "result", "error", "calls", "effects", "logs", "reports", "files",
        ] {
            if expected[part] != found[part] {
                differences.push(format!(
                    "{} · {part}\n  1.0.3: {}\n  port:  {}",
                    scenario.name, expected[part], found[part]
                ));
            }
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

const STOPS: &str = "/api/internal/hub-stop";
const DRAIN: &str = "/api/internal/hub-stop/drain";
const COMMIT: &str = "/api/internal/hub-stop/commit";
const CANCEL: &str = "/api/internal/hub-stop/cancel";

fn view(state: &str) -> Value {
    json!({ "stop_id": "stop-1", "source_id": SOURCE, "reason": "update", "state": state })
}

fn answer(state: &str) -> Value {
    json!({ "body": view(state) })
}

/// The stop that ends with the core gone.
fn committing() -> Value {
    json!({
        STOPS: [answer("ready")],
        DRAIN: [{ "body": {
            "lease": "lease-1", "generation": 3, "boot_id": "boot-1", "expires_in_ms": 600_000,
        } }],
        COMMIT: [{ "body": view("applied"), "gone": true }],
    })
}

fn stored_intent(side: &Side, extra: Value) {
    let mut intent = json!({
        "schema": 1, "source_id": SOURCE, "reason": "update", "strategy": "appimage",
        "transaction_id": TX, "target_version": NEXT,
    });
    for (key, value) in extra.as_object().unwrap() {
        intent[key] = value.clone();
    }
    side.write("stop-intent.json", &intent);
}

fn transaction(side: &Side, phase: &str, to: &str, app: &Identity, watchdog: Option<&Identity>) {
    let digest = "0".repeat(64);
    let identity = |found: &Identity| json!({ "pid": found.pid, "start": found.start });
    let from = if to == VERSION { PREVIOUS } else { VERSION };
    if from == PREVIOUS {
        bundle(
            &side
                .state_dir
                .join("runtime/versions")
                .join(from)
                .join("Hub.app"),
            from,
        );
    }
    let mut value = json!({
        "schema": 1,
        "transaction_id": TX,
        "phase": phase,
        "from": { "version": from, "digest": digest },
        "to": { "version": to, "digest": digest, "size": 9, "auth": "integrity_only" },
        "paths": {
            "installed": "<root>/apps/Hub.app",
            "incoming": format!("<root>/apps/Hub.app.incoming-{TX}"),
            "runtime_old": format!("<root>/state/runtime/versions/{from}/Hub.app"),
        },
        "old_app": identity(app),
        "new_app": null,
        "watchdog": null,
        "updated_at": "2026-01-01T00:00:00.000Z",
    });
    if let Some(watchdog) = watchdog {
        value["watchdog"] = identity(watchdog);
    }
    if matches!(phase, "launched" | "admitting" | "admitted") {
        value["new_app"] = identity(app);
    }
    side.write("transaction.json", &value);
}

#[tokio::test(flavor = "multi_thread")]
async fn gates_of_an_update_as_the_reference() {
    let mut scenarios = Vec::new();
    let mut quitting = Scenario::new("the app is closing", "apply");
    quitting.quitting = true;
    scenarios.push(quitting);
    let mut recording = Scenario::new("a recording", "apply");
    recording.recording = true;
    scenarios.push(recording);
    let mut bridges = Scenario::new("bridges alive", "apply");
    bridges.strategy = Strategy::Nsis;
    bridges.bridges = json!(2);
    scenarios.push(bridges);
    let mut unknown = Scenario::new("bridges unknown", "apply");
    unknown.strategy = Strategy::Nsis;
    unknown.bridges = json!("unknown");
    scenarios.push(unknown);
    let mut disabled = Scenario::new("turned off", "apply");
    disabled.seed = |side, _| {
        side.write(
            "state.json",
            &json!({
                "maxInstalled": VERSION, "blacklist": [], "enabled": false,
                "requireSignature": false, "trust": null,
            }),
        )
    };
    scenarios.push(disabled);
    let mut cooling = Scenario::new("cooling down", "apply");
    cooling.seed = |side, _| {
        stored_intent(
            side,
            json!({ "cooldown_until": "2999-01-01T00:00:00.000Z" }),
        );
    };
    scenarios.push(cooling);
    let mut runtime = Scenario::new("no runtime copy", "apply");
    runtime.strategy = Strategy::Dmg;
    scenarios.push(runtime);
    let mut in_flight = Scenario::new("another transaction in course", "apply");
    in_flight.strategy = Strategy::Dmg;
    in_flight.seed = |side, me| {
        side.runtime_copy();
        transaction(side, "swapped", "9.9.9", me, None);
        let journal = side.state_dir.join("update/transaction.json");
        let other = fs::read_to_string(&journal)
            .unwrap()
            .replace(TX, "aaaaa-00000000");
        fs::write(journal, other).unwrap();
    };
    scenarios.push(in_flight);
    let mut fresh = Scenario::new("staged, and the watchdog cannot be prepared", "apply");
    fresh.strategy = Strategy::Dmg;
    fresh.seed = |side, _| {
        side.runtime_copy();
        bundle(&side.incoming, NEXT);
        bundle(&side.root.0.join("apps/Hub.app.incoming-old"), "1.8.0");
    };
    scenarios.push(fresh);
    let mut corrupt = Scenario::new("state.json damaged", "check");
    corrupt.seed = |side, _| fs::write(side.state_dir.join("update/state.json"), "{").unwrap();
    scenarios.push(corrupt);
    let mut off = Scenario::new("check with updates off", "check");
    off.updater = false;
    scenarios.push(off);
    compare(scenarios).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stops_of_an_update_as_the_reference() {
    let mut scenarios = Vec::new();
    for (name, strategy) in [
        ("appimage committed", Strategy::AppImage),
        ("nsis committed", Strategy::Nsis),
    ] {
        let mut scenario = Scenario::new(name, "apply");
        scenario.strategy = strategy;
        scenario.routes = committing();
        scenarios.push(scenario);
    }
    let mut exchange = Scenario::new("dmg committed", "apply");
    exchange.strategy = Strategy::Dmg;
    exchange.routes = committing();
    exchange.seed = |side, me| {
        side.runtime_copy();
        bundle(&side.incoming, NEXT);
        transaction(side, "watchdog_ready", NEXT, me, Some(me));
    };
    scenarios.push(exchange);
    for (name, routes) in [
        (
            "postponed by the hub",
            json!({ STOPS: [answer("postponed")] }),
        ),
        ("cancelled", json!({ STOPS: [answer("cancelled")] })),
        ("refused", json!({ STOPS: [{ "status": 403, "body": {} }] })),
        (
            "the backup failed",
            json!({ STOPS: [{ "body": {
                "stop_id": "stop-1", "source_id": SOURCE, "reason": "update", "state": "postponed",
                "error": { "code": "backup_failed" },
            } }] }),
        ),
    ] {
        let mut scenario = Scenario::new(name, "apply");
        scenario.routes = routes;
        scenarios.push(scenario);
    }
    let mut reused = Scenario::new("the stored transaction goes on", "apply");
    reused.routes = committing();
    reused.seed = |side, _| stored_intent(side, json!({ "transaction_id": KEPT }));
    scenarios.push(reused);
    let mut changed = Scenario::new("the installer changed while waiting", "apply");
    changed.routes = committing();
    changed.tampered = true;
    scenarios.push(changed);
    compare(scenarios).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn leftovers_of_a_stop_as_the_reference() {
    let mut scenarios = Vec::new();
    for (name, routes) in [
        (
            "off: the core does not know the stop",
            json!({ ACTIVE: [{ "status": 404 }] }),
        ),
        (
            "off: the stop is cancelled",
            json!({
                ACTIVE: [answer("waiting")],
                CANCEL: [answer("cancelled")],
            }),
        ),
    ] {
        let mut scenario = Scenario::new(name, "disable");
        scenario.routes = routes;
        scenario.seed = |side, _| stored_intent(side, json!({}));
        scenarios.push(scenario);
    }
    for (name, routes) in [
        (
            "inherited: unknown to the core",
            json!({ ACTIVE: [{ "status": 404 }] }),
        ),
        (
            "inherited: still waiting",
            json!({ ACTIVE: [answer("waiting")] }),
        ),
        (
            "inherited: cancelled",
            json!({ ACTIVE: [answer("cancelled")] }),
        ),
    ] {
        let mut scenario = Scenario::new(name, "reconcile");
        scenario.routes = routes;
        scenario.seed = |side, _| stored_intent(side, json!({}));
        scenarios.push(scenario);
    }
    compare(scenarios).await;
}

const MODULES: &str = "/api/modules";
const ACTIVE: &str = "/api/internal/hub-stop/status";
const STATUS: &str = "/api/internal/update-drain/status";
const ADMIT: &str = "/api/internal/update-admit";

/// A core that is healthy and admits the transaction.
fn healthy() -> Value {
    json!({
        MODULES: [{ "body": { "agents": true, "mcp": false } }],
        STATUS: [{ "body": { "boot_id": "boot-1", "draining": true, "startup_transaction": TX } }],
        ADMIT: [{ "body": { "admitted": true } }],
        "/api/internal/update-hint/announce": [{ "body": {} }],
        ACTIVE: [{ "status": 404 }],
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn starts_as_the_reference() {
    let mut scenarios = Vec::new();
    let mut ordinary = Scenario::new("an ordinary start", "bookkeeping");
    ordinary.routes = healthy();
    ordinary.publisher_keys = true;
    scenarios.push(ordinary);
    let mut damaged = Scenario::new("an ordinary start with state.json damaged", "bookkeeping");
    damaged.routes = healthy();
    damaged.seed = |side, _| fs::write(side.state_dir.join("update/state.json"), "{").unwrap();
    scenarios.push(damaged);
    let mut installed = Scenario::new("the version just installed", "bookkeeping");
    installed.routes = healthy();
    installed.publisher_keys = true;
    installed.seed = |side, me| {
        side.runtime_copy();
        bundle(&side.incoming, PREVIOUS);
        transaction(side, "launched", VERSION, me, Some(me));
        stored_intent(
            side,
            json!({ "strategy": "dmg", "target_version": VERSION }),
        );
    };
    scenarios.push(installed);
    let mut refused = Scenario::new("the core does not admit it", "bookkeeping");
    refused.routes = healthy();
    refused.routes[ADMIT] = json!([{ "body": { "admitted": false } }]);
    refused.seed = installed_seed;
    scenarios.push(refused);
    let mut applied = Scenario::new("applied without an exchange", "bookkeeping");
    applied.routes = healthy();
    applied.seed = |side, _| stored_intent(side, json!({ "target_version": VERSION }));
    scenarios.push(applied);
    let mut unreadable = Scenario::new("the stored stop is damaged", "bookkeeping");
    unreadable.routes = healthy();
    unreadable.seed = |side, _| {
        fs::write(side.state_dir.join("update/stop-intent.json"), "{").unwrap();
    };
    scenarios.push(unreadable);
    compare(scenarios).await;
}

type Seed = fn(&Side, &Identity);

/// The core keeps applied the stop of a version that is not the one that runs, which 1.0.3 leaves
/// so: closed at every start, and without another update.
#[tokio::test(flavor = "multi_thread")]
async fn ends_the_stop_of_an_update_that_went_back() {
    fn told(side: &Side, _: &Identity) {
        stored_intent(side, json!({ "strategy": "dmg" }));
    }
    fn untold(_: &Side, _: &Identity) {}
    fn prepared(side: &Side, me: &Identity) {
        told(side, me);
        transaction(side, "watchdog_ready", NEXT, me, Some(me));
    }
    fn unreadable(side: &Side, me: &Identity) {
        told(side, me);
        unreadable_seed(side, me);
    }
    let waiting =
        json!({ "body": { "boot_id": "boot-1", "draining": true, "startup_transaction": TX } });
    let open =
        json!({ "body": { "boot_id": "boot-1", "draining": false, "startup_transaction": null } });
    let mut applied = view("applied");
    applied["target_version"] = json!(NEXT);
    applied["transaction_id"] = json!(TX);
    let me = own_identity().await;
    let seeds: [(&str, Seed, bool, bool); 5] = [
        ("its intent is kept", told, true, true),
        ("only the core knows it", untold, true, true),
        ("the exchange never began", prepared, true, true),
        ("nobody knows about the exchange", unreadable, true, false),
        ("the core is open", told, false, false),
    ];
    for (name, seed, waits, ends) in seeds {
        let mut scenario = Scenario::new(name, "bookkeeping");
        scenario.routes = healthy();
        scenario.routes[STATUS] = match waits {
            true => json!([waiting, waiting, open]),
            false => json!([open]),
        };
        scenario.routes[ACTIVE] = json!([{ "body": applied }]);
        let side = Side::new();
        seed(&side, &me);
        let intent = side.state_dir.join("update/stop-intent.json");
        let kept = intent.exists() && !ends;
        let found = port(&scenario, &side).await;
        let admitted = found["calls"].to_string().matches(ADMIT).count();
        assert_eq!(admitted, usize::from(ends), "{name}: {}", found["calls"]);
        assert_eq!(intent.exists(), kept, "{name}: {}", found["logs"]);
    }
}

fn installed_seed(side: &Side, me: &Identity) {
    side.runtime_copy();
    bundle(&side.incoming, PREVIOUS);
    transaction(side, "launched", VERSION, me, Some(me));
}

/// An installed version whose healthy mark cannot be written.
fn unmarkable_seed(side: &Side, me: &Identity) {
    installed_seed(side, me);
    fs::create_dir_all(side.state_dir.join(format!("update/healthy-{TX}.json"))).unwrap();
}

/// The routes of the drain of a rollback: the core leaves at the commit.
fn draining() -> Value {
    let mut routes = healthy();
    routes[MODULES] = json!([{ "error": "apagado" }]);
    routes["/api/internal/update-drain"] = json!([{ "body": {
        "lease": "lease-1", "generation": 3, "boot_id": "boot-1", "expires_in_ms": 600_000,
    } }]);
    routes["/api/internal/update-drain/confirm"] = json!([{ "body": { "remaining_ms": 600_000 } }]);
    routes["/api/internal/update-drain/commit"] = json!([{ "body": {}, "gone": true }]);
    routes["/api/internal/update-drain/pending/cancel"] = json!([{ "body": {} }]);
    routes
}

#[tokio::test(flavor = "multi_thread")]
async fn rollbacks_as_the_reference() {
    fn asked(side: &Side, me: &Identity) {
        side.runtime_copy();
        bundle(&side.incoming, PREVIOUS);
        transaction(side, "admitted", VERSION, me, Some(me));
        side.write(
            &format!("rollback-request-{TX}.json"),
            &json!({ "transaction_id": TX, "version": VERSION }),
        );
    }
    let mut scenarios = Vec::new();
    let mut drained = Scenario::new("the watchdog asks to go back", "bookkeeping");
    drained.routes = draining();
    drained.seed = asked;
    drained.observe = 10;
    scenarios.push(drained);
    let mut unwatched = Scenario::new("the watchdog is gone and cannot be replaced", "bookkeeping");
    unwatched.observe = 10;
    unwatched.routes = draining();
    unwatched.seed = |side, me| {
        asked(side, me);
        let gone = Identity {
            pid: me.pid,
            start: "Thu Jan  1 00:00:00 1970".to_owned(),
        };
        transaction(side, "admitted", VERSION, me, Some(&gone));
    };
    scenarios.push(unwatched);
    compare(scenarios).await;
}

/// A journal that is there and cannot be read.
fn unreadable_seed(side: &Side, _: &Identity) {
    fs::write(side.state_dir.join("update/transaction.json"), "{").unwrap();
}

/// A copy of the runtime of 1.0.x that `state.json` keeps as the previous one; gives its folder.
fn electron_runtime(side: &Side) -> PathBuf {
    if !side.state_dir.join("runtime/current").exists() {
        side.runtime_copy();
    }
    let folder = side.state_dir.join("runtime/versions/1.0.3");
    fs::create_dir_all(folder.join("Hub.app/Contents/Frameworks/Electron Framework.framework"))
        .unwrap();
    let found = fs::symlink_metadata(&folder).unwrap();
    let owner = json!({
        "dev": found.dev().to_string(),
        "ino": found.ino().to_string(),
        "version": "1.0.3",
    });
    fs::write(folder.join(".runtime-owner"), owner.to_string()).unwrap();
    fs::write(
        side.state_dir.join("runtime/state.json"),
        json!({ "current": VERSION, "previous": "1.0.3" }).to_string(),
    )
    .unwrap();
    folder
}

/// The cleanup of 1.0.x, which 1.0.3 has no part in.
#[tokio::test(flavor = "multi_thread")]
async fn drops_what_1_0_x_left_only_once_this_version_stays() {
    let me = own_identity().await;
    let ordinary: fn(&Side, &Identity) = |_, _| {};
    for (name, seed, refused, drop, kept) in [
        ("an ordinary start", ordinary, false, true, false),
        (
            "the version just installed",
            installed_seed as _,
            false,
            true,
            false,
        ),
        (
            "a build that is not the package",
            ordinary,
            false,
            false,
            true,
        ),
        (
            "a journal that cannot be read",
            unreadable_seed as _,
            false,
            true,
            true,
        ),
        (
            "a healthy mark that cannot be written",
            unmarkable_seed as _,
            false,
            true,
            true,
        ),
        (
            "a version that can still go back",
            installed_seed as _,
            true,
            true,
            true,
        ),
    ] {
        let mut scenario = Scenario::new(name, "bookkeeping");
        scenario.routes = healthy();
        if refused {
            scenario.routes[ADMIT] = json!([{ "body": { "admitted": false } }]);
        }
        scenario.drop_legacy = drop;
        let side = Side::new();
        seed(&side, &me);
        let cache = side.state_dir.join("GPUCache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(side.state_dir.join("Local State"), "{}").unwrap();
        fs::write(side.state_dir.join("interface-preferences.json"), "{}").unwrap();
        let cookies = side.state_dir.join("Cookies");
        fs::write(&cookies, "x").unwrap();
        let runtime = electron_runtime(&side);
        port(&scenario, &side).await;
        // The cleanup runs on its own: what is to go is waited for, not only slept for.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !kept
            && Instant::now() < deadline
            && (cache.exists() || cookies.exists() || runtime.exists())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(cache.exists(), kept, "{name}");
        assert_eq!(cookies.exists(), kept, "{name}");
        if name != "a healthy mark that cannot be written" {
            assert_eq!(runtime.exists(), kept, "{name}");
        }
    }
}

/// The watchdog of 1.0.x takes the version back when the app goes on before it is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn waits_for_the_watchdog_to_record_it() {
    let me = own_identity().await;
    let another = Identity {
        start: "another process".to_owned(),
        ..me.clone()
    };
    for (name, watchdog, waits) in [("alive", &me, true), ("gone", &another, false)] {
        let mut scenario = Scenario::new(name, "bookkeeping");
        scenario.routes = healthy();
        let side = Side::new();
        side.runtime_copy();
        bundle(&side.incoming, PREVIOUS);
        transaction(&side, "swapped", VERSION, &me, Some(watchdog));
        let update = side.state_dir.join("update");
        let phase = || {
            journal::read_transaction(&update)
                .found()
                .map(|it| it.phase)
        };
        let recorded = async {
            tokio::time::sleep(Duration::from_millis(900)).await;
            let before = phase();
            assert_eq!(before == Some(Phase::Swapped), waits, "{name}: {before:?}");
            if waits {
                record_launch(&update, TX, me.clone()).unwrap();
            }
        };
        let (found, ()) = tokio::join!(port(&scenario, &side), recorded);
        // Without a watchdog another one is prepared, which this side has no program for.
        assert_eq!(phase().is_none(), waits, "{name}: {}", found["logs"]);
    }
}

/// With what watched the exchange gone, a core that does not open would leave this version in place
/// for good. 1.0.3 looks for it only once the core answers.
#[tokio::test(flavor = "multi_thread")]
async fn is_watched_before_the_core_starts() {
    let me = own_identity().await;
    let gone = Identity {
        start: "Thu Jan  1 00:00:00 2026".to_owned(),
        ..me.clone()
    };
    for (phase, to, watchdog, is_replaced, is_recorded) in [
        ("swapped", VERSION, &gone, true, true),
        ("launched", VERSION, &gone, true, true),
        ("admitted", VERSION, &gone, true, true),
        ("ambiguous", VERSION, &gone, true, true),
        // It opened itself again with another port.
        ("launched", VERSION, &me, false, true),
        ("swapped", VERSION, &me, false, false),
        ("healthy", VERSION, &gone, false, false),
        // The person opened this version again before it was exchanged.
        ("swap_intent", NEXT, &gone, false, false),
    ] {
        let side = Side::new();
        bundle(&side.incoming, if to == VERSION { PREVIOUS } else { to });
        transaction(&side, phase, to, &gone, Some(watchdog));
        let runtime = side.state_dir.join("runtime/versions").join(PREVIOUS);
        for (folder, name, program) in [
            (
                side.installed.clone(),
                "agenthub-watchdog",
                env!("CARGO_BIN_EXE_agenthub-watchdog"),
            ),
            (
                runtime.join("Hub.app"),
                "agenthub-swap",
                env!("CARGO_BIN_EXE_agenthub-swap"),
            ),
        ] {
            let folder = folder.join("Contents/Resources/bin");
            fs::create_dir_all(&folder).unwrap();
            fs::copy(program, folder.join(name)).unwrap();
        }
        let journal = || journal::read_transaction(&side.state_dir.join("update")).found();
        let before = journal().unwrap();
        let found = port(&Scenario::new(phase, "watch"), &side).await;
        if to == NEXT {
            assert!(journal().is_none(), "{phase}: {}", found["logs"]);
            assert!(!side.incoming.exists(), "{phase}: {}", found["logs"]);
            continue;
        }
        let after = journal().unwrap();
        let name = format!("{phase}, to {to}: {}", found["logs"]);
        let new_app = if is_recorded {
            Some(&me)
        } else {
            before.new_app.as_ref()
        };
        assert_eq!(after.new_app.as_ref(), new_app, "{name}");
        if !is_replaced {
            assert_eq!(after.phase, before.phase, "{name}");
            assert_eq!(after.watchdog, before.watchdog, "{name}");
            continue;
        }
        let watchdog = after.watchdog.unwrap();
        let is_alive = same_process(&watchdog);
        if is_alive {
            kill_tree(watchdog.pid, Signal::Kill).unwrap();
        }
        assert!(is_alive, "{name}");
        assert_ne!(Some(&watchdog), before.watchdog.as_ref(), "{name}");
        assert!(
            matches!(after.phase, Phase::Launched | Phase::Admitted),
            "{name}"
        );
    }
}

#[tokio::test]
async fn an_app_that_goes_ahead_of_its_watchdog_did_start() {
    let me = own_identity().await;
    let another = Identity {
        pid: me.pid + 1,
        ..me.clone()
    };
    for (phase, app, expected) in [
        ("swapped", &another, Some(Phase::Launched)),
        ("launched", &another, Some(Phase::Launched)),
        ("admitting", &me, Some(Phase::Admitting)),
        ("admitted", &me, Some(Phase::Admitted)),
        ("admitting", &another, None),
        ("healthy", &me, None),
    ] {
        let side = Side::new();
        side.runtime_copy();
        transaction(&side, phase, VERSION, &me, None);
        let update = side.state_dir.join("update");
        let found = record_launch(&update, TX, app.clone()).ok();
        assert_eq!(found.as_ref().map(|it| it.phase), expected, "{phase}");
        if let Some(found) = found {
            assert_eq!(found.new_app.as_ref(), Some(app), "{phase}");
        }
        assert!(record_launch(&update, "another", app.clone()).is_err());
    }
}
