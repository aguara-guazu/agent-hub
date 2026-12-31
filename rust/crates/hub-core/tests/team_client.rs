//! The team server of a turn against the one of 1.0.3. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

/// Answers one request per scripted reply and tells what it received.
fn hub(replies: Vec<(u16, &'static str)>) -> (u16, mpsc::Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        for (status, body) in replies {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let (mut head, mut length) = (Vec::new(), 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end().to_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                let kept = ["post ", "authorization:", "content-type:"];
                if kept.iter().any(|name| line.starts_with(name)) {
                    head.push(line);
                }
            }
            head.sort();
            let mut sent = vec![0; length];
            reader.read_exact(&mut sent).unwrap();
            let sent = String::from_utf8(sent).unwrap();
            tell.send(json!({ "head": head, "body": sent })).unwrap();
            let size = body.len();
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\nlocation: /elsewhere\r\ncontent-length: {size}\r\nconnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    (port, told)
}

fn replies() -> Vec<(u16, &'static str)> {
    vec![
        (200, r#"{ "items": [1.50, "ñ"], "b": null }"#),
        (200, r#"[]"#),
        (
            409,
            r#"{"detail":"Los equipos del asistente están pausados."}"#,
        ),
        (401, r#"{"message":"La ejecución del asistente terminó."}"#),
        (500, r#"{"detail":null}"#),
        (307, r#"{}"#),
    ]
}

/// One session: each request waits for its answer before the next is sent.
fn session(mut command: Command, grant: &Path, requests: &[Value]) -> Vec<Value> {
    let mut child = command
        .arg("--grant-file")
        .arg(grant)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        for line in output.lines() {
            let _ = tell.send(line.unwrap());
        }
    });
    let mut answers = Vec::new();
    for request in requests {
        writeln!(input, "{request}").unwrap();
        if request.get("id").is_some() {
            let line = told.recv_timeout(Duration::from_secs(20)).unwrap();
            answers.push(serde_json::from_str(&line).unwrap());
        }
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    answers
}

fn requests() -> Vec<Value> {
    let start = json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } });
    let mut requests = vec![
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": start }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    ];
    let call = |id: u32, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
    let team = |arguments: Value| json!({ "name": "team", "arguments": arguments });
    requests.push(call(
        2,
        team(json!({ "operation": "list", "input": { "z": 1, "a": "é" } })),
    ));
    requests.push(call(3, json!({ "name": "team" })));
    for id in 4..8 {
        requests.push(call(id, team(json!({ "operation": "status" }))));
    }
    requests.push(call(8, json!({ "name": "other", "arguments": {} })));
    requests
}

#[test]
fn the_team_tool_is_served_as_1_0_3() {
    let folder = std::env::temp_dir().join(format!("hub-team-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let reference = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../packages/memory/dist/assistants/team-client.js");
    let run = |name: &str, command: Command| {
        let (port, told) = hub(replies());
        let grant = folder.join(name);
        let url = format!("http://127.0.0.1:{port}/api/assistants/teams/call");
        let secret =
            json!({ "AGENTHUB_RESIDENT_TEAM_URL": url, "AGENTHUB_RESIDENT_TEAM_TOKEN": "tok" });
        std::fs::write(&grant, secret.to_string()).unwrap();
        let answers = session(command, &grant, &requests());
        (answers, told.try_iter().collect::<Vec<_>>())
    };
    let mut node = Command::new("node");
    node.arg(reference);
    let mut own = Command::new(env!("CARGO_BIN_EXE_agenthub-core"));
    own.arg("team-client");
    let (theirs, theirs_sent) = run("theirs", node);
    let (ours, ours_sent) = run("ours", own);
    assert_eq!(theirs_sent.len(), replies().len());
    assert_eq!(ours_sent, theirs_sent);
    assert_eq!(ours.len(), theirs.len());
    for (ours, theirs) in ours.iter().zip(&theirs) {
        assert_eq!(ours, theirs);
    }

    // Without a grant of a loopback address nothing is sent.
    for address in [
        "http://example.com/api/assistants/teams/call",
        "https://127.0.0.1/api/assistants/teams/call",
        "http://127.0.0.1/api/assistants/teams/call?x=1",
        "http://u@127.0.0.1/api/assistants/teams/call",
        "http://127.0.0.1/other",
    ] {
        let grant = folder.join("refused");
        let secret =
            json!({ "AGENTHUB_RESIDENT_TEAM_URL": address, "AGENTHUB_RESIDENT_TEAM_TOKEN": "tok" });
        std::fs::write(&grant, secret.to_string()).unwrap();
        let mut own = Command::new(env!("CARGO_BIN_EXE_agenthub-core"));
        own.arg("team-client");
        let answers = session(own, &grant, &requests()[..4]);
        let mut node = Command::new("node");
        node.arg(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../packages/memory/dist/assistants/team-client.js"),
        );
        assert_eq!(
            answers,
            session(node, &grant, &requests()[..4]),
            "{address}"
        );
    }
    std::fs::remove_dir_all(&folder).unwrap();
}
