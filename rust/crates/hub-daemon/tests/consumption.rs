//! The consumption readers against those of 1.0.x, over synthetic session files and hub.
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use hub_daemon::consumption::kiro::KiroConsumptionObserver;
use hub_daemon::consumption::{Sources, collect_consumption};
use hub_daemon::state::DaemonState;
use serde_json::{Value, json};

fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn reference() -> Command {
    let path = std::env::var_os("PATH").unwrap();
    let node = std::env::split_paths(&path)
        .map(|directory| directory.join("node"))
        .find(|candidate| candidate.is_file())
        .unwrap();
    let mut command = Command::new(node);
    command
        .arg(manifest().join("tests/fixtures/consumption-reference.mjs"))
        .env(
            "REPOSITORY",
            manifest().join("../../..").canonicalize().unwrap(),
        );
    command
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn append(path: &Path, content: &str) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(content.as_bytes()).unwrap();
}

fn lines(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

struct Hub {
    server: Child,
    origin: String,
}

impl Hub {
    fn start() -> Self {
        let mut server = reference()
            .arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut origin = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut origin)
            .unwrap();
        Self {
            server,
            origin: origin.trim().to_owned(),
        }
    }

    async fn links(&self, links: &Value) {
        let request = reqwest::Client::new().post(format!("{}/__links", self.origin));
        request.body(links.to_string()).send().await.unwrap();
    }

    async fn log(&self) -> Value {
        let body = reqwest::get(format!("{}/__log", self.origin))
            .await
            .unwrap();
        let mut log: Value = serde_json::from_slice(&body.bytes().await.unwrap()).unwrap();
        timeless(&mut log);
        log
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        drop(self.server.stdin.take());
        let _ = self.server.wait();
    }
}

