//! Hooks and broker client against the daemon of 1.0.2. Needs `node` and `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use hub_daemon::chat::client::{NativeChatClient, PriorityForm, Transport};
use hub_daemon::chat::hook::{HookCall, HookHost, HookReply, local_chat_hook};
use hub_daemon::state::{Credentials, DaemonState};
use serde_json::{Value, json};
use tokio::sync::watch;

fn node(argument: &str, state: &Path) -> Command {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut command = Command::new("node");
    command
        .arg(manifest.join("tests/fixtures/chat-reference.mjs"))
        .arg(argument)
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .env("STATE", state);
    command
}

fn parsed(value: &Value) -> hub_js::JsValue {
    hub_js::parse(&value.to_string()).unwrap()
}

fn plain(value: &hub_js::JsValue) -> Value {
    serde_json::from_str(&hub_js::stringify(value)).unwrap()
}

fn observed_reply(reply: &HookReply) -> Value {
    let mut found = serde_json::Map::new();
    if let Some(output) = &reply.output {
        found.insert("output".into(), plain(output));
    }
    if let Some(text) = &reply.text {
        found.insert("text".into(), json!(text));
    }
    if let Some(error) = &reply.error {
        found.insert("error".into(), json!(error));
    }
    if let Some(code) = reply.code {
        found.insert("code".into(), json!(code));
    }
    Value::Object(found)
}

async fn log(origin: &str) -> Value {
    let response = reqwest::get(format!("{origin}/__log")).await.unwrap();
    serde_json::from_str(&response.text().await.unwrap()).unwrap()
}

#[tokio::test]
async fn hooks_and_client_match_the_reference() {
    let directory = std::env::temp_dir().join(format!("hub-chat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let output = node("observe", &directory.join("node")).output().unwrap();
    let reference: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| unreachable!("{}", String::from_utf8_lossy(&output.stderr)));
    let mut broker = node("serve", &directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut origin = String::new();
    BufReader::new(broker.stdout.take().unwrap())
        .read_line(&mut origin)
        .unwrap();
    let origin = origin.trim();
    let state = DaemonState::new(directory.join("rust"));
    state
        .save_credentials(&Credentials {
            control_plane_url: format!("{origin}/base?q=1"),
            machine_id: "m".into(),
            user_email: "synthetic@example.invalid".into(),
            token: "synthetic-token".into(),
        })
        .unwrap();
    let save = |name: &str| {
        let mut snapshot = reference["snapshots"][name].clone();
        snapshot["agent_instance_id"] = json!("agent-1");
        state.save_snapshot(&parsed(&snapshot)).unwrap();
    };

    let cases = reference["cases"].as_array().unwrap();
    assert!(cases.len() > 80);
    for (index, case) in cases.iter().enumerate() {
        save(case["snapshot"].as_str().unwrap());
        let env = |name: &str| case["env"][name].as_str().map(str::to_owned);
        let host = HookHost {
            env: &env,
            cwd: "/synthetic/repo".into(),
            parent_pid: std::process::id(),
            windows: false,
        };
        let raw = parsed(&case["raw"]);
        let call = HookCall {
            agent_id: "agent-1",
            cli_kind: case["kind"].as_str().unwrap(),
            raw: &raw,
            event: case["override"].as_str(),
            observed_at: "2026-01-01T00:00:00.000Z",
        };
        let reply = local_chat_hook(&state, &call, &host, &|_| {})
            .await
            .unwrap();
        let expected = &reference["results"][index];
        assert_eq!(observed_reply(&reply), expected["reply"], "{case}");
        assert_eq!(log(origin).await, expected["log"], "{case}");
    }

    save("full");
    let client = |native: &str, transport| {
        NativeChatClient::new(
            &state,
            "agent-1",
            native,
            "/synthetic/repo",
            transport,
            None,
        )
        .unwrap()
    };
    let listener = client("delivery:client", Transport::AcpPrompt);
    let (stop, mut stopped) = watch::channel(false);
    let mut delivered = Vec::new();
    listener
        .listen(&mut stopped, true, |text| {
            delivered.push(text);
            stop.send_replace(true);
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    let mut errors = Vec::new();
    for native in ["rejected:client", "gone:client"] {
        let refused = client(native, Transport::TuiPrompt).send("Stop").await;
        errors.push(refused.unwrap_err().to_string());
    }
    let expected = &reference["client"];
    assert_eq!(json!(listener.key), expected["key"]);
    let contexts = [
        PriorityForm::Full,
        PriorityForm::Reminder,
        PriorityForm::None,
    ]
    .map(|form| listener.context(form));
    assert_eq!(json!(contexts), expected["contexts"]);
    assert_eq!(json!(listener.priority_order()), expected["order"]);
    assert_eq!(json!(delivered), expected["delivered"]);
    assert_eq!(json!(errors), expected["errors"]);
    let mut requests = log(origin).await;
    let mut wanted = expected["log"].clone();
    for entry in requests
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .chain(wanted.as_array_mut().unwrap())
    {
        // The start of the listener is its own clock reading.
        entry["body"]["watch_started"] = Value::Null;
    }
    assert_eq!(requests, wanted);

    drop(broker.stdin.take());
    let _ = broker.wait();
    std::fs::remove_dir_all(&directory).unwrap();
}
