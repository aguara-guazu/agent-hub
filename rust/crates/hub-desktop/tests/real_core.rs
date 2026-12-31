//! The modules against the real `agenthub-core` and `agenthub-daemon`, shut in a sandbox: only
//! loopback, nothing of the home of the person, a `security` that answers nothing.
//!
//! Needs `AGENTHUB_CORE_BINARY` and `AGENTHUB_DAEMON_BINARY`, already built.

#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::Scratch;
use hub_desktop::command::System;
use hub_desktop::environment::{Environment, base_url, random_secret};
use hub_desktop::hub_stop::{
    Client, Input, Limits, Outcome, Quitting, Reason, StopRun, SupervisedCore,
};
use hub_desktop::session::{Login, SessionCore, Unshown, wait_for_desktop_session};
use hub_desktop::supervisor::{Event, Options, State, Supervisor, Variables};

fn binary(variable: &str, into: &Path) -> PathBuf {
    let from = PathBuf::from(std::env::var_os(variable).unwrap());
    let to = into.join(from.file_name().unwrap());
    fs::copy(from, &to).unwrap();
    to
}

fn sandboxed(program: PathBuf, args: &[&str], home_of_the_person: &str) -> Options {
    let profile = format!(
        "(version 1)(allow default)(deny network*)\
         (allow network-bind (local ip \"localhost:*\"))\
         (allow network-inbound (local ip \"localhost:*\"))\
         (allow network-outbound (remote ip \"localhost:*\"))\
         (deny file-read* file-write* (subpath \"{home_of_the_person}\"))\
         (deny process-exec* (subpath \"/opt/homebrew\") (subpath \"/usr/local\"))"
    );
    let mut all: Vec<OsString> = vec!["-p".into(), profile.into(), program.into()];
    all.extend(args.iter().map(OsString::from));
    Options::new("/usr/bin/sandbox-exec".into(), all)
}

/// Nothing of the environment of the test reaches the child.
fn alone(own: Variables, home: &Path, path: &str) -> Variables {
    let mut variables: Variables = std::env::vars_os()
        .filter_map(|(name, _)| Some((name.into_string().ok()?, None)))
        .collect();
    variables.extend(own);
    for (name, value) in [
        ("HOME", home.as_os_str().to_owned()),
        ("PATH", path.into()),
        ("TMPDIR", home.join("tmp").into_os_string()),
        ("AGENTHUB_MEMORY_WORKER", "0".into()),
        ("AGENTHUB_STARTER_CATALOG", "0".into()),
        ("AGENTHUB_PROBE_RETRY_SECONDS", "0".into()),
    ] {
        variables.push((name.to_owned(), Some(value)));
    }
    variables
}

struct Watched {
    supervisor: Supervisor,
    lines: Arc<Mutex<Vec<String>>>,
}

fn watched(options: Options) -> Watched {
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let heard = lines.clone();
    let supervisor = Supervisor::new(
        options,
        Arc::new(move |event| {
            let line = match event {
                Event::Log(line) | Event::Error(line) => line.clone(),
                Event::State(state) => format!("[state] {}", state.name()),
                Event::Exit { code, signal } => format!("[exit] {code:?} {signal:?}"),
            };
            heard.lock().unwrap().push(line);
        }),
    );
    Watched { supervisor, lines }
}

struct App {
    client: Arc<Client>,
    core: Arc<SupervisedCore>,
    cleared: AtomicBool,
    last: Mutex<Option<Arc<StopRun>>>,
}

impl Quitting for App {
    fn active_update(&self) -> Option<Arc<StopRun>> {
        None
    }

    fn start_quit(&self) -> Result<Arc<StopRun>, String> {
        let run = StopRun::start(
            self.client.clone(),
            self.core.clone(),
            Limits::default(),
            Input::new(uuid::Uuid::new_v4().to_string(), Reason::Quit),
        );
        *self.last.lock().unwrap() = Some(run.clone());
        Ok(run)
    }

    fn forced(&self) -> bool {
        false
    }

    fn core_running(&self) -> bool {
        self.core.supervisor.state() == State::Running
    }

