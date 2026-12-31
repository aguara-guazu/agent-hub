//! The connected terminal and the OpenCode bridge against the daemon of 1.0.3, with a synthetic
//! client and a synthetic local broker. Needs `node` and `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]

#[path = "../../hub-memory/tests/common/stand_in.rs"]
mod stand_in;

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hub_daemon::chat::bridge::{BridgeOptions, run_chat_bridge};
use hub_daemon::chat::terminal::{ChatOptions, Terminal, TerminalSignal, run_chat_terminal};
use hub_daemon::chat::tui::{Host, HostEvent, TuiOptions, run_chat_tui};
use hub_daemon::quota::session::Lookup;
use hub_daemon::state::{Credentials, DaemonState};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufReader as AsyncReader, DuplexStream};
use tokio::sync::mpsc;

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// What Orca leaves in the environment of its terminals.
const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111::/synthetic/repo";

fn node(arguments: &[&str]) -> Command {
    let mut command = Command::new("node");
    command
        .arg(manifest().join("tests/fixtures/session-reference.mjs"))
        .args(arguments)
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .env("ORCA_WORKTREE_ID", WORKSPACE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn parsed(value: &Value) -> hub_js::JsValue {
    hub_js::parse(&value.to_string()).unwrap()
}

struct Broker {
    origin: String,
    child: Child,
}

impl Broker {
    fn start() -> Self {
        let mut child = node(&["serve"]).spawn().unwrap();
        let mut origin = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut origin)
            .unwrap();
        Self {
            origin: origin.trim().into(),
            child,
        }
    }

    async fn script(&self, script: &Value) {
        let url = format!("{}/__script", self.origin);
        let sent = reqwest::Client::new().post(url).body(script.to_string());
        sent.send().await.unwrap();
    }

    async fn log(&self) -> Vec<Value> {
        let url = format!("{}/__log", self.origin);
        let text = reqwest::get(url).await.unwrap().text().await.unwrap();
        serde_json::from_str(&text).unwrap()
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

/// A state folder with credentials for the broker and a synthetic snapshot.
fn state(directory: &Path, broker: &Broker, kind: &str) -> DaemonState {
    let state = DaemonState::new(directory);
    state
        .save_credentials(&Credentials {
            control_plane_url: broker.origin.clone(),
            machine_id: "m".into(),
            user_email: "synthetic@example.invalid".into(),
            token: "synthetic-token".into(),
        })
        .unwrap();
    let tools = json!([{ "name": "chat_join" }, { "name": "usage_status" }]);
    let snapshot = json!({ "agent_instance_id": "agent-1", "cli_kind": kind,
        "servers": [{ "tools": tools }] });
    state.save_snapshot(&parsed(&snapshot)).unwrap();
    state
}

type Text = Arc<Mutex<String>>;

fn wait_for(text: &Text, marker: &str, times: usize) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while text.lock().unwrap().matches(marker).count() < times {
        assert!(
            Instant::now() < deadline,
            "no {marker:?} x{times} in {:?}",
            text.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn collect(mut source: impl Read + Send + 'static) -> Text {
    let text: Text = Arc::default();
    let collected = text.clone();
    std::thread::spawn(move || {
        let mut chunk = [0; 4096];
        while let Ok(read @ 1..) = source.read(&mut chunk) {
            let found = String::from_utf8_lossy(&chunk[..read]).into_owned();
            collected.lock().unwrap().push_str(&found);
        }
    });
    text
}

/// Waits for `times` occurrences of the marker, then types the line.
type Step = (&'static str, usize, &'static str);

fn steps(kind: &str) -> Vec<Step> {
    // The delivery runs first and leaves no prompt behind.
    let mut steps = vec![("turn 1", 1, "hello\n")];
    match kind {
        "codex_cli" => steps.extend([
            ("> ", 2, "command\n"),
            ("Elegí un número", 1, "1\n"),
            ("> ", 3, "command\n"),
            ("Elegí un número", 2, "7\n"),
            ("> ", 4, "broken\n"),
            ("> ", 5, "hello\n"),
            ("> ", 6, "/exit\n"),
        ]),
        "antigravity" => steps.extend([
            ("> ", 2, "   \n"),
            ("> ", 2, "waiting\n"),
            ("> ", 3, "/exit\n"),
        ]),
        _ => steps.extend([
            ("> ", 2, "permission\n"),
            ("Elegí un número", 1, "2\n"),
            ("> ", 3, "permission untitled\n"),
            ("Elegí un número", 2, "\n"),
            ("> ", 4, "refuse\n"),
            ("> ", 5, "fails\n"),
            ("> ", 6, " /exit \n"),
        ]),
    }
    steps
}

fn program(kind: &str) -> &'static str {
    match kind {
        "codex_cli" => "codex",
        "gemini_cli" => "gemini",
        "kiro" => "kiro-cli",
        _ => "agy",
    }
}

/// An executable per client that runs the synthetic one, with its log in the same folder.
fn fake_bin(directory: &Path) -> PathBuf {
    let bin = directory.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = noting(directory, "chat-cli.cjs");
    for kind in ["codex_cli", "gemini_cli", "kiro", "antigravity"] {
        stand_in::runs(&bin.join(program(kind)), &[script.to_str().unwrap()]);
    }
    bin
}

/// The script, which notes what it receives in this folder.
fn noting(directory: &Path, script: &str) -> PathBuf {
    let own = directory.join(script);
    let fixture = manifest().join("tests/fixtures").join(script);
    let (log, fixture) = (json!(directory.join("cli.jsonl")), json!(fixture));
    let text =
        format!("process.env.QUIET = \"1\"\nprocess.env.CLI_LOG = {log}\nrequire({fixture})\n");
    std::fs::write(&own, text).unwrap();
    own
}

/// The environment of a program that finds the clients of `bin` first.
fn environment(directory: &Path, bin: &Path) -> Vec<(OsString, OsString)> {
    let home = directory.join("home");
    let mut given = stand_in::of_the_system(&home, &std::env::temp_dir());
    given.push(("PATH".into(), stand_in::search_path(bin)));
    given
}

fn looked_up(directory: &Path, bin: &Path) -> Lookup {
    let given = environment(directory, bin);
    Arc::new(move |name: &str| {
        let found = given.iter().find(|(known, _)| known == name);
        found.map(|(_, value)| value.to_str().unwrap().to_owned())
    })
}

#[derive(Debug)]
struct Observed {
    output: String,
    errors: String,
    code: i32,
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Replaces what changes between the two runs.
fn normalize(value: &mut Value, directory: &str) {
    match value {
        Value::String(text) => *text = text.replace(directory, "STATE"),
        Value::Array(items) => {
            for item in items {
                normalize(item, directory);
            }
        }
        Value::Object(map) => {
            for key in [
                "at",
                "watch_started",
                "process_id",
                "process_started",
                "sample_started_at",
                "profile_ref",
                "observed_at",
                "resets_at",
                "expires_at",
                "occurred_at",
                "ts",
                "id_at",
            ] {
                if let Some(found) = map.get_mut(key) {
                    *found = Value::Null;
                }
            }
            // The gateway of each side launches itself its own way.
            let gateway = map
                .get("args")
                .and_then(Value::as_array)
                .and_then(|args| args.iter().position(|arg| arg == "gateway"));
            if let Some(start) = gateway {
                if let Some(Value::Array(args)) = map.get_mut("args") {
                    args.drain(..start);
                }
                if map.contains_key("command") {
                    map.insert("command".into(), json!("GATEWAY"));
                }
            }
            for item in map.values_mut() {
                normalize(item, directory);
            }
        }
        _ => {}
    }
}

/// The events of the session in order, and the quota reports apart: they run on their own.
fn split(log: Vec<Value>) -> (Vec<Value>, Vec<Value>) {
    let (usage, mut events): (Vec<Value>, Vec<Value>) = log
        .into_iter()
        .partition(|entry| entry["url"].as_str().unwrap().ends_with("/usage/native"));
    // 1.0.3 asks PowerShell for them and does not wait long for its answer.
    for body in events
        .iter_mut()
        .filter_map(|it| it["body"].as_object_mut())
    {
        body.retain(|key, _| cfg!(unix) || !key.starts_with("process_"));
    }
    let events = events
        .into_iter()
        .filter(|entry| entry["body"]["event"] != "Watch")
        .collect();
    (events, usage)
}

/// Quota reads run on their own: apart from the turns, without the ids their order assigns.
fn split_cli(lines: &Value) -> (Vec<Value>, Vec<Value>) {
    let lines = lines.as_array().unwrap().iter().cloned();
    lines
        .map(|mut line| {
            if line.get("method").is_some()
                && let Some(map) = line.as_object_mut()
            {
                map.remove("id");
            }
            line
        })
        .partition(|line| {
            let method = line["method"].as_str().unwrap_or_default();
            !method.contains("account/") && !method.contains("rateLimits")
        })
}

fn delivery() -> Value {
    json!({ "Watch": [{ "body": { "context": "Delivery done", "messages": [1] } }] })
}

fn reference_terminal(directory: &Path, bin: &Path, kind: &str, resume: &str) -> Observed {
    let executable = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    let mut command = Command::new(String::from_utf8(executable.stdout).unwrap().trim());
    command
        .arg(manifest().join("tests/fixtures/session-reference.mjs"))
        .args(["terminal", resume])
        .current_dir(directory)
        .env_clear()
        .envs(environment(directory, bin))
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .env("STATE", directory)
        .env("INGEST", directory.join("ingest.jsonl"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let output = collect(child.stdout.take().unwrap());
    let errors = collect(child.stderr.take().unwrap());
    let mut input = child.stdin.take().unwrap();
    for (marker, times, line) in steps(kind) {
        wait_for(&output, marker, times);
        std::thread::sleep(Duration::from_millis(150));
        input.write_all(line.as_bytes()).unwrap();
    }
    let code = child.wait().unwrap().code().unwrap_or(-1);
    drop(input);
    std::thread::sleep(Duration::from_millis(100));
    let output = output.lock().unwrap().clone();
    let errors = errors.lock().unwrap().clone();
    Observed {
        output,
        errors,
        code,
    }
}

struct Running {
    input: DuplexStream,
    signals: mpsc::Sender<TerminalSignal>,
    output: Text,
    errors: Text,
    run: tokio::task::JoinHandle<Result<i32, String>>,
}

fn options(directory: &Path, bin: &Path, resume: &str) -> ChatOptions {
    let ingest = directory.join("ingest.jsonl");
    ChatOptions {
        agent_id: "agent-1".into(),
        extra: Vec::new(),
        resume: (!resume.is_empty()).then(|| resume.into()),
        cwd: directory.into(),
        home: directory.join("home"),
        runtime: "node".into(),
        gateway: ("gateway-binary".into(), Vec::new()),
        env: looked_up(directory, bin),
        ingest: Some(Arc::new(move |event| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&ingest)
                .unwrap();
            writeln!(file, "{}", json!([event])).unwrap();
        })),
    }
}

fn launch(state: DaemonState, options: ChatOptions) -> Running {
    let (input, read) = tokio::io::duplex(4096);
    let (signals, received) = mpsc::channel(4);
    let (output, errors): (Text, Text) = Default::default();
    let (said, failed) = (output.clone(), errors.clone());
    let terminal = Terminal {
        input: AsyncReader::new(read),
        signals: received,
        output: Arc::new(move |text: &str| said.lock().unwrap().push_str(text)),
        errors: Arc::new(move |text: &str| failed.lock().unwrap().push_str(text)),
        interactive: true,
    };
    let run = tokio::spawn(async move {
        run_chat_terminal(&state, options, terminal)
            .await
            .map_err(|failure| failure.0)
    });
    Running {
        input,
        signals,
        output,
        errors,
        run,
    }
}

async fn finish(running: Running) -> Observed {
    let code = tokio::time::timeout(Duration::from_secs(30), running.run)
        .await
        .unwrap()
        .unwrap();
    let mut errors = running.errors.lock().unwrap().clone();
    let code = code.unwrap_or_else(|failure| {
        errors.push_str(&failure);
        errors.push('\n');
        1
    });
    Observed {
        output: running.output.lock().unwrap().clone(),
        errors,
        code,
    }
}

async fn waited(text: &Text, marker: &'static str, times: usize) {
    let text = text.clone();
    tokio::task::spawn_blocking(move || wait_for(&text, marker, times))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_match_the_reference() {
    let base = std::env::temp_dir().join(format!("hub-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = hub_js::path::realpath_promises(&base).unwrap();
    let broker = Broker::start();

    for (kind, resume) in [
        ("gemini_cli", ""),
        ("kiro", "saved"),
        ("codex_cli", ""),
        ("antigravity", "agy-session"),
    ] {
        let mut results = Vec::new();
        for side in ["node", "rust"] {
            let directory = base.join(format!("{kind}-{side}"));
            std::fs::create_dir_all(directory.join("home")).unwrap();
            let bin = fake_bin(&directory);
            state(&directory, &broker, kind);
            broker.script(&delivery()).await;
            let observed = if side == "node" {
                let (folder, bin) = (directory.clone(), bin.clone());
                tokio::task::spawn_blocking(move || reference_terminal(&folder, &bin, kind, resume))
                    .await
                    .unwrap()
            } else {
                let mut running = launch(
                    DaemonState::new(&directory),
                    options(&directory, &bin, resume),
                );
                for (marker, times, line) in steps(kind) {
                    waited(&running.output, marker, times).await;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    running.input.write_all(line.as_bytes()).await.unwrap();
                }
                finish(running).await
            };
            let folder = directory.to_string_lossy().into_owned();
            let mut record = json!({
                "log": broker.log().await,
                "cli": lines(&directory.join("cli.jsonl")),
                "ingest": lines(&directory.join("ingest.jsonl")),
                "output": observed.output,
                "errors": observed.errors,
                "code": observed.code,
            });
            normalize(&mut record, &folder);
            results.push(record);
        }
        let (mut node, mut rust) = (results.remove(0), results.remove(0));
        let logs = |record: &mut Value| {
            let log = record["log"].take();
            split(log.as_array().unwrap().clone())
        };
        let (expected, found) = (logs(&mut node), logs(&mut rust));
        assert_eq!(found.0, expected.0, "{kind} events");
        assert_eq!(found.1, expected.1, "{kind} usage");
        assert_eq!(
            split_cli(&rust["cli"]),
            split_cli(&node["cli"]),
            "{kind} cli"
        );
        for part in ["ingest", "output", "errors", "code"] {
            assert_eq!(rust[part], node[part], "{kind} {part}");
        }
    }
    std::fs::remove_dir_all(&base).unwrap();
}

fn digest(content: &str) -> String {
    hex::encode(Sha256::digest(content))
}

fn pending_folder(directory: &Path) -> PathBuf {
    directory
        .join("chat-bridge/pending")
        .join(digest("agent-1"))
}

fn pending_name(session: &str) -> String {
    format!("{}.json", digest(&json!(["agent-1", session]).to_string()))
}

/// Closes a previous bridge left behind: one to deliver, one claimed and one half written by a
/// process that is gone, one claimed by a live one and two that must be set aside.
fn seed_pending(directory: &Path) {
    let folder = pending_folder(directory);
    std::fs::create_dir_all(&folder).unwrap();
    let mut gone = Command::new("node").args(["-e", ""]).spawn().unwrap();
    let dead = gone.id();
    gone.wait().unwrap();
    let record = |session: &str, agent: &str, schema: u32| {
        json!({ "schema": schema, "agent_id": agent, "session_id": session, "cwd": "/synthetic/old" })
            .to_string()
    };
    let write = |name: String, content: String| std::fs::write(folder.join(name), content).unwrap();
    write(pending_name("old"), record("old", "agent-1", 1));
    write(
        format!("{}.sending-{dead}", pending_name("claimed")),
        record("claimed", "agent-1", 1),
    );
    write(
        format!("{}.sending-{}", pending_name("held"), std::process::id()),
        record("held", "agent-1", 1),
    );
    write(
        format!("{}.tmp-{dead}-0a1b2c3d", pending_name("half")),
        "{".into(),
    );
    write(pending_name("foreign"), record("foreign", "agent-2", 1));
    write(pending_name("misnamed"), record("elsewhere", "agent-1", 1));
}

/// The names left behind, without what differs between runs.
fn left(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(pending_folder(directory))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .map(|name| match name.split_once(".invalid-") {
            Some((base, _)) => format!("{base}.invalid"),
            None => name.replace(&format!("-{}", std::process::id()), "-LIVE"),
        })
        .collect();
    names.sort();
    names
}

struct Conversation {
    name: &'static str,
    kind: &'static str,
    script: Value,
    seeded: bool,
    /// Waits for that many output lines, then writes.
    input: Vec<(usize, String)>,
}

fn conversations() -> Vec<Conversation> {
    let first = format!(
        "{}\n",
        json!({ "session_id": "open", "cwd": "/synthetic/repo" })
    );
    let event = |name: &str| format!("{}\n", json!({ "event": name }));
    let delivered = json!({ "body": { "context": "Delivery done", "messages": [1] } });
    let talk = |name, script, input| Conversation {
        name,
        kind: "opencode",
        script,
        seeded: false,
        input,
    };
    let mut events = vec![(0, first.clone())];
    for name in [
        "HubPromptSubmit",
        "Stop",
        "StopFailure",
        "Unknown",
        "UserPromptSubmit",
    ] {
        events.push((2, event(name)));
    }
    events.push((2, event("SessionEnd")));
    let refused = |code: &str| json!({ "status": 409, "body": { "code": code } });
    vec![
        Conversation {
            seeded: true,
            ..talk("events", json!({ "Watch": [delivered] }), events)
        },
        talk("closed input", json!({}), vec![(0, first.clone())]),
        talk(
            "refused",
            json!({ "SessionStart": [refused("other")] }),
            vec![(0, first.clone())],
        ),
        talk(
            "disabled",
            json!({ "SessionStart": [refused("module_disabled")] }),
            vec![(0, first.clone())],
        ),
        talk(
            "retried",
            json!({ "SessionStart": [{ "status": 500 }] }),
            vec![(0, first.clone())],
        ),
        talk(
            "refused later",
            json!({ "Stop": [refused("other")] }),
            vec![(0, first.clone()), (1, event("Stop"))],
        ),
        talk(
            "lost listener",
            json!({ "Watch": [{ "status": 404 }] }),
            vec![(0, first.clone())],
        ),
        talk("invalid line", json!({}), vec![(0, "nope\n".into())]),
        talk(
            "no session",
            json!({}),
            vec![(0, "{\"cwd\":\"/x\"}\n".into())],
        ),
        talk(
            "long line",
            json!({}),
            vec![(0, format!("{}\n", "a".repeat(16_385)))],
        ),
        Conversation {
            kind: "claude_code",
            ..talk("other client", json!({}), Vec::new())
        },
    ]
}

/// The pipe of a bridge is closed once every line was written and the outputs settled.
const SETTLE: Duration = Duration::from_millis(1500);

fn reference_bridge(directory: &Path, conversation: &Conversation) -> Observed {
    let mut child = node(&["bridge"]).env("STATE", directory).spawn().unwrap();
    let output = collect(child.stdout.take().unwrap());
    let errors = collect(child.stderr.take().unwrap());
    let mut input = child.stdin.take().unwrap();
    for (count, line) in &conversation.input {
        wait_for(&output, "\n", *count);
        std::thread::sleep(Duration::from_millis(150));
        let _ = input.write_all(line.as_bytes());
    }
    std::thread::sleep(SETTLE);
    if conversation.name == "retried" {
        wait_for(&output, "\n", 1);
    }
    drop(input);
    let code = child.wait().unwrap().code().unwrap_or(-1);
    std::thread::sleep(Duration::from_millis(100));
    let output = output.lock().unwrap().clone();
    let errors = errors.lock().unwrap().clone();
    Observed {
        output,
        errors,
        code,
    }
}

async fn bridge(directory: &Path, conversation: &Conversation) -> Observed {
    let (mut input, read) = tokio::io::duplex(65_536);
    let output: Text = Arc::default();
    let emitted = output.clone();
    let options = BridgeOptions {
        agent_id: "agent-1".into(),
        orca: Some(WORKSPACE.into()),
        emit: Arc::new(move |value| {
            let mut text = emitted.lock().unwrap();
            text.push_str(&hub_js::stringify(value));
            text.push('\n');
            true
        }),
    };
    let state = DaemonState::new(directory);
    let run = tokio::spawn(async move {
        run_chat_bridge(
            &state,
            options,
            AsyncReader::new(read),
            std::future::pending(),
        )
        .await
        .map_err(|failure| failure.0)
    });
    for (count, line) in &conversation.input {
        waited(&output, "\n", *count).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = input.write_all(line.as_bytes()).await;
    }
    tokio::time::sleep(SETTLE).await;
    if conversation.name == "retried" {
        waited(&output, "\n", 1).await;
    }
    drop(input);
    let outcome = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .unwrap()
        .unwrap();
    let (errors, code) = match outcome {
        Ok(code) => (String::new(), code),
        Err(failure) => (format!("{failure}\n"), 1),
    };
    Observed {
        output: output.lock().unwrap().clone(),
        errors,
        code,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bridges_match_the_reference() {
    let base = std::env::temp_dir().join(format!("hub-bridge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let broker = Broker::start();

    for (index, conversation) in conversations().into_iter().enumerate() {
        let conversation = Arc::new(conversation);
        let name = conversation.name;
        let mut results = Vec::new();
        for side in ["node", "rust"] {
            let directory = base.join(format!("{index}-{side}"));
            std::fs::create_dir_all(&directory).unwrap();
            state(&directory, &broker, conversation.kind);
            if conversation.seeded {
                seed_pending(&directory);
            }
            broker.script(&conversation.script).await;
            let observed = if side == "node" {
                let (folder, talk) = (directory.clone(), conversation.clone());
                tokio::task::spawn_blocking(move || reference_bridge(&folder, &talk))
                    .await
                    .unwrap()
            } else {
                bridge(&directory, &conversation).await
            };
            // The order of the keys is part of neither protocol.
            let output: Vec<Value> = observed
                .output
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let mut record = json!({
                "log": broker.log().await,
                "output": output,
                "errors": observed.errors,
                "code": observed.code,
                "left": left(&directory),
            });
            normalize(&mut record, &directory.to_string_lossy());
            results.push(record);
        }
        let (mut node, mut rust) = (results.remove(0), results.remove(0));
        let events = |record: &mut Value| split(record["log"].take().as_array().unwrap().clone()).0;
        let (mut ours, theirs) = (events(&mut rust), events(&mut node));
        // In the runs on Windows 1.0.3 says that it could not register the end of the session that
        // is open, and does not tell it to the hub.
        if cfg!(windows) && ours.len() == theirs.len() + 1 {
            assert_eq!(ours.pop().unwrap()["body"]["event"], "SessionEnd", "{name}");
            let said = node["output"].as_array_mut().unwrap();
            // Nobody may be left to read it once the input is closed.
            match said.iter().rposition(|said| said["error"].is_string()) {
                Some(failed) => drop(said.remove(failed)),
                None => assert_eq!(name, "closed input", "{said:?}"),
            }
            let kept = node["left"].take();
            let more = kept.as_array().unwrap().len() - rust["left"].as_array().unwrap().len();
            assert_eq!(more, 1, "{name} {kept} {}", rust["left"]);
            node["left"] = rust["left"].clone();
        }
        assert_eq!(ours, theirs, "{name} events");
        for part in ["output", "errors", "code", "left"] {
            assert_eq!(rust[part], node[part], "{name} {part}");
        }
    }
    std::fs::remove_dir_all(&base).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_turn_leaves_the_terminal_open() {
    let base = std::env::temp_dir().join(format!("hub-interrupt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("home")).unwrap();
    let base = hub_js::path::realpath_promises(&base).unwrap();
    let broker = Broker::start();
    state(&base, &broker, "gemini_cli");
    let bin = fake_bin(&base);
    let mut running = launch(DaemonState::new(&base), options(&base, &bin, ""));
    waited(&running.output, "Escucha activa", 1).await;
    running.input.write_all(b"hold\n").await.unwrap();
    waited(&running.output, "holding", 1).await;
    running
        .signals
        .send(TerminalSignal::Interrupt)
        .await
        .unwrap();
    waited(&running.output, "Turno cancelado. /exit para cerrar.", 1).await;
    running.input.write_all(b"permission\n").await.unwrap();
    waited(&running.output, "Elegí un número", 1).await;
    running
        .signals
        .send(TerminalSignal::Interrupt)
        .await
        .unwrap();
    waited(&running.output, "Turno cancelado", 2).await;
    // Both cancellations and both turns have printed their prompt.
    waited(&running.output, "> ", 5).await;
    running
        .signals
        .send(TerminalSignal::Terminate)
        .await
        .unwrap();
    let observed = finish(running).await;
    assert_eq!((observed.code, observed.errors.as_str()), (0, ""));
    let events: Vec<String> = split(broker.log().await)
        .0
        .iter()
        .map(|entry| entry["body"]["event"].as_str().unwrap().to_owned())
        .collect();
    let count = |event: &str| events.iter().filter(|found| *found == event).count();
    // Each turn ends as cancelled, after the event of its signal.
    assert_eq!((count("Interrupt"), count("Stop")), (4, 0), "{events:?}");
    assert_eq!(count("SessionEnd"), 1, "{events:?}");
    let received = lines(&base.join("cli.jsonl"));
    let cancel = received
        .iter()
        .rposition(|line| line["method"] == "session/cancel");
    let permission = received
        .iter()
        .position(|line| line["result"]["outcome"]["outcome"] == "cancelled");
    assert!(cancel.is_some() && cancel < permission, "{received:?}");
    std::fs::remove_dir_all(&base).unwrap();
}

/// A notification whose text would end the bracketed paste and submit on its own.
fn hostile_delivery() -> Value {
    let context = "Delivery\u{1b}[201~\rdialog\r\ndone\u{7f}";
    json!({ "Watch": [{ "body": { "context": context, "messages": [1] } }] })
}

/// The keys of a person, each after a marker of the output or a pause.
enum Key {
    After(&'static str, &'static str),
    Pause(u64, &'static str),
    /// `SIGTERM` to the interface.
    Terminate(u64),
}

fn visit() -> Vec<Key> {
    vec![
        // Typed while the notification is being pasted.
        Key::After("PASTED", "abc"),
        Key::Pause(2500, "\r"),
        Key::Pause(6000, "dialog"),
        Key::Pause(500, "\r"),
        Key::Pause(3500, "1"),
        Key::Pause(6000, "quit"),
        Key::Pause(500, "\r"),
    ]
}

/// What 1.0.3 tells of a visit on macOS and Linux.
const VISITED: [&str; 11] = [
    "SessionStart",
    "Stop",
    "Heartbeat",
    "HubPromptSubmit",
    "UserPromptSubmit",
    "Stop",
    "UserPromptSubmit",
    "Interrupt",
    "HubPromptSubmit",
    "UserPromptSubmit",
    "SessionEnd",
];

fn terminated() -> Vec<Key> {
    vec![Key::After("PASTED", ""), Key::Terminate(6000)]
}

fn fake_claude(directory: &Path) -> PathBuf {
    let bin = directory.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(directory.join("home")).unwrap();
    let script = noting(directory, "tui-cli.cjs");
    stand_in::runs(&bin.join("claude"), &[script.to_str().unwrap()]);
    bin
}

/// What a terminal shows, and what types in it. The one of Windows begins once it is told where its
/// cursor is.
fn attended(master: &dyn MasterPty) -> (Text, impl FnMut(&str) + use<>) {
    let mut source = master.try_clone_reader().unwrap();
    let writer = Arc::new(Mutex::new(master.take_writer().unwrap()));
    let text: Text = Arc::default();
    let (shown, answers) = (text.clone(), writer.clone());
    std::thread::spawn(move || {
        let mut chunk = [0; 4096];
        while let Ok(read @ 1..) = source.read(&mut chunk) {
            let found = String::from_utf8_lossy(&chunk[..read]).into_owned();
            if cfg!(windows) && found.contains("\u{1b}[6n") {
                let _ = answers.lock().unwrap().write_all(b"\x1b[1;1R");
            }
            shown.lock().unwrap().push_str(&found);
        }
    });
    let types = move |typed: &str| {
        let mut writer = writer.lock().unwrap();
        writer.write_all(typed.as_bytes()).unwrap();
        writer.flush().unwrap();
    };
    (text, types)
}

fn pty_size() -> PtySize {
    PtySize {
        cols: 80,
        rows: 24,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Runs `run_chat_tui` in a terminal of its own: with the 1.0.x harness, or with `ported`, the
/// binary of the daemon.
fn terminal_tui(directory: &Path, bin: &Path, keys: &[Key], ported: bool) -> i32 {
    let pair = native_pty_system().openpty(pty_size()).unwrap();
    let mut command = CommandBuilder::new("node");
    command.arg(manifest().join("tests/fixtures/session-reference.mjs"));
    command.arg("tui");
    command.cwd(directory);
    command.env("REPOSITORY", env!("AGENTHUB_REFERENCE"));
    command.env("STATE", directory);
    for (name, value) in environment(directory, bin) {
        command.env(name, value);
    }
    command.env("TERM", "xterm-256color");
    command.env_remove("ORCA_WORKTREE_ID");
    let found = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    // The harness is found on the narrowed PATH by its full name.
    command.get_argv_mut()[0] = String::from_utf8(found.stdout).unwrap().trim().into();
    if ported {
        let argv = command.get_argv_mut();
        argv.clear();
        argv.push(env!("CARGO_BIN_EXE_agenthub-daemon").into());
        argv.extend(["chat", "--agent", "agent-1", "--state-dir"].map(Into::into));
        argv.push(directory.into());
    }
    let (output, mut press) = attended(&*pair.master);
    let mut child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    for key in keys {
        match key {
            Key::After(marker, text) => {
                wait_for(&output, marker, 1);
                press(text);
            }
            Key::Pause(millis, text) => {
                std::thread::sleep(Duration::from_millis(*millis));
                press(text);
            }
            Key::Terminate(millis) => {
                std::thread::sleep(Duration::from_millis(*millis));
                let pid = child.process_id().unwrap().to_string();
                Command::new("/bin/kill").arg(pid).status().unwrap();
            }
        }
    }
    i32::try_from(child.wait().unwrap().exit_code()).unwrap()
}

async fn tui(directory: &Path, broker: &Broker, bin: &Path, keys: &[Key]) -> i32 {
    let state = state(directory, broker, "claude_code");
    let (events, hosted) = mpsc::channel(16);
    let output: Text = Arc::default();
    let (painted, answers) = (output.clone(), events.clone());
    let options = TuiOptions {
        agent_id: "agent-1".into(),
        args: Vec::new(),
        cwd: directory.to_path_buf(),
        home: directory.join("home"),
        runtime: "node".into(),
        env: looked_up(directory, bin),
    };
    let host = Host {
        events: hosted,
        output: Arc::new(move |data: &[u8]| {
            let found = String::from_utf8_lossy(data);
            // As the terminal around it does.
            if cfg!(windows) && found.contains("\u{1b}[6n") {
                let _ = answers.try_send(HostEvent::Input(b"\x1b[1;1R".to_vec()));
            }
            painted.lock().unwrap().push_str(&found);
        }),
        errors: Arc::new(|data: &[u8]| unreachable!("{}", String::from_utf8_lossy(data))),
        cols: 80,
        rows: 24,
    };
    let running = tokio::spawn(async move { run_chat_tui(&state, options, host).await });
    for key in keys {
        let event = match key {
            Key::After(marker, text) => {
                waited(&output, marker, 1).await;
                HostEvent::Input(text.as_bytes().to_vec())
            }
            Key::Pause(millis, text) => {
                tokio::time::sleep(Duration::from_millis(*millis)).await;
                HostEvent::Input(text.as_bytes().to_vec())
            }
            Key::Terminate(millis) => {
                tokio::time::sleep(Duration::from_millis(*millis)).await;
                HostEvent::Terminate
            }
        };
        events.send(event).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(30), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

/// What the client received, its reads joined.
fn received(directory: &Path) -> (Value, String) {
    let found = lines(&directory.join("cli.jsonl"));
    let input = found
        .iter()
        .filter_map(|line| line["input"].as_str())
        .collect();
    let mut start = found[0].clone();
    start["tui"]["session"] = json!(
        start["tui"]["session"]
            .as_str()
            .unwrap()
            .starts_with("tui:")
    );
    normalize(&mut start, directory.to_str().unwrap());
    (start, input)
}

fn reported(log: Vec<Value>, directory: &Path) -> Vec<Value> {
    let (mut events, _) = split(log);
    for event in &mut events {
        normalize(event, directory.to_str().unwrap());
        for key in ["session_id", "native_id", "key", "session_key"] {
            if let Some(found) = event["body"].get_mut(key) {
                *found = Value::Null;
            }
        }
    }
    events
}

#[tokio::test(flavor = "multi_thread")]
async fn native_interfaces_match_the_reference() {
    let base = std::env::temp_dir().join(format!("hub-tui-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let base = hub_js::path::realpath_promises(&base).unwrap();
    let broker = Broker::start();
    // Windows has no way to ask a program to leave.
    let scenarios = if cfg!(windows) {
        vec![visit()]
    } else {
        vec![visit(), terminated()]
    };
    for (scenario, keys) in scenarios.iter().enumerate() {
        let reference = base.join(format!("{scenario}-node"));
        let bin = fake_claude(&reference);
        state(&reference, &broker, "claude_code");
        broker.script(&hostile_delivery()).await;
        let wanted_code =
            tokio::task::block_in_place(|| terminal_tui(&reference, &bin, keys, false));
        let wanted = reported(broker.log().await, &reference);
        let wanted_input = received(&reference);

        let ported = base.join(format!("{scenario}-rust"));
        let bin = fake_claude(&ported);
        broker.script(&hostile_delivery()).await;
        let code = tui(&ported, &broker, &bin, keys).await;
        let found = reported(broker.log().await, &ported);

        let names = |events: &[Value]| -> Vec<String> {
            events
                .iter()
                .map(|event| event["body"]["event"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(received(&ported), wanted_input);
        // In a console of Windows no version tells that the person sent a prompt. The cause is not
        // known. This one does not have a console: it is as on the other systems.
        match cfg!(windows) {
            true => assert_eq!(names(&found), VISITED),
            false => assert_eq!((names(&found), &found), (names(&wanted), &wanted)),
        }
        assert_eq!(code, wanted_code);

        let binary = base.join(format!("{scenario}-binary"));
        let bin = fake_claude(&binary);
        state(&binary, &broker, "claude_code");
        broker.script(&hostile_delivery()).await;
        let code = tokio::task::block_in_place(|| terminal_tui(&binary, &bin, keys, true));
        let found = reported(broker.log().await, &binary);
        assert_eq!(received(&binary), wanted_input);
        // 1.0.3 begins there with a Stop, before the session starts.
        let early = cfg!(windows) && names(&wanted).first().is_some_and(|name| name == "Stop");
        let wanted = &wanted[usize::from(early)..];
        assert_eq!((names(&found), &found[..]), (names(wanted), wanted));
        assert_eq!(code, wanted_code);
    }
    let _ = std::fs::remove_dir_all(base);
}

/// Runs inside a terminal of its own, started by the test below.
#[cfg(unix)]
#[test]
#[ignore = "needs a terminal of its own"]
fn raw_mode_of_this_terminal() {
    let settings = || {
        let found = Command::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .output()
            .unwrap();
        // macOS marks pending input on its own when line editing comes back.
        let found = String::from_utf8(found.stdout).unwrap();
        found.replace("lflag=200005cb", "lflag=5cb")
    };
    let before = settings();
    let raw = hub_daemon::chat::tui::console::RawMode::enter().unwrap();
    assert_ne!(settings(), before);
    drop(raw);
    assert_eq!(settings(), before);
}

#[cfg(unix)]
#[test]
fn the_terminal_is_restored() {
    let pair = native_pty_system().openpty(pty_size()).unwrap();
    let mut command = CommandBuilder::new(std::env::current_exe().unwrap());
    command.args(["--exact", "raw_mode_of_this_terminal", "--ignored"]);
    let output = collect(pair.master.try_clone_reader().unwrap());
    let mut child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    let status = child.wait().unwrap();
    wait_for(&output, "test result", 1);
    assert!(status.success(), "{:?}", output.lock().unwrap());
}

/// The words of the prompts the client received, in their order.
fn prompted(directory: &Path) -> Vec<String> {
    lines(&directory.join("cli.jsonl"))
        .iter()
        .filter_map(|line| line["params"]["prompt"][0]["text"].as_str())
        .filter_map(|text| text.rsplit('\n').next())
        .filter(|word| word.starts_with("line-"))
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn pasted_lines_keep_their_order() {
    let base = std::env::temp_dir().join(format!("hub-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let broker = Broker::start();
    let typed: Vec<String> = (0..20).map(|number| format!("line-{number:02}")).collect();
    let paste = format!("{}\n", typed.join("\n"));
    // Pasted with the session open, and before it opens.
    for run in 0..24 {
        let directory = base.join(run.to_string());
        std::fs::create_dir_all(directory.join("home")).unwrap();
        let bin = fake_bin(&directory);
        state(&directory, &broker, "gemini_cli");
        broker.script(&json!({})).await;
        let mut running = launch(DaemonState::new(&directory), options(&directory, &bin, ""));
        if run % 2 == 0 {
            waited(&running.output, "> ", 1).await;
        }
        running.input.write_all(paste.as_bytes()).await.unwrap();
        waited(&running.output, "turn 20", 1).await;
        running.input.write_all(b"/exit\n").await.unwrap();
        finish(running).await;
        assert_eq!(prompted(&directory), typed, "run {run}");
    }
    std::fs::remove_dir_all(&base).unwrap();
}

/// One typed line and the end of the input, through `chat-protocol` of each command line.
fn protocol_command(directory: &Path, bin: &Path, ported: bool) -> Observed {
    let mut command = if ported {
        Command::new(env!("CARGO_BIN_EXE_agenthub-daemon"))
    } else {
        let executable = Command::new("node")
            .args(["-p", "process.execPath"])
            .output()
            .unwrap();
        let mut command = Command::new(String::from_utf8(executable.stdout).unwrap().trim());
        command.arg(Path::new(env!("AGENTHUB_REFERENCE")).join("packages/daemon/dist/cli.js"));
        command
    };
    command
        .args(["chat-protocol", "--agent", "agent-1", "--state-dir"])
        .arg(directory)
        .current_dir(directory)
        .env_clear()
        .envs(environment(directory, bin))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let output = collect(child.stdout.take().unwrap());
    let errors = collect(child.stderr.take().unwrap());
    let mut input = child.stdin.take().unwrap();
    wait_for(&output, "> ", 1);
    input.write_all(b"hola\n").unwrap();
    wait_for(&output, "> ", 2);
    drop(input);
    let code = child.wait().unwrap().code().unwrap_or(-1);
    std::thread::sleep(Duration::from_millis(100));
    let output = output.lock().unwrap().clone();
    let errors = errors.lock().unwrap().clone();
    Observed {
        output,
        errors,
        code,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_connected_terminal_of_the_binary_matches_the_reference() {
    let base = std::env::temp_dir().join(format!("hub-protocol-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = hub_js::path::realpath_promises(&base).unwrap();
    let broker = Broker::start();
    let mut results = Vec::new();
    for ported in [false, true] {
        let directory = base.join(format!("{ported}"));
        std::fs::create_dir_all(directory.join("home")).unwrap();
        let bin = fake_bin(&directory);
        state(&directory, &broker, "gemini_cli");
        broker.script(&json!({})).await;
        let observed = tokio::task::block_in_place(|| protocol_command(&directory, &bin, ported));
        let (events, _) = split(broker.log().await);
        let names: Vec<Value> = events
            .iter()
            .map(|event| event["body"]["event"].clone())
            .collect();
        let mut record = json!({
            "events": names,
            "output": observed.output,
            "errors": observed.errors,
            "code": observed.code,
        });
        normalize(&mut record, directory.to_str().unwrap());
        results.push(record);
    }
    assert_eq!(results[1], results[0]);
    let _ = std::fs::remove_dir_all(base);
}

/// Keys through `chat-protocol` in a terminal of its own, on each command line: what the CLI was
/// prompted with, the signals it got and the exit code.
fn protocol_keys(directory: &Path, bin: &Path, ported: bool) -> (Vec<String>, usize, u32) {
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    let node = String::from_utf8(node.stdout).unwrap().trim().to_owned();
    let mut command = if ported {
        CommandBuilder::new(env!("CARGO_BIN_EXE_agenthub-daemon"))
    } else {
        let mut command = CommandBuilder::new(&node);
        command.arg(Path::new(env!("AGENTHUB_REFERENCE")).join("packages/daemon/dist/cli.js"));
        command
    };
    command.args(["chat-protocol", "--agent", "agent-1", "--state-dir"]);
    command.arg(directory);
    command.cwd(directory);
    command.env_clear();
    for (name, value) in environment(directory, bin) {
        command.env(name, value);
    }
    command.env("TERM", "xterm-256color");
    let pair = native_pty_system().openpty(pty_size()).unwrap();
    let (output, mut press) = attended(&*pair.master);
    let mut child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    wait_for(&output, "/exit para cerrar.", 1);
    press(&format!("{}\r", "a".repeat(3000)));
    wait_for(&output, "turn 1", 1);
    press("hold\r");
    wait_for(&output, "holding", 1);
    press("\u{3}");
    wait_for(&output, "Turno cancelado", 1);
    press("par");
    std::thread::sleep(Duration::from_millis(200));
    press("\u{3}");
    wait_for(&output, "Turno cancelado", 2);
    press("cial\r");
    wait_for(&output, "turn 2", 1);
    // An insertion in the middle, an erasure and a line taken back from the history.
    press("hoax\u{7f}\u{1b}[Dl\r");
    wait_for(&output, "turn 3", 1);
    press("\u{1b}[A\r");
    wait_for(&output, "turn 4", 1);
    press("\u{4}");
    let code = child.wait().unwrap().exit_code();
    let received = lines(&directory.join("cli.jsonl"));
    let prompted = received
        .iter()
        .filter_map(|line| line["params"]["prompt"][0]["text"].as_str())
        .filter_map(|text| text.rsplit('\n').next())
        .map(str::to_owned)
        .collect();
    let signals = received
        .iter()
        .filter(|line| !line["signal"].is_null())
        .count();
    (prompted, signals, code)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_keys_of_the_connected_terminal_match_the_reference() {
    let base = std::env::temp_dir().join(format!("hub-protocol-keys-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let base = hub_js::path::realpath_promises(&base).unwrap();
    let broker = Broker::start();
    let mut results = Vec::new();
    for ported in [false, true] {
        let directory = base.join(format!("{ported}"));
        std::fs::create_dir_all(directory.join("home")).unwrap();
        let bin = fake_bin(&directory);
        state(&directory, &broker, "gemini_cli");
        broker.script(&json!({})).await;
        let observed = tokio::task::block_in_place(|| protocol_keys(&directory, &bin, ported));
        broker.log().await;
        results.push(observed);
    }
    assert_eq!(results[1], results[0]);
    let long = "a".repeat(3000);
    let expected = [&long, "hold", "parcial", "hola", "hola"];
    assert_eq!(results[1].0, expected);
    let _ = std::fs::remove_dir_all(base);
}
