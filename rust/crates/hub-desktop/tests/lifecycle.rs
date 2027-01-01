//! The start and the close of the app against `main.ts` of 1.0.3. Each scenario runs on both sides
//! over the same simulated core and daemon, and the traces of what the app, the core and the daemon
//! did are compared.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;
#[path = "../../hub-memory/tests/common/stand_in.rs"]
mod stand_in;

use std::collections::VecDeque;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Scratch, over};
use hub_contracts::core::UpgradeStatus;
use hub_desktop::BoxFuture;
use hub_desktop::i18n::{Language, Texts};
use hub_desktop::lifecycle::{Desktop, Dialog, Launch, Modules, Surface};
use hub_desktop::paths::Paths;
use hub_desktop::session::Upgrading;
use serde_json::{Value, json};

const VERSION: &str = "1.1.0";

/// A signal reaches every app of the process: the test that sends one runs alone.
static SIGNALS: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

struct Trace {
    file: PathBuf,
    exited: AtomicBool,
    hung_since: Mutex<Option<Instant>>,
}

impl Trace {
    fn record(&self, entry: Value) {
        if self.exited.load(Ordering::Acquire) {
            return;
        }
        let mut line = vec![json!("app")];
        line.extend(entry.as_array().unwrap().iter().cloned());
        let mut file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.file)
            .unwrap();
        file.write_all(format!("{}\n", Value::Array(line)).as_bytes())
            .unwrap();
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.file).unwrap_or_default()
    }

    fn seen(&self, needle: &str) -> usize {
        let text = self.text();
        text.lines().filter(|line| line.contains(needle)).count()
    }
}

struct Shown(Arc<Trace>);

impl Upgrading for Shown {
    fn show(&mut self, status: UpgradeStatus) -> BoxFuture<'_, Result<(), String>> {
        self.0
            .record(json!(["upgrade show", status.revision, status.error]));
        Box::pin(async { Ok(()) })
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        self.0.record(json!(["upgrade close"]));
    }
}

struct Window {
    trace: Arc<Trace>,
    answers: Mutex<VecDeque<usize>>,
}

impl Surface for Window {
    fn show(&self) {
        self.trace.record(json!(["app", "show"]));
    }

    fn upgrading(&self) -> Box<dyn Upgrading> {
        self.trace.record(json!(["upgrade new"]));
        Box::new(Shown(self.trace.clone()))
    }

    fn ask(&self, dialog: Dialog) -> BoxFuture<'_, usize> {
        self.trace.record(json!([
            "dialog",
            dialog.title,
            dialog.message,
            dialog.detail,
            dialog.buttons,
            dialog.default,
            dialog.cancel
        ]));
        let answer = self.answers.lock().unwrap().pop_front();
        Box::pin(async move { answer.unwrap_or(dialog.cancel) })
    }

    fn error_box(&self, title: &str, message: &str) {
        self.trace.record(json!(["error_box", title, message]));
    }

    fn copy(&self, text: &str) {
        self.trace.record(json!(["copy", text]));
    }

    fn open_external(&self, url: &str) {
        self.trace.record(json!(["open_external", url]));
    }

    fn ready(&self, hidden: bool) {
        // The daemon writes its start on its own time.
        let until = Instant::now() + Duration::from_secs(10);
        while self.trace.seen(r#"["daemon","start"]"#) == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.trace.record(json!(["ready", hidden]));
    }

    fn refresh(&self) {}

    fn destroy_windows(&self) {
        self.trace.record(json!(["destroy_windows"]));
    }

    fn release_single_instance(&self) {
        self.trace.record(json!(["release_lock"]));
    }

    fn relaunch(&self, arguments: Option<Vec<String>>) {
        self.trace.record(json!(["relaunch", arguments]));
    }

    fn exit(&self, code: i32) {
        // To the nearest five seconds, which tells one deadline of a close from another.
        let hung = *self.trace.hung_since.lock().unwrap();
        if let Some(since) = hung {
            let seconds = (since.elapsed().as_millis() + 2_500) / 5_000 * 5;
            self.trace
                .record(json!(["took", u64::try_from(seconds).unwrap()]));
        }
        self.trace.record(json!(["exit", code]));
        self.trace.exited.store(true, Ordering::Release);
    }
}