fn timeless(value: &mut Value) {
    match value {
        Value::Object(entries) => {
            for (key, value) in entries {
                if key == "not_found_at" {
                    *value = json!("-");
                } else {
                    timeless(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(timeless),
        _ => {}
    }
}

fn link(cli: &str, native: &str, source: &str) -> Value {
    json!({"hub_session_id": format!("hub-{native}"), "native_session_id": native, "cli_kind": cli,
        "source": source, "file_path": null, "file_offset": 0, "scan_state": null})
}

fn links() -> Value {
    let mut recent = link("claude_code", "recent", "hook");
    recent["scan_state"] = json!({"not_found_at": "2999-01-01T00:00:00.000Z"});
    let mut old = link("claude_code", "old", "hook");
    old["scan_state"] = json!({"not_found_at": "2000-01-01T00:00:00.000Z"});
    json!([
        link("claude_code", "c1", "hook"),
        link("claude_code", "missing", "fleet_runtime"),
        link("claude_code", "ignored", "kiro_env"),
        recent,
        old,
        link("codex_cli", "x1", "fleet_runtime"),
        link("codex_cli", "many", "hook"),
    ])
}

struct Files {
    main: PathBuf,
    child: PathBuf,
    rollout: PathBuf,
}

/// The records of the first cycle.
fn populate(home: &Path) -> Files {
    let project = home.join(".claude/projects/-synthetic");
    let files = Files {
        main: project.join("c1.jsonl"),
        child: project.join("c1/subagents/agent-a.jsonl"),
        rollout: home.join(".codex/sessions/2026/01/02/rollout-2026-01-02-x1.jsonl"),
    };
    let stamp = "2026-01-02T03:04:05.000Z";
    let usage = |output: i64| {
        json!({"input_tokens": 1000, "output_tokens": output, "cache_creation_input_tokens": 200,
        "cache_creation": {"ephemeral_1h_input_tokens": 500}, "cache_read_input_tokens": 3000})
    };
    let assistant = |id: &str, content: Value, output: i64| {
        json!({"type": "assistant", "timestamp": stamp,
        "message": {"id": id, "model": "claude-x", "content": content, "usage": usage(output)}})
    };
    let user = |content: Value| json!({"type": "user", "message": {"content": content}});
    write(
        &files.main,
        &(lines(&[
            user(json!("á héllo 🙂 person")),
            assistant(
                "m1",
                json!([{"type": "thinking", "thinking": "hmm"}, {"type": "text", "text": "ok 🙂"},
                    {"type": "tool_use", "id": "t1", "name": "mcp__hub__memory", "input": {"q": "a\nb", "n": 1.5}},
                    {"type": "tool_use", "id": "t2", "name": "mcp__other__x"},
                    {"type": "tool_use", "id": "t3", "name": "Bash", "input": null}]),
                1,
            ),
            user(
                json!([{"type": "tool_result", "tool_use_id": "t1", "content": "hub result"},
                {"type": "tool_result", "tool_use_id": "t2", "content": [{"type": "text", "text": "mcp"}, {"type": "image"}]},
                {"type": "tool_result", "tool_use_id": "unknown", "content": "x".repeat(40)},
                {"type": "text", "text": "more"}]),
            ),
            assistant("m1", json!([{"type": "text", "text": "again"}]), 70),
            json!({"type": "system"}),
            json!({"isCompactSummary": true, "message": {"content": "s".repeat(400)}}),
            assistant("m2", json!([]), 5),
        ]) + "not json\n[1]\n{\"type\":\"user\",\"message\":{\"content\":\"half"),
    );
    write(
        &files.child,
        &lines(&[
            user(json!("sub task")),
            assistant("m1", json!([{"type": "text", "text": "sub"}]), 3),
        ]),
    );
    let item = |payload: Value| json!({"type": "response_item", "payload": payload});
    let record = |id: Value, ordinal: i64, input: i64| {
        json!({"type": "token_usage_record", "ordinal": ordinal, "timestamp": stamp,
        "payload": {"response_id": id, "usage": {"input_tokens": input, "cached_input_tokens": 40,
            "cache_write_input_tokens": 2, "output_tokens": 10, "reasoning_output_tokens": 7}}})
    };
    write(
        &files.rollout,
        &lines(&[
            json!({"type": "turn_context", "payload": {"model": "gpt-x"}}),
            item(json!({"type": "message", "role": "developer", "content": [{"text": "rules"}]})),
            item(json!({"type": "message", "role": "user", "content": [{"text": "please"}]})),
            record(json!("r0"), 1, 30),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"last_usage_includes_reasoning": false, "model_context_window": 272000}}}),
            item(json!({"type": "reasoning", "summary": [{"text": "think"}]})),
            item(
                json!({"type": "custom_tool_call", "name": "exec", "call_id": "a", "input": "await mcp__hub.search()"}),
            ),
            item(
                json!({"type": "function_call", "name": "exec", "call_id": "b", "arguments": "mcp__jira__x"}),
            ),
            item(
                json!({"type": "function_call", "name": "shell", "call_id": "c", "arguments": {"cmd": ["ls"]}}),
            ),
            item(json!({"type": "custom_tool_call_output", "call_id": "a", "output": "one"})),
            item(
                json!({"type": "function_call_output", "call_id": "b", "output": [{"text": "two!"}]}),
            ),
            item(json!({"type": "function_call_output", "call_id": "c", "output": {"code": 0}})),
            item(json!({"type": "function_call_output", "call_id": "zz"})),
            record(json!("r1"), 2, 500),
            record(json!("r1"), 3, 900),
            record(Value::Null, 4, 100),
        ]),
    );
    let mut many = Vec::new();
    for number in 0..1201 {
        many.push(record(json!(format!("r{number}")), number, 100));
    }
    write(&home.join(".codex/sessions/other-many.jsonl"), "");
    write(
        &home.join(".codex/sessions/2026/rollout-a-many.jsonl"),
        &lines(&many),
    );
    files
}

