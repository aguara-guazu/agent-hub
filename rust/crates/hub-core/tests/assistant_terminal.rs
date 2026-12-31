//! The terminal of the assistants against 1.0.3, through the host of the programs: how each client
//! is started, what it is told and what is made of its output. Needs `node` and the compiled
//! packages.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use hub_js::{JsValue, stringify};
use hub_memory::assistants::cli_terminal::CliTerminal;
use hub_memory::assistants::terminal::{Terminal, TerminalInput};
use hub_memory::{Cancel, Error};
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn node_folder() -> String {
    let found = Command::new("node")
        .args(["-p", "require('node:path').dirname(process.execPath)"])
        .output()
        .unwrap();
    String::from_utf8(found.stdout).unwrap().trim().to_owned()
}

fn schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
        "properties": { "reply": { "type": "string", "minLength": 1 } },
        "required": ["reply"], "additionalProperties": false,
    })
}

fn input(provider: &str, cwd: &Path, changes: Value) -> Value {
    let mut input = json!({
        "provider": provider, "model": "m1", "effort": "high", "cwd": cwd, "prompt": "Pregunta",
        "schema": schema(), "session": null, "env": {}, "readTools": [],
    });
    for (name, value) in changes.as_object().unwrap() {
        input[name] = value.clone();
    }
    input
}