struct Around {
    trace: Arc<Trace>,
    recording_hangs: bool,
}

impl Modules for Around {
    fn start(&self) {
        self.trace.record(json!(["modules start"]));
    }

    fn recording(&self) -> bool {
        false
    }

    fn stop_recording(&self) -> BoxFuture<'_, ()> {
        self.trace.record(json!(["stop_recording"]));
        if self.recording_hangs {
            *self.trace.hung_since.lock().unwrap() = Some(Instant::now());
            Box::pin(std::future::pending())
        } else {
            Box::pin(async {})
        }
    }

    fn close(&self) {
        self.trace.record(json!(["modules close"]));
    }
}

/// The folders of one side of a scenario.
struct Side {
    _scratch: Scratch,
    root: PathBuf,
    state: PathBuf,
    home: PathBuf,
    fake: PathBuf,
}

/// The folder of the socket of the single instance, which the app leaves in `/tmp`.
#[cfg(unix)]
fn socket_folder(state: &Path) -> Option<PathBuf> {
    let socket = fs::read_link(state.join("SingletonSocket")).ok()?;
    let folder = socket.parent()?;
    let name = folder.file_name()?.to_str()?;
    name.starts_with("agenthub-singleton-")
        .then(|| folder.to_owned())
}

#[cfg(unix)]
impl Drop for Side {
    fn drop(&mut self) {
        if let Some(folder) = socket_folder(&self.state) {
            let _ = fs::remove_dir_all(folder);
        }
    }
}

