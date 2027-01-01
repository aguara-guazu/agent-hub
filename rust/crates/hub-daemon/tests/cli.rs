//! The command line of the daemon against that of 1.0.x: same synthetic hub, home and commands.
//! Needs `node` and `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]

#[path = "../../hub-memory/tests/common/stand_in.rs"]
mod stand_in;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn write(path: PathBuf, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[derive(Debug, PartialEq)]
struct Outcome {
    code: Option<i32>,
    out: String,
    err: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Rust,
    Reference,
}

struct Stage {
    root: PathBuf,
    node: PathBuf,
    repository: PathBuf,
    server: Child,
    origin: String,
}

impl Stage {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("hub-cli-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let root = hub_js::path::realpath_sync(&base).unwrap();
        write(root.join("agenthub-node"), "#!/bin/sh\n");
        write(root.join("bundle/app"), "");
        write(root.join("bundle/resources/app/package.json"), "{}");
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let repository = Path::new(env!("AGENTHUB_REFERENCE"));
        let repository = hub_js::path::realpath_sync(repository).unwrap();
        let node = stand_in::found("node");
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        let mut server = Command::new(&node)
            .arg(manifest.join("tests/fixtures/app-reference.mjs"))
            .arg("serve")
            .env("REPOSITORY", &repository)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut origin = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut origin)
            .unwrap();
        let stage = Self {
            root,
            node,
            repository,
            server,
            origin: origin.trim().to_owned(),
        };
        stage.reset();
        stage
    }

    /// A home with three clients and no state of the daemon, against a hub that knows nothing.
    fn reset(&self) {
        let home = self.root.join("home");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(self.root.join("state"));
        write(home.join(".claude.json"), "{\n  \"mine\": 1\n}\n");
        write(home.join(".gemini/settings.json"), "{}");
        write(home.join(".gemini/antigravity/installed"), "");
        write(
            home.join(".agents/skills/lib/SKILL.md"),
            "---\nname: L\n---\nb",
        );
        self.hub("/__reset");
    }

    fn hub(&self, path: &str) {
        let done = Command::new(&self.node)
            .arg("-e")
            .arg("fetch(process.argv[1]).then(r => r.text())")
            .arg(format!("{}{path}", self.origin))
            .status()
            .unwrap();
        assert!(done.success());
    }

    /// The requests the hub took since the last call, in no particular order.
    fn requests(&self) -> Vec<String> {
        let done = Command::new(&self.node)
            .arg("-e")
            .arg(
                // Each report has its own time: the same one again is a retry of a busy client.
                "fetch(process.argv[1]).then(r => r.json()).then(all => {
                   const told = new Set()
                   for (const { method, url, body } of all) {
                     const one = JSON.stringify([url, body])
                     if (!body || !told.has(one)) console.log(method + ' ' + url)
                     told.add(one)
                   }
                 })",
            )
            .arg(format!("{}/__log", self.origin))
            .output()
            .unwrap();
        assert!(done.status.success());
        let mut requests: Vec<String> = String::from_utf8(done.stdout)
            .unwrap()
            .lines()
            // An empty query is written by one client and left out by the other.
            .map(|line| line.trim_end_matches('?').to_owned())
            .collect();
        requests.sort();
        requests
    }

    fn command(&self, side: Side, arguments: &[&str], env: &[(&str, &str)]) -> Command {
        let mut command = match side {
            Side::Rust => Command::new(env!("CARGO_BIN_EXE_agenthub-daemon")),
            Side::Reference => {
                let fixture =
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cli-reference.mjs");
                let mut command = Command::new(&self.node);
                command.arg(fixture);
                command
            }
        };
        let home = self.root.join("home");
        command
            .args(arguments)
            .current_dir(&self.root)
            .env_clear()
            .envs(stand_in::of_the_system(&home, &self.root.join("tmp")))
            // No client of this machine is on the path.
            .env("PATH", stand_in::search_path(&self.root.join("bin")))
            .env("TZ", "UTC")
            .env("REPOSITORY", &self.repository)
            .env("REFERENCE_EXECUTABLE", self.root.join("bundle/app"))
            .env("AGENTHUB_GATEWAY_RUNTIME", self.root.join("agenthub-node"))
            .env("AGENTHUBD_URL", &self.origin)
            .env("AGENTHUBD_STATE_DIR", self.root.join("state"))
            .env("AGENTHUBD_HOME_DIR", &home)
            .env("AGENTHUBD_REQUEST_TIMEOUT", "3");
        for (name, value) in env {
            command.env(name, value);
        }
        command
    }

    fn run(&self, side: Side, arguments: &[&str], env: &[(&str, &str)], input: &str) -> Outcome {
        let mut child = self
            .command(side, arguments, env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let _ = stdin.write_all(input.as_bytes());
        // The bridge answers while its input is open: it stays so until every request has its line.
        let answers = if arguments.first() == Some(&"gateway") {
            input.matches("\"id\":").count()
        } else {
            0
        };
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut out = String::new();
        for _ in 0..answers {
            stdout.read_line(&mut out).unwrap();
        }
        drop(stdin);
        stdout.read_to_string(&mut out).unwrap();
        let done = child.wait_with_output().unwrap();
        Outcome {
            code: done.status.code(),
            out,
            err: String::from_utf8(done.stderr).unwrap(),
        }
    }

    fn close(mut self) {
        drop(self.server.stdin.take());
        self.server.wait().unwrap();
        std::fs::remove_dir_all(self.root).unwrap();
    }
}

