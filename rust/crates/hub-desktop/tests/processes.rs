//! The supervisor and the session against `supervisor.ts` and `session.ts` of 1.0.3.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Scratch, command, reference};
use hmac::{Hmac, Mac};
use hub_contracts::Secret;
use hub_contracts::core::UpgradeStatus;
use hub_desktop::BoxFuture;
use hub_desktop::command::System;
#[cfg(unix)]
use hub_desktop::command::{Limited, Runner as _};
use hub_desktop::environment::{PortDecision, choose_port};
use hub_desktop::process_identity::{self, Identity};
use hub_desktop::session::{
    Call, Core, Login, Method, SessionCore, Upgrading, wait_for_desktop_session,
};
use hub_desktop::stored_pdf::Files as _;
use hub_desktop::supervisor::{Event, Hold, Options, Supervisor};
use hub_js::JsValue;
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn record(trace: &Arc<Mutex<(Vec<String>, Vec<String>)>>) -> hub_desktop::supervisor::Listener {
    let trace = trace.clone();
    Arc::new(move |event| {
        let mut trace = trace.lock().unwrap();
        match event {
            Event::State(state) => trace.0.push(format!("state {}", state.name())),
            Event::Exit { code, signal } => trace.0.push(format!(
                "exit {} {}",
                code.map_or_else(|| "-".to_owned(), |code| code.to_string()),
                signal.as_deref().unwrap_or("-")
            )),
            Event::Error(error) => trace.0.push(format!("error {error}")),
            Event::Log(line) => trace.1.push(line.clone()),
        }
    })
}