fn side(scenario: &Value) -> Side {
    let scratch = Scratch::new();
    let root = scratch.0.clone();
    let (state, home) = (root.join("state"), root.join("home"));
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&home).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-process.mjs");
    let fake = stand_in::runs(&root.join("fake"), &[source.to_str().unwrap()]);
    fs::write(state.join("scenario.json"), scenario["core"].to_string()).unwrap();
    if let Some(credentials) = scenario.get("credentials") {
        fs::write(state.join("credentials.json"), credentials.to_string()).unwrap();
    }
    if let Some(intent) = scenario.get("intent") {
        fs::create_dir_all(state.join("update")).unwrap();
        fs::write(state.join("update/stop-intent.json"), intent.to_string()).unwrap();
    }
    Side {
        _scratch: scratch,
        root,
        state,
        home,
        fake,
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn release() -> String {
    let output = std::process::Command::new("node")
        .args(["-p", "os.release()"])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn until(holds: impl Fn() -> bool, what: &str, trace: &Trace) {
    let limit = Instant::now() + Duration::from_secs(90);
    while !holds() {
        assert!(
            Instant::now() < limit,
            "nothing after {what}: {}",
            trace.text()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn run(scenario: &Value, side: &Side, port: u16) {
    let trace = Arc::new(Trace {
        file: side.state.join("trace"),
        exited: AtomicBool::new(false),
        hung_since: Mutex::default(),
    });
    let surface = Arc::new(Window {
        trace: trace.clone(),
        answers: Mutex::new(
            scenario["answers"]
                .as_array()
                .map(|answers| {
                    answers
                        .iter()
                        .map(|answer| usize::try_from(answer.as_u64().unwrap()).unwrap())
                        .collect()
                })
                .unwrap_or_default(),
        ),
    });
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    let launch = Launch {
        state_dir: side.state.clone(),
        home: side.home.clone(),
        account_home: side.home.clone(),
        executable: side.root.join("app/Agent Hub"),
        version: VERSION.to_owned(),
        packaged: false,
        arguments: strings(&scenario["args"]),
        variables: Arc::new(move |name| (name == "AGENTHUB_HUB_PORT").then(|| port.to_string())),
        paths: Paths {
            core_command: side.fake.clone(),
            daemon_command: side.fake.clone(),
            daemon_args: vec!["daemon".into()],
            console: side.root.join("console"),
            entry: side.root.join("entry.js"),
            icon: side.root.join("icon.png"),
            libraries: side.root.join("lib"),
        },
        trust: side.root.join("update-trust.json"),
        arch: arch.to_owned(),
        release: release(),
        started: 1.0,
    };
    let desktop = Desktop::new(launch, Arc::new(Texts::new(Language::Es)), surface).unwrap();
    let modules = Arc::new(Around {
        trace: trace.clone(),
        recording_hangs: scenario["recordingHangs"] == true,
    });
    let starting = desktop.clone();
    tokio::spawn(async move { starting.start(modules).await });
    for step in scenario["steps"].as_array().unwrap() {
        let value = &step[1];
        match step[0].as_str().unwrap() {
            "wait" => {
                let needle = value.as_str().unwrap();
                let count = usize::try_from(step[2].as_u64().unwrap_or(1)).unwrap();
                until(|| trace.seen(needle) >= count, needle, &trace).await;
            }
            "sleep" => tokio::time::sleep(Duration::from_millis(value.as_u64().unwrap())).await,
            "quit" => {
                let desktop = desktop.clone();
                tokio::spawn(async move { desktop.quit().await });
            }
            "force" => {
                let desktop = desktop.clone();
                tokio::spawn(async move { desktop.force_quit().await });
            }
            "cancel" => desktop.cancel_quit(),
            #[cfg(unix)]
            "second_start" => {
                let reply = second_start(&side.state, value);
                trace.record(json!(["second_start", reply]));
            }
            "restart" => {
                let restarted = desktop.restart_core().await;
                if matches!(restarted, Ok(Some(_))) {
                    trace.record(json!(["reload"]));
                }
                let failed = restarted.err();
                trace.record(json!(["restart", failed.map(|error| error.to_string())]));
            }
            #[cfg(unix)]
            "signal" => {
                let sent = std::process::Command::new("kill")
                    .args(["-TERM", &std::process::id().to_string()])
                    .status()
                    .unwrap();
                assert!(sent.success());
            }
            "switch" => {
                let enabled = desktop.set_auto_update(value.as_bool().unwrap()).unwrap();
                let (_, report) = desktop.update_status().unwrap();
                trace.record(json!(["switch", enabled, report.phase]));
            }
            "sync" => {
                let failed = desktop.sync_now().await.err();
                trace.record(json!(["sync", failed.map(|error| error.to_string())]));
            }
            other => panic!("unknown step {other}"),
        }
    }
    until(|| trace.exited.load(Ordering::Acquire), "the steps", &trace).await;
}

/// What a 1.0.x opened over the folder sends, with the format of Electron; gives the reply.
#[cfg(unix)]
fn second_start(state: &Path, arguments: &Value) -> String {
    use std::io::{Read as _, Write as _};

    let arguments = strings(arguments);
    let socket = fs::read_link(state.join("SingletonSocket")).unwrap();
    let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    let message = format!("START\0/\0{}\0{}", arguments.len(), arguments.join("\0"));
    stream.write_all(message.as_bytes()).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

fn reference(scenario: &Value, side: &Side, port: u16) {
    let mut input = scenario.clone();
    for (name, value) in [
        ("stateDir", json!(side.state)),
        ("home", json!(side.home)),
        ("fake", json!(side.fake)),
        ("executable", json!(side.root.join("app/Agent Hub"))),
        ("port", json!(port)),
        ("version", json!(VERSION)),
        ("args", json!(strings(&scenario["args"]))),
    ] {
        input[name] = value;
    }
    over(&[input], "lifecycle-reference.mjs");
}

/// `%XX` and `+` of an address, as written by `URLSearchParams`.
fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(byte)) => {
                found.push(byte);
                at += 3;
            }
            (byte, _) => {
                found.push(if byte == b'+' { b' ' } else { byte });
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&found).into_owned()
}

/// Replaces each text of the shape of `pattern`, where `x` is a hexadecimal digit and `9` a digit.
fn masked(text: &str, pattern: &str, with: &str) -> String {
    let shape: Vec<char> = pattern.chars().collect();
    let chars: Vec<char> = text.chars().collect();
    let matches = |at: usize| {
        chars.len() >= at + shape.len()
            && shape.iter().enumerate().all(|(index, wanted)| {
                let found = chars[at + index];
                match wanted {
                    'x' => found.is_ascii_hexdigit(),
                    '9' => found.is_ascii_digit(),
                    other => found == *other,
                }
            })
    };
    let mut result = String::new();
    let mut at = 0;
    while at < chars.len() {
        if matches(at) {
            result.push_str(with);
            at += shape.len();
        } else {
            result.push(chars[at]);
            at += 1;
        }
    }
    result
}

fn normalized(text: &str, side: &Side, port: u16) -> String {
    let root = side.root.to_str().unwrap();
    let in_json = Value::from(root).to_string();
    let text = text
        .replace(in_json.trim_matches('"'), "<root>")
        .replace(root, "<root>")
        .replace(&port.to_string(), "<port>");
    let text = masked(&text, "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx", "<uuid>");
    let text = masked(&text, "9999-99-99T99:99:99.999Z", "<time>");
    masked(&text, "9999-99-99T99:99:99Z", "<time>")
}

/// What one side left: the trace up to the end of the app, the lines of the app in `core.log` and
/// the stop that stays stored.
fn left(side: &Side, port: u16, is_waiting: bool) -> Value {
    let trace = fs::read_to_string(side.state.join("trace")).unwrap();
    let mut events: Vec<String> = Vec::new();
    for line in trace.lines() {
        let mut event: Value = serde_json::from_str(line).unwrap();
        if event[1] == "open_external" {
            event[2] = json!(decoded(event[2].as_str().unwrap()));
        }
        // The probe of the health of an update runs beside everything else; its requests have their
        // own test with the orchestration.
        if event[3] == "/api/modules" {
            continue;
        }
        // Asked every two seconds while the leaders are awaited: how many times depends on the machine.
        if is_waiting && event[3] == "/api/internal/hub-stop/status" {
            continue;
        }
        let ended = event[0] == "app" && event[1] == "exit";
        events.push(normalized(&event.to_string(), side, port));
        if ended {
            break;
        }
    }
    // Stops asked at the same time end in either order.
    let stops = [r#"["core","stop"]"#, r#"["daemon","stop"]"#];
    for at in 1..events.len() {
        if events[at - 1] == stops[1] && events[at] == stops[0] {
            events.swap(at - 1, at);
        }
    }
    let log = fs::read_to_string(side.state.join("logs/core.log")).unwrap_or_default();
    let log: Vec<String> = log
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(_, rest)| rest))
        .map(|line| normalized(line, side, port))
        .collect();
    let intent = fs::read_to_string(side.state.join("update/stop-intent.json"))
        .ok()
        .map(|text| normalized(&text, side, port));
    let intent = intent.map(|text| serde_json::from_str::<Value>(&text).unwrap());
    let credentials = fs::read_to_string(side.state.join("credentials.json"))
        .ok()
        .map(|text| normalized(&text, side, port));
    let credentials = credentials.map(|text| serde_json::from_str::<Value>(&text).unwrap());
    json!({ "events": events, "log": log, "intent": intent, "credentials": credentials })
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

async fn compare(scenarios: Vec<(&str, Value)>) {
    let mut differences = Vec::new();
    for (name, scenario) in scenarios {
        let port = free_port();
        let status = &scenario["core"]["routes"]["/api/internal/hub-stop/status"];
        let is_waiting = status[0]["body"]["state"] == "waiting_confirmations";
        let theirs = side(&scenario);
        reference(&scenario, &theirs, port);
        let wanted = left(&theirs, port, is_waiting);
        let ours = side(&scenario);
        run(&scenario, &ours, port).await;
        let found = left(&ours, port, is_waiting);
        if found != wanted {
            differences.push(format!(
                "{name}\n  1.0.3: {}\n  found: {}",
                serde_json::to_string_pretty(&wanted).unwrap(),
                serde_json::to_string_pretty(&found).unwrap()
            ));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n\n"));
}

fn view(state: &str) -> Value {
    json!({ "stop_id": "stop-1", "source_id": "$source", "reason": "quit", "state": state, "waiting_for": {} })
}

/// The routes of a stop that is committed at once, with the core leaving after its commit.
fn committing() -> Value {
    json!({
        "/api/internal/hub-stop": [{ "body": view("ready") }],
        "/api/internal/hub-stop/drain": [{ "body": { "lease": "lease", "generation": 1, "boot_id": "boot", "expires_in_ms": 600_000 } }],
        "/api/internal/hub-stop/commit": [{ "body": view("applied"), "exit": true }],
    })
}

/// The routes of a stop that waits for the leaders until it is cancelled.
fn waiting() -> Value {
    json!({
        "/api/internal/hub-stop": [{ "body": view("waiting_confirmations") }],
        "/api/internal/hub-stop/status": [{ "body": view("waiting_confirmations") }],
        "/api/internal/hub-stop/cancel": [{ "body": view("cancelled") }],
    })
}

fn started() -> Value {
    json!(["wait", r#"["app","modules start"]"#])
}

fn requested(path: &str) -> Value {
    json!(["wait", format!(r#""{path}""#)])
}

#[tokio::test(flavor = "multi_thread")]
async fn closes_as_the_reference() {
    let _others = SIGNALS.read().await;
    let ask = requested("/api/internal/hub-stop");
    compare(vec![
        (
            "a close of the person that is committed",
            json!({ "core": { "routes": committing() }, "steps": [started(), ["quit"]] }),
        ),
        (
            "a close that the backend cancels, then a signal",
            json!({
                "core": { "routes": {
                    "/api/internal/hub-stop": [{ "body": view("waiting_confirmations") }],
                    "/api/internal/hub-stop/status": [{ "body": view("cancelled") }],
                } },
                "steps": [started(), ["quit"], requested("/api/internal/hub-stop/status"), ["sleep", 500], ["force"]],
            }),
        ),
        (
            "a close that the person cancels, then a signal",
            json!({
                "core": { "routes": waiting() },
                "steps": [started(), ["quit"], ask, ["sleep", 300], ["cancel"], requested("/api/internal/hub-stop/cancel"), ["sleep", 500], ["force"]],
            }),
        ),
        (
            "a signal while the close waits",
            json!({
                "core": { "routes": waiting() },
                "steps": [started(), ["quit"], ask, ["sleep", 300], ["force"]],
            }),
        ),
        (
            "a signal, with the daemon enrolled on another port",
            json!({
                "credentials": { "version": 1, "control_plane_url": "http://127.0.0.1:1", "machine_id": "machine", "user_email": "local@agenthub", "token": "daemon-token" },
                "core": {},
                "steps": [started(), ["force"]],
            }),
        ),
        (
            "a close whose stop cannot be created",
            json!({ "core": {}, "steps": [started(), ["quit"]] }),
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn maintains_as_the_reference() {
    let _others = SIGNALS.read().await;
    compare(vec![
        (
            "a synchronization by hand",
            json!({ "core": {}, "steps": [started(), ["sync"], ["wait", r#"["daemon","start"]"#, 2], ["force"]] }),
        ),
        (
            "a restart of the core",
            json!({ "core": {}, "steps": [started(), ["restart"], ["wait", r#"["daemon","start"]"#, 2], ["force"]] }),
        ),
        (
            "a restart asked while a close waits",
            json!({
                "core": { "routes": waiting() },
                "steps": [started(), ["quit"], requested("/api/internal/hub-stop"), ["sleep", 300], ["restart"], ["force"]],
            }),
        ),
        (
            "the switch of the updates turned off",
            json!({ "core": {}, "steps": [started(), ["switch", false], ["sleep", 500], ["force"]] }),
        ),
        (
            "a start after an update, with the stop of an earlier close",
            json!({
                "args": ["--updated"],
                "intent": { "schema": 1, "source_id": "4a4a4a4a-1111-4222-8333-944444444444", "reason": "quit" },
                "core": { "routes": {
                    "/api/internal/hub-stop/status": [{ "body": { "stop_id": "stop-0", "source_id": "4a4a4a4a-1111-4222-8333-944444444444", "reason": "quit", "state": "waiting_members", "waiting_for": {} } }],
                    "/api/internal/hub-stop/cancel": [{ "body": view("cancelled") }],
                } },
                "steps": [started(), requested("/api/internal/hub-stop/cancel"), ["sleep", 500], ["force"]],
            }),
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fails_a_start_as_the_reference() {
    let _others = SIGNALS.read().await;
    let dies = |answers: Value, args: Value| json!({ "core": { "dies": true }, "answers": answers, "args": args, "steps": [] });
    let upgrade = |answers: Value, retry: u16, steps: Value| {
        json!({
            "core": { "upgrade": "sin espacio en el disco", "routes": {
                "/api/internal/upgrade-retry": [{ "status": retry, "upgraded": retry == 200 }],
            } },
            "answers": answers,
            "steps": steps,
        })
    };
    compare(vec![
        (
            "a core that leaves, with the issue",
            dies(json!([0]), json!([])),
        ),
        (
            "a core that leaves, with the report copied",
            dies(json!([1]), json!([])),
        ),
        ("a core that leaves, closed", dies(json!([2]), json!([]))),
        (
            "a core that leaves after an update",
            dies(json!([]), json!(["--updated"])),
        ),
        (
            "an upgrade that fails and is retried",
            upgrade(json!([0]), 200, json!([started(), ["force"]])),
        ),
        (
            "an upgrade that fails and is closed",
            upgrade(json!([1]), 200, json!([])),
        ),
        (
            "a retry that is refused",
            upgrade(json!([0, 1]), 500, json!([])),
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keeps_the_deadlines_of_the_reference() {
    let _others = SIGNALS.read().await;
    compare(vec![
        (
            "a signal does not wait for a recording",
            json!({ "core": {}, "recordingHangs": true, "steps": [started(), ["force"]] }),
        ),
        (
            "a close that does not end",
            json!({ "core": { "routes": committing() }, "recordingHangs": true, "steps": [started(), ["quit"]] }),
        ),
        (
            "a signal over a close that does not end",
            json!({ "core": { "routes": committing() }, "recordingHangs": true, "steps": [started(), ["quit"], ["wait", r#"["app","stop_recording"]"#], ["force"]] }),
        ),
    ])
    .await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ends_on_a_signal_of_the_system_as_the_reference() {
    let _alone = SIGNALS.write().await;
    compare(vec![(
        "SIGTERM",
        json!({ "core": {}, "steps": [started(), ["signal"]] }),
    )])
    .await;
}

/// A socket of a running app; its path has to be short.
#[cfg(unix)]
struct Listening {
    socket: PathBuf,
    _listener: std::os::unix::net::UnixListener,
}

#[cfg(unix)]
impl Drop for Listening {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

/// The file that the Electron app of 1.0.x keeps open in its data folder while it runs, which
/// others may only read.
#[cfg(windows)]
fn locked(state: &Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt as _;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    options.share_mode(1).open(state.join("lockfile")).unwrap()
}

/// The lock that the Electron app of 1.0.x leaves in its data folder while it runs.
#[cfg(unix)]
fn locked(state: &Path) -> Listening {
    let socket = PathBuf::from(format!(
        "/tmp/hd-{}",
        &uuid::Uuid::new_v4().to_string()[..8]
    ));
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::os::unix::fs::symlink(&socket, state.join("SingletonSocket")).unwrap();
    std::os::unix::fs::symlink("elsewhere-1", state.join("SingletonLock")).unwrap();
    Listening {
        socket,
        _listener: listener,
    }
}

/// 1.0.3 has its own single instance; this is the one between it and this app.
#[tokio::test(flavor = "multi_thread")]
async fn does_not_start_over_a_1_0_x_that_runs() {
    let _others = SIGNALS.read().await;
    let message = "Hay una versión anterior de Agent Hub abierta. Cerrala y volvé a abrir la \
                   aplicación.";
    for (arguments, told) in [(json!([]), true), (json!(["--hidden"]), false)] {
        let scenario = json!({ "core": {}, "args": arguments, "steps": [] });
        let side = side(&scenario);
        let _running = locked(&side.state);
        std::fs::write(side.state.join("Local State"), "{}").unwrap();
        let port = free_port();
        let since = Instant::now();
        run(&scenario, &side, port).await;
        assert!(since.elapsed() < Duration::from_secs(10), "no wait");
        let events = left(&side, port, false)["events"].clone();
        let box_of_the_error = json!(["app", "error_box", "Agent Hub", message]).to_string();
        let exit = json!(["app", "exit", 0]).to_string();
        let wanted = if told {
            json!([box_of_the_error, exit])
        } else {
            json!([exit])
        };
        assert_eq!(events, wanted);
        assert!(
            !side.state.join("logs").exists(),
            "nothing is written over it"
        );
        assert!(!side.state.join("interface-preferences.json").exists());
    }

    // The app of an update can still be ending: it is waited for.
    let scenario = json!({ "core": {}, "args": ["--updated"], "steps": [started(), ["force"]] });
    let side = side(&scenario);
    let running = locked(&side.state);
    std::fs::write(side.state.join("Local State"), "{}").unwrap();
    let ending = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(running);
    });
    let port = free_port();
    let since = Instant::now();
    run(&scenario, &side, port).await;
    ending.await.unwrap();
    assert!(since.elapsed() >= Duration::from_secs(1));
    assert!(
        left(&side, port, false)["events"]
            .to_string()
            .contains("modules start")
    );
    // A 1.0.x opened after this start finds the lock taken.
    #[cfg(unix)]
    assert!(socket_folder(&side.state).is_some());
    // What the page had is copied once nobody writes the folder.
    assert!(side.state.join("interface-preferences.json").exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shows_its_window_when_a_1_0_x_is_opened_over_it() {
    let _others = SIGNALS.read().await;
    let scenario = json!({ "core": {}, "steps": [
        started(),
        ["second_start", ["app"]],
        ["second_start", ["app", "--hidden"]],
        ["force"],
    ] });
    let side = side(&scenario);
    let port = free_port();
    run(&scenario, &side, port).await;
    let events = left(&side, port, false)["events"].clone();
    let events: Vec<&str> = events
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|event| event.contains("\"show\"") || event.contains("second_start"))
        .collect();
    let show = json!(["app", "app", "show"]).to_string();
    let ack = json!(["app", "second_start", "ACK"]).to_string();
    assert_eq!(events, [show, ack.clone(), ack]);
}

fn found<'a>(arguments: &[&'a str]) -> Option<Vec<&'a str>> {
    hub_desktop::entry::headless_arguments(arguments).map(<[&str]>::to_vec)
}

/// `entry.ts`: what follows the first marker goes to the CLI of the daemon.
#[test]
fn gives_the_daemon_the_arguments_after_the_marker() {
    let marker = "--agenthub-headless";
    assert_eq!(found(&[]), None);
    assert_eq!(found(&["--hidden", "--updated"]), None);
    assert_eq!(found(&["--agenthub-headless=1"]), None);
    assert_eq!(found(&[marker]), Some(Vec::new()));
    assert_eq!(
        found(&[
            "/app/desktop/dist/entry.js",
            marker,
            "gateway",
            "--cli",
            "claude"
        ]),
        Some(vec!["gateway", "--cli", "claude"])
    );
    assert_eq!(
        found(&["-e", "require('x')", "--", marker, "status"]),
        Some(vec!["status"])
    );
    assert_eq!(found(&[marker, "run", marker]), Some(vec!["run", marker]));
}
