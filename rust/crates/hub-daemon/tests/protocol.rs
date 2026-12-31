//! The persistent protocols of the clients against the daemon of 1.0.3, both driving the same
//! synthetic client. Needs `node` and `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_daemon::chat::protocol::{
    ChatProtocol, Format, Handlers, Launch, McpServer, chat_executable, missing_runtime,
};
use serde_json::{Value, json};

fn scenarios() -> Vec<Value> {
    let servers = json!([{ "name": "hub", "command": "gateway", "args": ["a"],
        "env": [{ "name": "K", "value": "v" }] }]);
    let scenario = |format: &str, steps: &[&str]| {
        json!({ "format": format, "steps": steps, "env": {}, "servers": servers,
            "resume": null, "choice": null, "meta": null })
    };
    let with = |mut base: Value, key: &str, value: Value| {
        base[key] = value;
        base
    };
    let acp = [
        "one",
        "two refuse",
        "permission",
        "permission untitled",
        "permission foreign",
        "unknown-method",
        "fails",
        "silent-error",
        "cancel:hold",
        "three",
    ];
    let codex = [
        "one",
        "command",
        "patch",
        "command foreign",
        "patch foreign",
        "unsupported",
        "broken",
        "unexplained",
        "rejected",
        "cancel:hold",
        "two",
    ];
    let elicit = [
        "elicit plain",
        "elicit absent",
        "elicit foreign",
        "elicit older",
        "elicit empty",
        "elicit number",
        "elicit url",
        "elicit fields",
        "elicit required",
    ];
    let mut all = vec![
        scenario("acp", &acp),
        with(scenario("acp", &["permission"]), "choice", json!("once")),
        with(
            scenario("acp", &["one"]),
            "meta",
            json!({ "kiro": { "a": 1 } }),
        ),
        with(scenario("acp", &["one"]), "resume", json!("saved")),
        with(
            with(scenario("acp", &[]), "resume", json!("saved")),
            "env",
            json!({ "NO_LOAD": "1" }),
        ),
        with(scenario("acp", &[]), "env", json!({ "NO_SESSION": "1" })),
        scenario("acp", &["crash", "again"]),
        scenario("acp", &["garbage", "again"]),
        scenario("codex", &codex),
        scenario("codex", &["crash", "again"]),
        with(scenario("codex", &["one"]), "resume", json!("codex-native")),
        with(scenario("codex", &[]), "resume", json!("another")),
        with(scenario("codex", &[]), "env", json!({ "NO_SESSION": "1" })),
        scenario(
            "antigravity",
            &[
                "one",
                "waiting",
                "explained",
                "cancel:hold",
                "two",
                "moved",
                "after",
            ],
        ),
        scenario("antigravity", &["crash"]),
        with(
            scenario("antigravity", &[]),
            "env",
            json!({ "NO_SESSION": "1" }),
        ),
    ];
    for choice in [
        json!("accept"),
        json!("decline"),
        json!("other"),
        Value::Null,
    ] {
        all.push(with(
            scenario("codex", &["command", "patch", "elicit plain"]),
            "choice",
            choice,
        ));
    }
    all.push(with(scenario("codex", &elicit), "choice", json!("accept")));
    all
}

fn parsed(value: &Value) -> hub_js::JsValue {
    hub_js::parse(&value.to_string()).unwrap()
}

fn plain(value: &hub_js::JsValue) -> Value {
    serde_json::from_str(&hub_js::stringify(value)).unwrap()
}

type Seen = Arc<Mutex<Vec<Value>>>;

fn push(seen: &Seen, entry: Value) {
    seen.lock().unwrap().push(entry);
}