/// The changes of the second and third cycles.
fn grow(files: &Files, round: usize) {
    let more = |id: &str| {
        json!({"type": "assistant", "message": {"id": id, "content": [], "usage": {"input_tokens": 9, "output_tokens": 1}},
        "timestamp": "2026-01-03T00:00:00Z"})
    };
    let record = json!({"type": "token_usage_record", "timestamp": "2026-01-03T00:00:00Z",
        "payload": {"usage": {"input_tokens": 5, "output_tokens": 1}}});
    if round == 1 {
        append(&files.main, &format!(" line\"}}}}\n{}\n", more("m3")));
        append(&files.child, &format!("{}\n", more("s2")));
        append(&files.rollout, &format!("{record}\n{record}\n"));
    } else if round == 3 {
        // Only the state of a subagent changes, with nothing to report.
        let said = json!({"type": "user", "message": {"content": "more work"}});
        append(&files.child, &format!("{said}\n"));
    } else if round == 2 {
        // Shorter than its offset: it was replaced.
        write(&files.main, &format!("{}\n", more("m4")));
        write(&files.rollout, &format!("{record}\n"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cycles_as_in_1_0_x() {
    let base = std::env::temp_dir().join(format!("hub-consumption-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let root = hub_js::path::realpath_sync(&base).unwrap();
    let home = root.join("home");
    let hub = Hub::start();
    let state = root.join("state");
    write(
        &state.join("credentials.json"),
        &json!({"control_plane_url": hub.origin, "machine_id": "m", "token": "machine-token"})
            .to_string(),
    );
    for (cli, tool) in [
        ("claude_code", "usage_status"),
        ("codex_cli", "usage_status"),
        ("kiro", "usage_status"),
    ] {
        write(
            &state.join(format!("snapshots/agent-{cli}.json")),
            &json!({"cli_kind": cli, "servers": [{"tools": [{"name": tool}]}]}).to_string(),
        );
    }
    // Rounds: a full read, nothing new, more lines, only a subagent, replaced files.
    let rounds = [0, 0, 1, 3, 2];

    let mut expected = Vec::new();
    let files = populate(&home);
    hub.links(&links()).await;
    for round in rounds {
        grow(&files, round);
        let status = reference()
            .arg("collect")
            .arg(&state)
            .env("HOME", &home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .status()
            .unwrap();
        assert!(status.success());
        expected.push(hub.log().await);
    }
    assert!(expected[0].to_string().len() > 10_000);

    std::fs::remove_dir_all(&home).unwrap();
    let files = populate(&home);
    hub.links(&links()).await;
    let sources = Sources {
        home: home.clone(),
        claude_dir: None,
        codex_dir: None,
    };
    let daemon = DaemonState::new(&state);
    for (number, round) in rounds.into_iter().enumerate() {
        grow(&files, round);
        collect_consumption(&daemon, &sources).await;
        let found = hub.log().await;
        let (found, expected) = (
            found.as_array().unwrap(),
            expected[number].as_array().unwrap(),
        );
        assert_eq!(found.len(), expected.len(), "cycle {number}");
        for (found, expected) in found.iter().zip(expected) {
            assert_eq!(found, expected, "cycle {number}");
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_kiro_observer_as_in_1_0_x() {
    let update =
        |meta: Value| json!({"sessionUpdate": "session_info_update", "_meta": {"kiro": meta}});
    let turn = json!({"kind": "turn_completion", "promptTurnSummaries": [{"unit": "credit", "usage": 1.5}],
        "usage": {"inputTokens": 10, "outputTokens": 2}});
    let updates = json!([
        {"sessionUpdate": "agent_message_chunk"},
        update(json!({"kind": "context_usage", "usagePercentage": 12.5})),
        update(turn),
        update(json!({"kind": "other"})),
        update(json!({"kind": "context_usage"})),
        update(json!({"kind": "context_usage"})),
        {"sessionUpdate": 3},
    ]);
    let mut child = reference()
        .arg("kiro")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = updates.to_string();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();

    let mut observer = KiroConsumptionObserver::new("h", "n", Some("m"));
    let (mut events, mut warnings) = (Vec::new(), Vec::new());
    for update in updates.as_array().unwrap() {
        match observer.observe(update) {
            Ok(event) => events.extend(event),
            Err(reason) => warnings.push(reason),
        }
    }
    let mut found = json!({"events": serde_json::to_value(events).unwrap(), "warnings": warnings});
    let mut expected = expected;
    for side in [&mut found, &mut expected] {
        for event in side["events"].as_array_mut().unwrap() {
            event["occurred_at"] = json!("-");
        }
    }
    assert!(!expected["events"].as_array().unwrap().is_empty());
    // Compared as JavaScript writes them: `1` and `1.0` are one number.
    let text = |value: &Value| hub_js::stringify(&hub_js::parse(&value.to_string()).unwrap());
    assert_eq!(text(&found), text(&expected));
}

#[tokio::test]
async fn the_cycle_starts_without_the_lease_folders_of_1_0() {
    let directory = std::env::temp_dir().join(format!("hub-leases-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let folder = directory.join("usage-consumption");
    std::fs::create_dir_all(folder.join("agent-1.lock")).unwrap();
    let state = hub_daemon::state::DaemonState::new(&directory);
    let sources = hub_daemon::consumption::Sources {
        home: directory.clone(),
        claude_dir: None,
        codex_dir: None,
    };
    let (_stop, mut stopped) = tokio::sync::watch::channel(true);
    for _ in 0..2 {
        hub_daemon::consumption::run_consumption_collectors(&state, &sources, &mut stopped).await;
        assert!(!folder.exists());
    }
    std::fs::remove_dir_all(&directory).unwrap();
}