async fn supervise(scenario: &Value) -> Value {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let mut options = Options::new(
        text(&scenario["command"]).into(),
        scenario["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|argument| text(argument).into())
            .collect(),
    );
    let variables: Vec<_> = scenario["env"]
        .as_object()
        .map(|env| {
            env.iter()
                .map(|(name, value)| (name.clone(), value.as_str().map(Into::into)))
                .collect()
        })
        .unwrap_or_default();
    options.environment = Arc::new(move || variables.clone());
    let millis = |name: &str| {
        scenario["options"][name]
            .as_u64()
            .map(Duration::from_millis)
    };
    options.restart_backoff = millis("restartBackoffMs").unwrap_or(options.restart_backoff);
    options.restart_window = millis("restartWindowMs").unwrap_or(options.restart_window);
    options.stop_grace = millis("stopGraceMs").unwrap_or(options.stop_grace);
    if let Some(most) = scenario["options"]["maxRestarts"].as_u64() {
        options.max_restarts = u32::try_from(most).unwrap();
    }
    let trace = Arc::new(Mutex::default());
    let supervisor = Supervisor::new(options, record(&trace));
    let mut hold: Option<Hold> = None;
    for step in scenario["steps"].as_array().unwrap() {
        let value = &step[1];
        match step[0].as_str().unwrap() {
            "start" => supervisor.start(),
            "stop" => supervisor.stop().await,
            "hold" => hold = Some(supervisor.hold()),
            "release" => hold.take().unwrap().release(),
            "sleep" => tokio::time::sleep(Duration::from_millis(value.as_u64().unwrap())).await,
            "state" => {
                while supervisor.state().name() != value.as_str().unwrap() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            "log" => {
                let wanted = text(value);
                while !trace.lock().unwrap().1.contains(&wanted) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            other => panic!("unknown step {other}"),
        }
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (events, mut logs) = trace.lock().unwrap().clone();
    logs.sort();
    json!({ "events": events, "logs": logs })
}

#[tokio::test(flavor = "multi_thread")]
async fn supervises_as_the_reference() {
    // The same program for a shell and, where there is none, for Node.
    let program = |script: &str, node: &str, options: Value, steps: Value| {
        let (command, args) = match cfg!(windows) {
            true => ("node.exe", ["-e", node]),
            false => ("/bin/sh", ["-c", script]),
        };
        json!({ "command": command, "args": args, "options": options, "steps": steps })
    };
    let fast = json!({ "restartBackoffMs": 10, "maxRestarts": 2, "stopGraceMs": 300 });
    let until_failed = json!([["start"], ["state", "failed"]]);
    let mut named = program(
        "echo \"$FOO $AGENTHUB_STDIN_LIFELINE ${CARGO_MANIFEST_DIR-unset}\"; printf 'a\\r\\nb\\n\\n  \\nlast'; echo err >&2",
        "const { FOO, AGENTHUB_STDIN_LIFELINE: line, CARGO_MANIFEST_DIR = 'unset' } = process.env; process.stdout.write(`${FOO} ${line} ${CARGO_MANIFEST_DIR}\\na\\r\\nb\\n\\n  \\nlast`); console.error('err')",
        json!({ "maxRestarts": 0 }),
        json!([["start"], ["state", "failed"]]),
    );
    // Cargo gives this one to the tests, so both sides inherit it.
    named["env"] = json!({ "FOO": "bar", "CARGO_MANIFEST_DIR": null });
    let cases = [
        named,
        program(
            "echo out; exit 3",
            "console.log('out'); process.exitCode = 3",
            fast.clone(),
            until_failed.clone(),
        ),
        program(
            "kill -9 $$",
            "process.kill(process.pid, 'SIGKILL')",
            fast.clone(),
            until_failed.clone(),
        ),
        json!({ "command": if cfg!(windows) { "C:\\nonexistent\\core.exe" } else { "/nonexistent/core" }, "args": [], "options": fast, "steps":
            [["start"], ["state", "failed"], ["stop"]] }),
        program(
            "echo ready; cat >/dev/null; echo bye",
            "console.log('ready'); process.stdin.resume().on('end', () => console.log('bye'))",
            fast.clone(),
            json!([["start"], ["log", "ready"], ["start"], ["stop"], ["stop"]]),
        ),
        // It ignores the termination, so only the forced kill of `stop` ends it early; the
        // count ends it when the test is cut before that.
        program(
            "trap '' TERM; echo ready; i=0; while [ $i -lt 1500 ]; do sleep 0.02; i=$((i+1)); done",
            "console.log('ready'); setTimeout(() => {}, 30000)",
            fast.clone(),
            json!([["start"], ["log", "ready"], ["stop"]]),
        ),
        program(
            "echo ready; exec sleep 0.2",
            "console.log('ready'); setTimeout(() => {}, 200)",
            fast.clone(),
            json!([
                ["start"],
                ["hold"],
                ["log", "ready"],
                ["state", "restarting"],
                ["sleep", 100],
                ["release"],
                ["state", "running"],
                ["stop"]
            ]),
        ),
        // Nothing was waiting for the hold to be released.
        program(
            "echo ready; cat >/dev/null",
            "console.log('ready'); process.stdin.resume()",
            fast.clone(),
            json!([
                ["start"],
                ["log", "ready"],
                ["hold"],
                ["release"],
                ["sleep", 200],
                ["stop"]
            ]),
        ),
        program(
            "exit 1",
            "process.exitCode = 1",
            json!({ "restartBackoffMs": 10_000, "stopGraceMs": 100 }),
            json!([["start"], ["state", "restarting"], ["stop"]]),
        ),
        program(
            "echo ready; exec sleep 0.3",
            "console.log('ready'); setTimeout(() => {}, 300)",
            json!({ "restartBackoffMs": 10, "maxRestarts": 1, "restartWindowMs": 100 }),
            json!([["start"], ["sleep", 1000], ["stop"]]),
        ),
    ];
    let expected = reference(&json!({ "mode": "supervisor", "cases": cases }));
    let expected = expected.as_array().unwrap();
    assert_eq!(expected.len(), cases.len());
    for (number, (scenario, expected)) in cases.iter().zip(expected).enumerate() {
        let mut found = supervise(scenario).await;
        let mut expected = expected.clone();
        // The number of runs of a child that is restarted until the time ends depends on the clock.
        if scenario["steps"][1] == json!(["sleep", 1000]) {
            for side in [&mut found, &mut expected] {
                let events = side["events"].as_array_mut().unwrap();
                assert!(
                    events.iter().all(|event| event != "state failed"),
                    "{events:?}"
                );
                events.truncate(6);
                side["logs"].as_array_mut().unwrap().dedup();
            }
        }
        // The second run may be stopped before its first line is read.
        if scenario["steps"][3] == json!(["state", "restarting"]) {
            for side in [&mut found, &mut expected] {
                side["logs"].as_array_mut().unwrap().dedup();
            }
        }
        // Node names the failure of a start after it took the child as running.
        if number == 3 {
            let events = expected["events"].as_array_mut().unwrap();
            events.retain(|event| event != "state running");
        }
        assert_eq!(found, expected, "case {number}");
    }
}

#[tokio::test]
async fn probes_processes_as_the_reference() {
    let mut ended = std::process::Command::new("node")
        .args(["-e", "0"])
        .spawn()
        .unwrap();
    let gone = ended.id();
    ended.wait().unwrap();
    let pids = [std::process::id(), 1, gone, 999_999_999];
    let asked = json!({ "mode": "probes", "pids": pids });
    let mut expected = reference(&asked);
    // On Windows 1.0.3 gives PowerShell 3 s to answer, and the first time may take longer.
    for _ in 0..5 {
        if !cfg!(windows) || expected[0]["core"].is_string() {
            break;
        }
        expected = reference(&asked);
    }
    let expected = expected.as_array().unwrap();
    assert_eq!(expected.len(), pids.len());
    let text = |identity: Identity| match identity {
        Identity::Alive(start) => json!({ "kind": "alive", "start": start }),
        Identity::Gone => json!({ "kind": "absent" }),
        Identity::Unknown => json!({ "kind": "unknown" }),
    };
    for (pid, expected) in pids.into_iter().zip(expected) {
        let found = json!({
            "start": process_identity::start_time(&System, pid).await,
            "probe": text(process_identity::probe(&System, pid).await),
            "core": match process_identity::core_identity(&System, pid).await {
                Identity::Alive(start) => Some(start),
                _ => None,
            },
        });
        assert_eq!(&found, expected, "{pid}");
    }
}

#[derive(Default)]
struct Shown(Vec<UpgradeStatus>);

impl Upgrading for Shown {
    fn show(&mut self, status: UpgradeStatus) -> BoxFuture<'_, Result<(), String>> {
        self.0.push(status);
        Box::pin(async { Ok(()) })
    }
}

/// Answers each request with the next of its path; the last one repeats. A `hang` is never answered.
async fn serve(routes: Value) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let queues: std::collections::HashMap<String, VecDeque<Value>> = routes
        .as_object()
        .unwrap()
        .iter()
        .map(|(path, steps)| {
            (
                path.clone(),
                steps.as_array().unwrap().iter().cloned().collect(),
            )
        })
        .collect();
    let queues = Arc::new(Mutex::new(queues));
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let queues = queues.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0; 2048];
                while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let request = String::from_utf8_lossy(&request).to_lowercase();
                let mut words = request.split_whitespace();
                let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                let step = {
                    let mut queues = queues.lock().unwrap();
                    match queues.get_mut(path) {
                        Some(queue) if queue.len() > 1 => queue.pop_front().unwrap(),
                        Some(queue) => queue[0].clone(),
                        None => json!({ "status": 404 }),
                    }
                };
                if step["hang"] == json!(true) {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    return;
                }
                // The session is only given to who shows the secret of the start.
                let refused =
                    method == "post" && !request.contains("authorization: bearer boot-secret");
                let status = if refused {
                    401
                } else {
                    step["status"].as_u64().unwrap_or(200)
                };
                let body = step["raw"]
                    .as_str()
                    .map_or_else(|| step["body"].to_string(), str::to_owned);
                let answer = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    (address, server)
}

fn upgrading(key: &str, revision: u32, error: Option<&str>) -> Value {
    let state = json!({ "phase": "Preparando el respaldo", "progress": 40, "revision": revision,
        "elapsed": 12, "remaining": 18, "error": error, "status": 503, "pid": 77 });
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(hub_js::stringify(&JsValue::from(&state)).as_bytes());
    let proof = format!("{:x}", mac.finalize().into_bytes());
    json!({ "body": { "service": "agenthub-control-plane", "status": "upgrading",
        "upgrade": state, "proof": proof } })
}

async fn ask(input: &Value) -> Value {
    let mut shown = Shown::default();
    let asked = AtomicUsize::new(0);
    let failed_after = input["failedAfter"].as_u64();
    let result = wait_for_desktop_session(
        input["baseUrl"].as_str().unwrap(),
        &Secret::new(input["bootstrap"].as_str().unwrap()),
        || {
            failed_after.is_some_and(|after| {
                asked.fetch_add(1, Ordering::Relaxed) + 1 > usize::try_from(after).unwrap()
            })
        },
        Duration::from_millis(input["timeout"].as_u64().unwrap()),
        &mut shown,
    )
    .await;
    let (token, error) = match result {
        Ok(token) => (Some(token.expose().to_owned()), None),
        Err(error) => (None, Some(error.to_string())),
    };
    json!({ "token": token, "error": error, "shown": serde_json::to_value(&shown.0).unwrap() })
}

async fn ask_the_reference(input: &Value) -> Value {
    let mut request = input.clone();
    request["mode"] = json!("session");
    let mut child = tokio::process::Command::from(command()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(request.to_string().as_bytes())
        .await
        .unwrap();
    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn renews_the_session_and_keeps_the_port_of_a_hub() {
    let (base, server) = serve(json!({
        "/health": [{ "body": { "service": "agenthub-control-plane" } }],
        "/api/auth/desktop-session": [{ "body": {} }],
    }))
    .await;
    // The server of the test only takes the secret of the start on a POST.
    let logins = Arc::new(AtomicUsize::new(0));
    let counted = logins.clone();
    let login: Login = Arc::new(move || {
        let number = counted.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            let token = if number == 0 { "boot-secret" } else { "other" };
            Ok(Secret::new(token))
        })
    });
    let post = |path: &str| Call {
        path: path.to_owned(),
        method: Method::POST,
        headers: Vec::new(),
        body: None,
    };
    let core = SessionCore::new(base.clone(), Some(Secret::new("stale")), login.clone()).unwrap();
    let answered = core.call(post("/api/auth/desktop-session")).await.unwrap();
    assert_eq!((answered.status, logins.load(Ordering::Relaxed)), (200, 1));
    let answered = core.call(post("/api/auth/desktop-session")).await.unwrap();
    assert_eq!((answered.status, logins.load(Ordering::Relaxed)), (200, 1));
    let core = SessionCore::new(base.clone(), None, login).unwrap();
    // A second refusal is the answer.
    let answered = core.call(post("/api/auth/desktop-session")).await.unwrap();
    assert_eq!((answered.status, logins.load(Ordering::Relaxed)), (401, 3));

    // A file asked with a session that expired is asked again with a new one.
    let (files, served) = serve(json!({
        "/file": [{ "status": 401 }, { "raw": "data" }, { "status": 500 }],
    }))
    .await;
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = asked.clone();
    let renew: Login = Arc::new(move || {
        counted.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(Secret::new("new")) })
    });
    let core = SessionCore::new(files, Some(Secret::new("old")), renew).unwrap();
    let file = core.file("/file".to_owned()).await.unwrap();
    assert_eq!((file.status, file.data.as_slice()), (200, &b"data"[..]));
    assert_eq!(asked.load(Ordering::Relaxed), 1);
    served.abort();

    let port: u16 = base.rsplit(':').next().unwrap().parse().unwrap();
    let scratch = Scratch::new();
    let decision = choose_port(&scratch.0, port).await.unwrap();
    assert_eq!(decision, PortDecision::Keep);
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn gets_the_session_as_the_reference() {
    let core = json!({ "body": { "service": "agenthub-control-plane", "status": "ok" } });
    let token = json!({ "body": { "access_token": "token-1" } });
    let health = |steps: Value, session: Value| json!({ "/health": steps, "/api/auth/desktop-session": [session] });
    let ready = health(json!([core]), token.clone());
    // A wait that ends by its time may make one attempt more in Node, whose timers can fire early;
    // most cases end by the number of attempts instead.
    let cases = [
        ("session", ready.clone(), 5000, None),
        (
            "other service",
            health(json!([{ "body": { "service": "nginx" } }]), token.clone()),
            5000,
            Some(2),
        ),
        (
            "health fails",
            health(json!([{ "status": 503, "body": {} }]), token.clone()),
            5000,
            Some(2),
        ),
        (
            "refused session",
            health(json!([core]), json!({ "status": 403, "body": {} })),
            5000,
            Some(2),
        ),
        (
            "no token",
            health(json!([core]), json!({ "body": { "access_token": "" } })),
            5000,
            Some(2),
        ),
        (
            "late",
            health(
                json!([{ "status": 500 }, { "status": 500 }, core]),
                token.clone(),
            ),
            5000,
            None,
        ),
        (
            "hangs",
            health(json!([{ "hang": true }]), token.clone()),
            400,
            None,
        ),
        ("closed core", ready.clone(), 5000, Some(0)),
        (
            "an upgrade that tells why it is stuck",
            health(
                json!([upgrading("boot-secret", 1, Some("no hay espacio"))]),
                token.clone(),
            ),
            5000,
            Some(3),
        ),
        (
            "upgrades",
            health(
                json!([
                    upgrading("boot-secret", 1, None),
                    upgrading("boot-secret", 2, None),
                    core
                ]),
                token.clone(),
            ),
            5000,
            None,
        ),
        // Longer than the time given, which each advance starts again.
        (
            "upgrades past the time",
            health(
                json!([
                    upgrading("boot-secret", 1, None),
                    upgrading("boot-secret", 2, None),
                    upgrading("boot-secret", 3, None),
                    core
                ]),
                token.clone(),
            ),
            1200,
            None,
        ),
        (
            "upgrade that does not advance",
            health(json!([upgrading("boot-secret", 1, None)]), token.clone()),
            900,
            None,
        ),
        (
            "upgrade with another key",
            health(json!([upgrading("other", 1, None)]), token.clone()),
            5000,
            Some(2),
        ),
        (
            "upgrade with an error",
            health(
                json!([upgrading("boot-secret", 1, Some("sin espacio")), { "status": 500 }]),
                token.clone(),
            ),
            5000,
            Some(3),
        ),
    ];
    for (name, routes, timeout, failed_after) in cases {
        let input = |base: &str| {
            json!({ "baseUrl": base, "bootstrap": "boot-secret", "timeout": timeout,
                "failedAfter": failed_after })
        };
        let (base, server) = serve(routes.clone()).await;
        let found = ask(&input(&base)).await;
        server.abort();
        let (other, server) = serve(routes).await;
        let expected = ask_the_reference(&input(&other)).await;
        server.abort();
        let mut expected = expected.to_string().replace(&other, &base);
        let mut found = found;
        // How many times the same state is seen depends on the clock.
        if name == "upgrade that does not advance" {
            let mut value: Value = serde_json::from_str(&expected).unwrap();
            for side in [&mut found, &mut value] {
                side["shown"].as_array_mut().unwrap().dedup();
            }
            expected = value.to_string();
        }
        let expected: Value = serde_json::from_str(&expected).unwrap();
        assert_eq!(found, expected, "{name}");
    }
    // Nobody listens.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", free.local_addr().unwrap());
    drop(free);
    let input = json!({ "baseUrl": base, "bootstrap": "boot-secret", "timeout": 5000,
        "failedAfter": 2 });
    assert_eq!(ask(&input).await, ask_the_reference(&input).await);
}