async fn observe(scenario: &Value, directory: &Path, log: &Path) -> Vec<Value> {
    let seen: Seen = Arc::default();
    let format = match scenario["format"].as_str().unwrap() {
        "acp" => Format::Acp,
        "codex" => Format::Codex,
        _ => Format::Antigravity,
    };
    let mut env = vec![
        (
            "CLI_FORMAT".to_owned(),
            scenario["format"].as_str().unwrap().to_owned(),
        ),
        ("CLI_LOG".to_owned(), log.to_string_lossy().into_owned()),
    ];
    for (name, value) in scenario["env"].as_object().unwrap() {
        env.push((name.clone(), value.as_str().unwrap().to_owned()));
    }
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chat-cli.cjs");
    let args = vec![fixture.to_string_lossy().into_owned()];
    let choice = scenario["choice"].clone();
    let (outputs, permissions) = (seen.clone(), seen.clone());
    let handlers = Handlers {
        output: Arc::new(move |text: &str| push(&outputs, json!({ "output": text }))),
        permission: Arc::new(move |params| {
            push(&permissions, json!({ "permission": plain(&params) }));
            let outcome = if choice.is_null() {
                json!({ "outcome": { "outcome": "cancelled" } })
            } else {
                json!({ "outcome": { "outcome": "selected", "optionId": choice } })
            };
            Box::pin(std::future::ready(parsed(&outcome)))
        }),
    };
    let launch = Launch {
        command: "node",
        args: &args,
        cwd: directory,
        env: &env,
    };
    let protocol = Arc::new(ChatProtocol::spawn_with(format, &launch, handlers).unwrap());
    let quota = seen.clone();
    protocol.on_quota_changed(Some(Arc::new(move |method, _| {
        push(&quota, json!({ "quota": method }));
    })));
    let info = seen.clone();
    protocol.on_session_info(Some(Arc::new(move |_, update| {
        push(&info, json!({ "info": plain(update) }));
    })));

    let servers = [McpServer {
        name: "hub".into(),
        command: "gateway".into(),
        args: vec!["a".into()],
        env: vec![("K".into(), "v".into())],
    }];
    let resume = scenario["resume"].as_str();
    match protocol.start("/synthetic/repo", &servers, resume).await {
        Ok(session) => push(&seen, json!({ "ok": session })),
        Err(failure) => push(&seen, json!({ "error": failure.0 })),
    }
    if !scenario["meta"].is_null() {
        protocol.set_prompt_meta(Some(parsed(&scenario["meta"])));
    }
    let attempt = |protocol: Arc<ChatProtocol>, seen: Seen, text: String| async move {
        let turn = tokio::time::timeout(Duration::from_secs(20), protocol.prompt(&text));
        match turn.await.unwrap() {
            Ok(result) => push(&seen, json!({ "ok": plain(&result) })),
            Err(failure) => push(&seen, json!({ "error": failure.0 })),
        }
    };
    for step in scenario["steps"].as_array().unwrap() {
        let step = step.as_str().unwrap();
        if let Some(held) = step.strip_prefix("cancel:") {
            let turn = tokio::spawn(attempt(protocol.clone(), seen.clone(), held.into()));
            tokio::time::sleep(Duration::from_millis(400)).await;
            protocol.cancel().await.unwrap();
            turn.await.unwrap();
        } else {
            attempt(protocol.clone(), seen.clone(), step.into()).await;
        }
    }
    protocol.close().await;
    attempt(protocol.clone(), seen.clone(), "after close".into()).await;
    seen.lock().unwrap().clone()
}