    fn clear_intent(&self) -> Result<(), String> {
        self.cleared.store(true, Ordering::Relaxed);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the built binaries of the core and the daemon"]
async fn drives_the_real_core_and_daemon() {
    let scratch = Scratch::new();
    let person = std::env::var("HOME").unwrap();
    assert!(!scratch.0.starts_with(&person));
    let (home, tools, state) = (
        scratch.0.join("home"),
        scratch.0.join("bin"),
        scratch.0.join("state"),
    );
    for folder in [&home.join("tmp"), &tools, &state] {
        fs::create_dir_all(folder).unwrap();
    }
    let security = tools.join("security");
    fs::write(&security, "#!/bin/sh\nexit 44\n").unwrap();
    fs::set_permissions(&security, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/bin", tools.display());
    let core = binary("AGENTHUB_CORE_BINARY", &tools);
    let daemon = binary("AGENTHUB_DAEMON_BINARY", &tools);
    let port = {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    };
    let environment = Arc::new(Environment {
        state: state.clone(),
        port,
        console: scratch.0.join("console"),
        libraries: scratch.0.join("lib"),
        bootstrap: random_secret().unwrap(),
        drain_secret: random_secret().unwrap(),
        session_secret: random_secret().unwrap(),
        previous_stop_source: String::new(),
        desktop_pid: std::process::id(),
        desktop_started: 1.0,
        runtime: Mutex::new(None),
        image: None,
        transaction: Arc::new(String::new),
    });

    let mut options = sandboxed(core, &[], &person);
    let (given, at, on) = (environment.clone(), home.clone(), path.clone());
    options.environment = Arc::new(move || alone(given.core(), &at, &on));
    options.stop_grace = Duration::from_secs(18);
    let core = watched(options);
    core.supervisor.start();
    let base = base_url(port);
    let token = wait_for_desktop_session(
        &base,
        &environment.bootstrap,
        || core.supervisor.state() == State::Failed,
        Duration::from_secs(60),
        &mut Unshown,
    )
    .await;
    let token =
        token.unwrap_or_else(|error| panic!("{error}\n{}", core.lines.lock().unwrap().join("\n")));
    println!("session: a token of {} characters", token.expose().len());

    let mut options = sandboxed(daemon, &["run", "--local"], &person);
    let (given, at, on) = (environment.clone(), home.clone(), path.clone());
    options.environment = Arc::new(move || alone(given.daemon(), &at, &on));
    let daemon = watched(options);
    daemon.supervisor.start();
    tokio::time::sleep(Duration::from_secs(5)).await;
    println!("daemon: {}", daemon.supervisor.state().name());
    for line in daemon.lines.lock().unwrap().iter() {
        println!("  daemon| {line}");
    }
    assert_eq!(daemon.supervisor.state(), State::Running);
    daemon.supervisor.stop().await;

    let login: Login = Arc::new(|| Box::pin(async { Err("no other session".to_owned()) }));
    let calls = Arc::new(SessionCore::new(base, Some(token), login).unwrap());
    let drain = hub_contracts::Secret::new(environment.drain_secret.expose());
    let log: hub_desktop::Log = Arc::new(|line| println!("  stop| {line}"));
    let app = App {
        client: Arc::new(Client::new(calls, drain, log)),
        core: Arc::new(SupervisedCore {
            supervisor: core.supervisor.clone(),
            runner: Arc::new(System),
        }),
        cleared: AtomicBool::new(false),
        last: Mutex::default(),
    };
    // Until the core serves the coordinated stop, only the close that goes on without it is seen.
    let served = app.client.status(None).await.status != Some(404);
    let decision = hub_desktop::hub_stop::guarded_quit_stop(&app.client, &app).await;
    let run = app.last.lock().unwrap().clone().unwrap();
    let outcome = run.done().await;
    println!("decision: {decision:?}");
    println!(
        "outcome: {}",
        match &outcome {
            Outcome::Committed { pid, start, .. } => format!("committed, core {pid} of {start}"),
            other => format!("{other:?}"),
        }
    );
    println!("core: {}", core.supervisor.state().name());
    if served {
        assert!(matches!(outcome, Outcome::Committed { .. }));
        // The hold of a committed stop stays: the core is not started again.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(core.supervisor.state(), State::Restarting);
        assert!(core.supervisor.pid().is_none());
    } else {
        println!("NOT TESTED: this core does not serve /api/internal/hub-stop");
        assert_eq!(decision, hub_desktop::hub_stop::QuitDecision::Proceed);
    }
    core.supervisor.stop().await;
    for line in core.lines.lock().unwrap().iter() {
        println!("  core| {line}");
    }
    assert_eq!(core.supervisor.state(), State::Stopped);
}