/// Somebody that the process started may say its last words after it ended.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn what_is_said_last_is_noted_before_the_end() {
    // It speaks as soon as the process is gone, without another program to start.
    let script = "exec >&-; (while kill -0 $$ 2>/dev/null; do :; done; echo late >&2) & exit 0";
    let mut options = Options::new("/bin/sh".into(), vec!["-c".into(), script.into()]);
    options.max_restarts = 0;
    let heard = Arc::new(Mutex::new(Vec::new()));
    let noted = heard.clone();
    let supervisor = Supervisor::new(
        options,
        Arc::new(move |event| match event {
            Event::Log(line) => noted.lock().unwrap().push(line.clone()),
            Event::Exit { .. } => noted.lock().unwrap().push("exit".to_owned()),
            _ => {}
        }),
    );
    supervisor.start();
    while supervisor.state().name() != "failed" {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let heard = heard.lock().unwrap().clone();
    assert_eq!(heard, ["late", "exit"]);
}

/// A tool that hangs is killed with what it started, and fails.
#[cfg(unix)]
#[tokio::test]
async fn a_command_past_its_time_is_killed_with_its_group() {
    let scratch = Scratch::new();
    let mark = scratch.0.join("late");
    let script = format!("(sleep 2; touch '{}') & sleep 30", mark.display());
    let runner = Limited::new(Duration::from_millis(300), Duration::from_millis(300));
    let began = std::time::Instant::now();
    let failed = runner
        .run("/bin/sh", vec!["-c".into(), script.into()])
        .await
        .unwrap_err();
    assert!(failed.message.ends_with("ETIMEDOUT"), "{}", failed.message);
    assert!(began.elapsed() < Duration::from_secs(10));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!mark.exists());
    let runner = Limited::new(Duration::from_secs(10), Duration::from_secs(10));
    let said = runner.run("/bin/sh", vec!["-c".into(), "echo done".into()]);
    assert_eq!(said.await.unwrap(), "done\n");
}