fn received(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// What a scenario showed, with the number of `stderr` lines apart: each pipe keeps its own order
/// and neither keeps one with the other. A read of a pipe may carry several lines.
fn settled(seen: &Value) -> (Vec<Value>, usize) {
    const LINE: &str = "warned\n";
    let mut warned = 0;
    let mut ordered = seen.as_array().cloned().unwrap_or_default();
    ordered.retain(|item| {
        let text = item["output"].as_str().unwrap_or_default();
        let from_stderr = !text.is_empty() && text.replace(LINE, "").is_empty();
        if from_stderr {
            warned += text.matches(LINE).count();
        }
        !from_stderr
    });
    (ordered, warned)
}

#[tokio::test]
async fn protocols_match_the_reference() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let directory = std::env::temp_dir().join(format!("hub-protocol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    for side in ["node", "rust"] {
        std::fs::create_dir_all(directory.join(side)).unwrap();
    }
    let scenarios = scenarios();
    let mut reference = Command::new("node")
        .arg(manifest.join("tests/fixtures/protocol-reference.mjs"))
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .env("FIXTURES", manifest.join("tests/fixtures"))
        .env("STATE", directory.join("node"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    reference
        .stdin
        .take()
        .unwrap()
        .write_all(json!(scenarios).to_string().as_bytes())
        .unwrap();
    let output = reference.wait_with_output().unwrap();
    let expected: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| unreachable!("{}", String::from_utf8_lossy(&output.stderr)));

    for (index, scenario) in scenarios.iter().enumerate() {
        let log = directory.join("rust").join(format!("{index}.jsonl"));
        let seen = observe(scenario, &directory.join("rust"), &log).await;
        assert_eq!(
            settled(&json!(seen)),
            settled(&expected[index]["seen"]),
            "scenario {index}: {scenario}"
        );
        assert_eq!(
            json!(received(&log)),
            expected[index]["received"],
            "scenario {index}: {scenario}"
        );
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// A client written for one failure of the pipes.
fn synthetic(script: &str) -> Arc<ChatProtocol> {
    let args = vec!["-e".to_owned(), script.to_owned()];
    let launch = Launch {
        command: "node",
        args: &args,
        cwd: Path::new(env!("CARGO_MANIFEST_DIR")),
        env: &[],
    };
    Arc::new(ChatProtocol::spawn(Format::Acp, &launch).unwrap())
}

/// More than a pipe holds.
fn large(bytes: usize) -> hub_js::JsValue {
    parsed(&json!({ "text": "x".repeat(bytes) }))
}

const WAIT: Duration = Duration::from_secs(30);

#[tokio::test(flavor = "multi_thread")]
async fn closing_does_not_wait_for_a_blocked_write() {
    // It never reads its input.
    let protocol = synthetic("setInterval(() => {}, 1000)");
    let writing = protocol.clone();
    let stuck = tokio::spawn(async move { writing.request("first", large(3_000_000), WAIT).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let closed = tokio::time::timeout(Duration::from_secs(8), protocol.close()).await;
    assert!(closed.is_ok(), "close() is blocked");
    assert!(stuck.await.unwrap().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_request_does_not_cut_its_line() {
    // It reads late, answers each whole line and ends on a broken one.
    let protocol = synthetic(
        r#"setTimeout(() => require("readline").createInterface({ input: process.stdin }).on("line", (line) => {
            const packet = JSON.parse(line)
            process.stdout.write(JSON.stringify({ id: packet.id, result: packet.method }) + "\n")
        }), 1500)"#,
    );
    let limit = Duration::from_millis(500);
    let expired = protocol.request("first", large(300_000), limit).await;
    assert_eq!(expired.unwrap_err().0, "La CLI no respondió a first.");
    let answered = protocol.request("second", large(10), WAIT).await;
    assert_eq!(plain(&answered.unwrap()), json!("second"));
    protocol.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_answer_of_an_exiting_client_is_read() {
    const SCRIPT: &str = r#"process.stdin.once("data", () => {
        const chunk = JSON.stringify({ method: "session/update", params: { sessionId: "", update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "x".repeat(500) } } } }) + "\n"
        process.stdout.write(chunk.repeat(50) + JSON.stringify({ id: 1, result: "last" }) + "\n", () => process.exit(0))
    })"#;
    let mut lost = 0;
    for _ in 0..10 {
        let runs: Vec<_> = (0..6)
            .map(|_| {
                let protocol = synthetic(SCRIPT);
                tokio::spawn(async move { protocol.request("ask", large(1), WAIT).await })
            })
            .collect();
        for run in runs {
            lost += usize::from(run.await.unwrap().is_err());
        }
    }
    assert_eq!(lost, 0, "of 60 answers");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_grandchild_with_the_output_does_not_delay_the_end() {
    let args = vec!["-c".to_owned(), "sleep 8 & exit 0".to_owned()];
    let launch = Launch {
        command: "/bin/sh",
        args: &args,
        cwd: Path::new(env!("CARGO_MANIFEST_DIR")),
        env: &[],
    };
    let protocol = ChatProtocol::spawn(Format::Acp, &launch).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), protocol.closed()).await;
    assert!(ended.is_ok(), "the end waits for the grandchild");
}

#[test]
fn an_npm_install_without_node_says_so() {
    let directory = std::env::temp_dir().join(format!("hub-runtime-{}", std::process::id()));
    let package = directory.join("node_modules/@openai/codex");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("package.json"),
        r#"{"bin":{"codex":"codex.js"}}"#,
    )
    .unwrap();
    std::fs::write(package.join("codex.js"), "").unwrap();
    let search = directory.to_string_lossy().into_owned();
    let executable = chat_executable("codex", &search, Path::new("node"), true);
    let reason = missing_runtime(&executable, &search, true).unwrap();
    assert!(reason.starts_with("Falta Node.js"), "{reason}");
    std::fs::write(directory.join("node.exe"), "").unwrap();
    assert_eq!(missing_runtime(&executable, &search, true), None);
    let native = chat_executable("claude", &search, Path::new("node"), true);
    assert_eq!(missing_runtime(&native, &search, true), None);
    std::fs::remove_dir_all(directory).unwrap();
}