struct Step {
    arguments: Vec<&'static str>,
    env: Vec<(&'static str, &'static str)>,
    input: &'static str,
    hub: Option<&'static str>,
}

fn step(arguments: &[&'static str]) -> Step {
    Step {
        arguments: arguments.to_vec(),
        env: Vec::new(),
        input: "",
        hub: None,
    }
}

/// Runs `steps` on one side from a clean stage.
fn play(stage: &Stage, side: Side, steps: &[Step]) -> Vec<(Outcome, Vec<String>)> {
    stage.reset();
    steps
        .iter()
        .map(|step| {
            if let Some(path) = step.hub {
                stage.hub(path);
            }
            let outcome = stage.run(side, &step.arguments, &step.env, step.input);
            let mut requests = stage.requests();
            // The bridge sends its report without waiting: the exit may get there first.
            if step.arguments.first() == Some(&"gateway") {
                requests.retain(|request| request != "POST /api/sync/report");
            }
            (outcome, requests)
        })
        .collect()
}

fn compare(stage: &Stage, steps: &[Step]) -> Vec<Outcome> {
    let reference = play(stage, Side::Reference, steps);
    let ported = play(stage, Side::Rust, steps);
    for ((step, expected), found) in steps.iter().zip(&reference).zip(&ported) {
        assert_eq!(found, expected, "{:?}", step.arguments);
    }
    ported.into_iter().map(|(outcome, _)| outcome).collect()
}

#[test]
fn the_commands_of_the_person_as_in_1_0_x() {
    let stage = Stage::new("person");
    let enroll = [
        "enroll",
        "--email",
        "synthetic@example.invalid",
        "--password",
        "synthetic",
        "--hostname",
        "equipo",
    ];
    let outcomes = compare(
        &stage,
        &[
            Step {
                hub: Some("/__long"),
                ..step(&[])
            },
            step(&["unknown"]),
            step(&["status"]),
            step(&["why"]),
            step(&["plan"]),
            step(&["enroll"]),
            step(&enroll),
            step(&["status"]),
            step(&["plan"]),
            step(&["sync", "--once"]),
            step(&["sync"]),
            step(&["plan"]),
            step(&["status"]),
            step(&["why", "mcp__hub__s_finish_notes"]),
            step(&["why", "a__b"]),
            step(&["why", "nada"]),
            step(&["gateway"]),
            Step {
                input: concat!(
                    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#,
                    "\n",
                    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                    "\n",
                    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
                    "\n",
                ),
                ..step(&[
                    "gateway",
                    "--agent",
                    "id-claude_code",
                    "--state-dir",
                    "state",
                ])
            },
            step(&["chat"]),
            step(&["chat-protocol"]),
            step(&["chat-bridge"]),
            step(&[
                "chat-bridge",
                "--agent",
                "id-claude_code",
                "--state-dir",
                "state",
            ]),
            // The hub of the stored credentials, not the one of the environment.
            Step {
                env: vec![("AGENTHUBD_URL", "http://127.0.0.1:1")],
                ..step(&["sync"])
            },
            Step {
                hub: Some("/__down"),
                ..step(&["sync"])
            },
            step(&["plan"]),
        ],
    );
    assert!(outcomes[6].out.contains("Máquina enrolada: equipo (m)"));
    assert!(outcomes[8].out.contains("+ "));
    assert!(
        outcomes
            .iter()
            .any(|found| found.out.contains("serverInfo") && found.out.contains("\"tools\":["))
    );
    stage.close();
}

#[test]
fn the_enrollments_without_a_password_prompt() {
    let stage = Stage::new("enroll");
    let by_environment = [
        "enroll",
        "--email",
        "synthetic@example.invalid",
        "--hostname",
        "equipo",
    ];
    compare(
        &stage,
        &[Step {
            env: vec![("AGENTHUBD_PASSWORD", "synthetic")],
            ..step(&by_environment)
        }],
    );
    let by_token = [
        "enroll",
        "--token",
        "synthetic-token",
        "--hostname",
        "equipo",
    ];
    let outcomes = compare(
        &stage,
        &[
            step(&by_token),
            Step {
                hub: Some("/__identify"),
                ..step(&by_token)
            },
        ],
    );
    assert_eq!(outcomes[0].code, Some(1));
    assert!(outcomes[1].out.contains("synthetic@example.invalid"));
    // Without a terminal the prompt reads a line.
    let typed = stage.run(Side::Rust, &by_environment, &[], "synthetic\n");
    assert_eq!(typed.code, Some(0), "{}", typed.err);
    let empty = stage.run(Side::Rust, &by_environment, &[], "");
    assert_eq!(empty.code, Some(1));
    assert!(empty.err.contains("hace falta una contraseña"));
    stage.close();
}

#[test]
fn a_hub_that_refuses_and_then_stops_answering() {
    let stage = Stage::new("refused");
    let enroll = [
        "enroll",
        "--email",
        "synthetic@example.invalid",
        "--password",
        "synthetic",
        "--hostname",
        "equipo",
    ];
    let outcomes = compare(
        &stage,
        &[
            Step {
                hub: Some("/__refuse"),
                ..step(&enroll)
            },
            Step {
                hub: Some("/__down"),
                ..step(&["sync"])
            },
        ],
    );
    assert_eq!((outcomes[0].code, outcomes[1].code), (Some(1), Some(1)));
    stage.close();
}

#[test]
fn the_loop_and_the_commands_of_the_clients() {
    let stage = Stage::new("clients");
    let local = vec![
        ("AGENTHUBD_LOCAL", "1"),
        ("AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN", "synthetic-bootstrap"),
    ];
    let hook = |agent: &'static str, event: &'static str, input: &'static str| Step {
        input,
        ..step(&[
            "memory-hook",
            "--agent",
            agent,
            "--state-dir",
            "state",
            "--hook-event",
            event,
            "--agenthub-memory-hook",
        ])
    };
    let tool = r#"{"hook_event_name":"PostToolUse","session_id":"s","cwd":"/"}"#;
    compare(
        &stage,
        &[
            Step {
                env: vec![("AGENTHUBD_LOCAL", "1")],
                ..step(&["run", "--max-cycles", "1"])
            },
            Step {
                env: local.clone(),
                ..step(&["run", "--max-cycles", "2"])
            },
            hook("id-claude_code", "PostToolUse", tool),
            hook("id-antigravity", "PreToolUse", "{}"),
            hook("id-antigravity", "Stop", "{}"),
            hook("id-nobody", "Stop", tool),
            step(&["memory-hook"]),
            Step {
                input: "not json",
                ..step(&["usage-probe", "--agent", "a", "--state-dir", "state"])
            },
            Step {
                input: r#"{"session_id":"s","cwd":"/"}"#,
                ..step(&[
                    "usage-statusline",
                    "--agent",
                    "id-claude_code",
                    "--state-dir",
                    "state",
                ])
            },
        ],
    );
    // The text of a parse error is the one of each parser.
    let broken = hook("id-claude_code", "Stop", "not json");
    let found = stage.run(Side::Rust, &broken.arguments, &[], broken.input);
    assert_eq!((found.code, found.out.as_str()), (Some(1), ""));
    stage.close();
}