fn turns(cwd: &Path) -> Vec<Value> {
    let mut turns: Vec<Value> = Vec::new();
    let mut add = |provider: &str, changes: Value, script: Value| {
        turns.push(json!({ "input": input(provider, cwd, changes), "script": script }));
    };
    let result = |extra: Value| {
        let mut result = json!({ "type": "result", "subtype": "success", "session_id": "s1", "usage": { "input_tokens": 3, "cache_read_input_tokens": 4, "cache_creation_input_tokens": 5, "output_tokens": 6 } });
        for (name, value) in extra.as_object().unwrap() {
            result[name] = value.clone();
        }
        result
    };
    let answered = result(json!({ "structured_output": { "reply": "sí" } }));
    add(
        "claude_code",
        json!({ "readTools": ["search", "no valid!"] }),
        json!({ "lines": ["notice", "\u{1b}[32m{\"type\":\"assistant\"}\u{1b}[0m", answered] }),
    );
    add(
        "claude_code",
        json!({ "effort": "", "session": "s1" }),
        json!({ "lines": [result(json!({ "result": "antes\n```json\n{\"reply\":\"a\"}\n```\n```\n{\"reply\":\"b\"}\n```" }))] }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "lines": [result(json!({ "result": "  En prosa  " }))] }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "lines": [result(json!({ "result": "{roto" }))] }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "lines": [result(json!({ "structured_output": { "reply": "" } }))] }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "lines": [result(json!({ "structured_output": { "reply": "a", "extra": 1 } }))] }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "lines": [{ "type": "assistant", "error": "authentication_failed" }], "code": 1 }),
    );
    add(
        "claude_code",
        json!({ "session": "s9" }),
        json!({ "stderr": "No conversation found with session ID s9", "code": 1 }),
    );
    add(
        "claude_code",
        json!({ "session": "s9" }),
        json!({ "lines": [{ "type": "user" }], "stderr": "Session s9 not found", "code": 1 }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "lines": [result(json!({ "is_error": true, "result": "rate limit reached" }))] }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "stderr": "Invalid schema for response_format", "code": 1 }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "stderr": "Please run claude login", "code": 1 }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "stderr": "unknown model m1", "code": 1 }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "stderr": "algo", "code": 3 }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "lines": [answered.clone()], "code": 3 }),
    );
    add(
        "claude_code",
        json!({ "session": "s2" }),
        json!({ "lines": [answered.clone()] }),
    );
    add(
        "claude_code",
        json!({}),
        json!({ "lines": [answered.clone()], "hang": true }),
    );
    add("claude_code", json!({ "model": "-x" }), json!({}));
    add("claude_code", json!({ "effort": "a b" }), json!({}));
    add("claude_code", json!({ "cwd": "relative" }), json!({}));
    add("claude_code", json!({ "session": "no valid" }), json!({}));

    // Lines that only `JSON.parse` and the control sequences of Node read.
    let raw = |prefix: &str, field: &str| {
        format!(
            "{prefix}{{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"s1\",{field}}}"
        )
    };
    let deep = format!("\"deep\":{}{}", "[".repeat(200), "]".repeat(200));
    for line in [
        raw("", r#""structured_output":{"reply":"corte \ud83d"}"#),
        raw("", r#""result":"{\"reply\":\"corte \\ud83d\"}""#),
        raw(
            "\u{1b}]0;t\u{1b}\\",
            r#""structured_output":{"reply":"st"}"#,
        ),
        raw("\u{1b}]0;t\u{9c}", r#""structured_output":{"reply":"c1"}"#),
        raw(
            "\u{1b}[s\u{1b}[u",
            r#""structured_output":{"reply":"cursor"}"#,
        ),
        raw(
            "",
            &format!(r#"{deep},"structured_output":{{"reply":"hondo"}}"#),
        ),
    ] {
        add("claude_code", json!({}), json!({ "lines": [line] }));
    }

    let thread = json!({ "type": "thread.started", "thread_id": "t1" });
    let message = json!({ "type": "item.completed", "item": { "type": "agent_message", "text": "{\"reply\":\"c\"}" } });
    let completed =
        json!({ "type": "turn.completed", "usage": { "input_tokens": 1, "output_tokens": 2 } });
    add(
        "codex_cli",
        json!({}),
        json!({ "lines": [thread, message, completed] }),
    );
    add(
        "codex_cli",
        json!({ "session": "t1", "effort": "" }),
        json!({ "lines": [{ "type": "error", "message": "reintento" }, message, completed] }),
    );
    add(
        "codex_cli",
        json!({}),
        json!({ "lines": [thread, { "type": "turn.failed", "error": { "message": "insufficient_quota" } }] }),
    );
    add(
        "codex_cli",
        json!({}),
        json!({ "lines": [thread, message] }),
    );
    add(
        "codex_cli",
        json!({}),
        json!({ "lines": [thread, { "type": "turn.failed", "error": { "message": "algo" } }, message, completed] }),
    );

    let finished = |data: Value| json!({ "type": "runFinished", "data": data });
    let done = json!({ "sessionId": "k1", "status": "success", "stopReason": "end_turn", "finalText": "{\"reply\":\"k\"}" });
    add(
        "kiro",
        json!({ "session": "k1" }),
        json!({ "lines": [{ "type": "runStarted", "data": {} }, finished(done.clone())] }),
    );
    let mut cut = done.clone();
    cut["finalTextTruncated"] = json!(true);
    add(
        "kiro",
        json!({ "effort": "" }),
        json!({ "lines": [finished(cut)] }),
    );
    let mut unfinished = done.clone();
    unfinished["stopReason"] = json!("max_tokens");
    add(
        "kiro",
        json!({}),
        json!({ "lines": [finished(unfinished)] }),
    );
    add(
        "kiro",
        json!({}),
        json!({ "lines": [{ "type": "runError", "data": { "message": "not logged in" } }] }),
    );

    let text = |text: &str| json!({ "type": "text", "sessionID": "o1", "part": { "text": text } });
    let step = |reason: &str| json!({ "type": "step_finish", "sessionID": "o1", "part": { "reason": reason, "tokens": { "input": 1, "output": 2, "cache": { "read": 3, "write": 4 } } } });
    let start = json!({ "type": "step_start", "sessionID": "o1" });
    add(
        "opencode",
        json!({ "session": "o1" }),
        json!({ "lines": [start, text("fuera"), step("tool-calls"), start, text("{\"reply\":"), text("\"o\"}"), step("stop")] }),
    );
    add(
        "opencode",
        json!({}),
        json!({ "lines": [{ "type": "error", "sessionID": "o1", "error": { "data": { "message": "usage limit" } } }] }),
    );

    let team = json!({ "AGENTHUB_RESIDENT_TEAM_NODE": "/usr/bin/node", "AGENTHUB_RESIDENT_TEAM_CLI": "/opt/bridge.js", "AGENTHUB_RESIDENT_TEAM_URL": "http://127.0.0.1:1", "AGENTHUB_RESIDENT_TEAM_TOKEN": "synthetic" });
    add(
        "claude_code",
        json!({ "env": team, "readTools": ["search"] }),
        json!({ "lines": [answered.clone()] }),
    );
    add(
        "codex_cli",
        json!({ "env": team }),
        json!({ "lines": [thread, message, completed] }),
    );
    add(
        "opencode",
        json!({ "env": team }),
        json!({ "lines": [text("{\"reply\":\"o\"}"), step("stop")] }),
    );
    let mut merged = team.clone();
    merged["OPENCODE_CONFIG_CONTENT"] =
        json!("{\"mcp\":{\"other\":{\"type\":\"local\"}},\"theme\":\"x\"}");
    add(
        "opencode",
        json!({ "env": merged.clone() }),
        json!({ "lines": [text("{\"reply\":\"o\"}"), step("stop")] }),
    );
    merged["OPENCODE_CONFIG_CONTENT"] = json!("{ // jsonc\n}");
    add(
        "opencode",
        json!({ "env": merged }),
        json!({ "lines": [text("{\"reply\":\"o\"}"), step("stop")] }),
    );
    add(
        "claude_code",
        json!({ "env": { "AGENTHUB_RESIDENT_TEAM_URL": "u" } }),
        json!({}),
    );
    add(
        "claude_code",
        json!({ "env": { "KEPT": "turno", "AGENTHUB_OWN": "x", "KIRO_API_KEY": "synthetic" } }),
        json!({ "lines": [answered.clone()] }),
    );
    add(
        "kiro",
        json!({ "env": { "KIRO_API_KEY": "synthetic" } }),
        json!({ "lines": [finished(done)] }),
    );

    let reply = |id: u8, result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
    let update = |session: &str, update: Value| json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": session, "update": update } });
    let chunk = |session: &str, text: &str| {
        update(
            session,
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }),
        )
    };
    let permission = |id: u8, session: &str, meta: Value| json!({ "jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": { "sessionId": session, "_meta": meta, "options": [{ "kind": "allow_always", "optionId": "a" }, { "kind": "allow_once", "optionId": "o" }] } });
    let tool = json!({ "mcpToolIdentity": { "serverName": "resident_team", "toolName": "team" } });
    let other = json!({ "mcpToolIdentity": { "serverName": "hub", "toolName": "team" } });
    let prompted = vec![
        chunk("u1", "antes"),
        update("u1", json!({ "sessionUpdate": "tool_call" })),
        permission(10, "u1", tool.clone()),
        permission(11, "u1", other),
        permission(12, "zz", tool.clone()),
        json!({ "jsonrpc": "2.0", "id": 13, "method": "fs/read", "params": {} }),
        chunk("zz", "ajeno"),
        chunk("u1", "{\"reply\":\"acp\"}"),
    ];
    let v2 = json!({ "initialize": [reply(0, json!({ "agentCapabilities": { "loadSession": true } }))], "session/new": [permission(9, "u1", tool.clone()), reply(1, json!({ "sessionId": "u1" }))], "session/load": [reply(1, json!({}))], "session/prompt": prompted, "reply 13": [reply(4, json!({ "stopReason": "end_turn", "usage": { "inputTokens": 7, "outputTokens": 8 } }))] });
    add("kiro", json!({ "env": team }), json!({ "acp": v2 }));
    add(
        "kiro",
        json!({ "env": team, "session": "u1" }),
        json!({ "acp": v2 }),
    );
    add(
        "kiro",
        json!({ "env": team, "session": "u1" }),
        json!({ "acp": { "initialize": [reply(0, json!({}))] } }),
    );
    add(
        "kiro",
        json!({ "env": team }),
        json!({ "acp": { "initialize": [json!({ "jsonrpc": "2.0", "id": 0, "error": { "message": "authentication_error" } })] } }),
    );

    let options = |model: &str, effort: &str| json!({ "sessionId": "sess_1", "configOptions": [{ "id": "model", "currentValue": model, "options": [{ "value": "m1" }, { "value": "m0" }] }, { "id": "effortLevel", "currentValue": effort, "options": [{ "value": "high" }, { "value": "low" }] }] });
    let envelope = json!({ "kiro": { "mcpTool": { "version": 1, "identity": { "serverName": "resident_team", "toolName": "team" } } } });
    let v3 = json!({
        "initialize": [reply(0, json!({ "agentCapabilities": { "loadSession": true } }))],
        "session/load": [reply(1, options("m0", "low"))],
        "session/set_config_option": [reply(2, options("m1", "low"))],
        "session/prompt": [permission(10, "sess_1", envelope.clone()), permission(11, "sess_1", tool)],
        "reply 11": [chunk("sess_1", "{\"reply\":\"v3\"}"), reply(4, json!({ "stopReason": "end_turn" }))],
    });
    // The second change of configuration answers with the id of its own request.
    let mut v3_both = v3.clone();
    v3_both["session/set_config_option"] = json!([
        reply(2, options("m1", "low")),
        reply(3, options("m1", "high"))
    ]);
    add(
        "kiro",
        json!({ "env": team, "session": "sess_1", "effort": "" }),
        json!({ "acp": v3 }),
    );
    add(
        "kiro",
        json!({ "env": team, "session": "sess_1" }),
        json!({ "acp": v3_both }),
    );
    // A permission asked before the prompt of the turn was sent.
    let mut early = v3.clone();
    early["session/set_config_option"] = json!([
        permission(8, "sess_1", envelope.clone()),
        reply(2, options("m1", "low"))
    ]);
    add(
        "kiro",
        json!({ "env": team, "session": "sess_1", "effort": "" }),
        json!({ "acp": early }),
    );
    add(
        "kiro",
        json!({ "env": team, "session": "sess_1", "model": "absent" }),
        json!({ "acp": v3 }),
    );
    turns
}

async fn ours(programs: &Path, environment: &Value, turns: &[Value]) -> Vec<Value> {
    let pairs = environment.as_object().unwrap();
    let terminal = CliTerminal {
        host: vec![
            env!("CARGO_BIN_EXE_agenthub-core").into(),
            "cli-host".into(),
        ],
        home: programs.to_owned(),
        environment: Some(
            pairs
                .iter()
                .map(|(name, value)| (name.into(), OsString::from(value.as_str().unwrap())))
                .collect(),
        ),
    };
    let record = programs.join("record.json");
    let mut lines = Vec::new();
    for turn in turns {
        let script = serde_json::to_vec(&turn["script"]).unwrap();
        std::fs::write(programs.join("script.json"), script).unwrap();
        let _ = std::fs::remove_file(&record);
        let asked = &turn["input"];
        let text = |name: &str| asked[name].as_str().unwrap().to_owned();
        let expected = JsValue::from(&asked["schema"]);
        assert!(stringify(&expected).contains("reply"));
        let input = TerminalInput {
            provider: text("provider"),
            model: text("model"),
            effort: text("effort"),
            cwd: text("cwd").into(),
            prompt: text("prompt"),
            schema: expected,
            accepts: Arc::new(|value: &JsValue| {
                let value = value.to_serde();
                let fields = value.as_object();
                fields.is_some_and(|fields| fields.len() == 1)
                    && value["reply"].as_str().is_some_and(|r| !r.is_empty())
            }),
            session: asked["session"].as_str().map(str::to_owned),
            env: asked["env"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_owned()))
                .collect(),
            read_tools: asked["readTools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap().to_owned())
                .collect(),
        };
        let answer = match terminal.run(input, &Cancel::never()).await {
            Ok(answer) => json!({
                "value": answer.value.to_serde(), "session": answer.session,
                "input": answer.input_tokens, "output": answer.output_tokens,
            }),
            Err(Error::Refused(error)) => json!({
                "error": error.message, "code": error.code, "transient": error.transient,
            }),
            Err(error) => json!({ "error": error.to_string() }),
        };
        let ran = std::fs::read(&record).ok();
        let ran: Option<Value> = ran.map(|bytes| serde_json::from_slice(&bytes).unwrap());
        lines.push(json!({ "answer": answer, "ran": ran }));
    }
    lines
}

/// Numbers compare by value.
fn normal(value: &Value) -> Value {
    match value {
        Value::Number(number) => json!(number.as_f64()),
        Value::Array(items) => Value::Array(items.iter().map(normal).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(name, value)| (name.clone(), normal(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn turns_of_the_terminal_match() {
    let folder = std::env::temp_dir().join(format!("hub-terminal-{}", uuid_like()));
    let (programs, work) = (folder.join("programs"), folder.join("work"));
    std::fs::create_dir_all(&programs).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let (programs, work) = (
        programs.canonicalize().unwrap(),
        work.canonicalize().unwrap(),
    );
    // Every client is the stand-in: the ones of the person are never found first.
    for name in ["claude", "codex", "kiro-cli", "opencode"] {
        let program = programs.join(name);
        std::fs::copy(fixtures().join("assistant-terminal-cli.cjs"), &program).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}:/usr/bin:/bin", programs.display(), node_folder());
    let environment = json!({
        "PATH": path, "HOME": programs, "CLAUDECODE": "1", "CLAUDE_CODE_EFFORT_LEVEL": "low",
        "ORCA_OWN": "x", "AGENTHUB_OWN": "x", "ELECTRON_RUN_AS_NODE": "1", "KEPT": "propio",
    });
    let turns = turns(&work);
    let file = folder.join("steps.json");
    let steps = json!({ "environment": environment, "turns": turns });
    std::fs::write(&file, serde_json::to_vec(&steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-terminal-reference.mjs"))
        .arg(&file)
        .arg(&programs)
        .env("REPOSITORY", fixtures().join("../../../../.."))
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
        .map(|line| hub_js::parse(line).unwrap().to_serde())
        .collect();
    let ours = ours(&programs, &environment, &turns).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        let turn = &turns[at];
        assert_eq!(normal(ours), normal(expected), "turn {at}: {turn}");
    }
    assert_eq!(ours.len(), expected.len());
}

fn uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}