#[test]
fn the_three_ways_of_starting_it() {
    let stage = Stage::new("start");
    let direct = stage.run(Side::Rust, &["status"], &[], "");
    for ahead in [
        vec!["--agenthub-headless"],
        vec!["/old/bundle/entry.js", "--agenthub-headless"],
        vec!["-e", "process.exit(9)", "--", "--agenthub-headless"],
    ] {
        let arguments: Vec<&str> = ahead.iter().copied().chain(["status"]).collect();
        assert_eq!(
            stage.run(Side::Rust, &arguments, &[], ""),
            direct,
            "{ahead:?}"
        );
    }
    stage.close();
}

#[test]
fn cleanup_leaves_the_home_as_the_person_had_it() {
    let stage = Stage::new("cleanup");
    let home = stage.root.join("home");
    let settings = |name: &str| std::fs::read_to_string(home.join(name)).ok();
    let before = [".claude.json", ".gemini/settings.json"].map(settings);
    let token = [
        "enroll",
        "--token",
        "synthetic-token",
        "--hostname",
        "equipo",
    ];
    stage.hub("/__identify");
    assert_eq!(stage.run(Side::Rust, &token, &[], "").code, Some(0));
    assert_eq!(stage.run(Side::Rust, &["sync"], &[], "").code, Some(0));
    assert_ne!(
        [".claude.json", ".gemini/settings.json"].map(settings),
        before
    );
    let done = stage.run(Side::Rust, &["cleanup"], &[], "");
    assert_eq!(done.code, Some(0), "{}", done.err);
    assert!(done.out.contains("archivos escritos"), "{}", done.out);
    assert!(done.out.contains(" borrados"), "{}", done.out);
    let text = |found: [Option<String>; 2]| found.map(|text| text.unwrap().trim_end().to_owned());
    assert_eq!(
        text([".claude.json", ".gemini/settings.json"].map(settings)),
        text(before)
    );
    stage.close();
}

#[test]
fn a_closed_input_ends_the_loop_of_the_desktop_app() {
    let stage = Stage::new("lifeline");
    let env = [
        ("AGENTHUBD_LOCAL", "1"),
        ("AGENTHUB_STDIN_LIFELINE", "1"),
        ("AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN", "synthetic-bootstrap"),
    ];
    // Windows has no way to ask a program to leave.
    for signal in [None, cfg!(unix).then_some("-TERM")] {
        let mut child = stage
            .command(Side::Rust, &["run"], &env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap() == "Listo. Ctrl-C para salir."));
        match signal {
            None => drop(child.stdin.take()),
            Some(signal) => {
                let sent = Command::new("kill")
                    .args([signal, &child.id().to_string()])
                    .status()
                    .unwrap();
                assert!(sent.success());
            }
        }
        let rest: Vec<String> = lines.map(Result::unwrap).collect();
        assert_eq!(rest.last().map(String::as_str), Some("Daemon apagado."));
        for _ in 0..100 {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            child.try_wait().unwrap().and_then(|done| done.code()),
            Some(0)
        );
    }
    stage.close();
}
