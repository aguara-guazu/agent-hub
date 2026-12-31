//! The commands the native clients launch: hooks, usage reports and the chat surfaces.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hub_js::JsValue;
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::{
    Arguments, EXIT_ERROR, EXIT_OK, block_on, environment, executable, expand, input_within, say,
    user_home, variable, warn,
};
use crate::chat::bridge::{BridgeOptions, run_chat_bridge};
use crate::chat::hook::{HookCall, HookHost, local_chat_hook};
use crate::chat::line::{Key, LineEditor};
use crate::chat::terminal::{ChatOptions, Ingest, Terminal, TerminalSignal, run_chat_terminal};
use crate::chat::tui::console::{RawMode, VirtualOutput, size};
use crate::chat::tui::{Host, HostEvent, TuiOptions, passes_through, run_chat_tui, run_native};
use crate::config::gateway_launch;
use crate::consumption::ConsumptionClient;
use crate::js::{field, number, object, set, text};
use crate::quota::hook::{HookProbe, launch_quota_hook_probe};
use crate::quota::statusline::Statusline;
use crate::state::DaemonState;
use crate::{Error, SCRIPT_RUNTIME};

const PROBE_INPUT: usize = 16_384;
const STATUSLINE_INPUT: usize = 262_144;
const HOOK_INPUT: usize = 2_000_000;
/// How long the events of a closing session may take to be delivered.
const INGEST_DRAIN: Duration = Duration::from_secs(3);

/// The agent and the state directory every command of a client names.
fn target(arguments: &Arguments) -> Option<(&str, PathBuf)> {
    let agent = arguments.agent.as_deref()?;
    Some((agent, expand(arguments.state_dir.as_deref()?)))
}

fn required(arguments: &Arguments) -> Result<(&str, PathBuf), Error> {
    target(arguments).ok_or_else(|| {
        Error(format!(
            "{} requiere --agent y --state-dir.",
            arguments.command
        ))
    })
}

fn payload(limit: usize) -> Result<Option<JsValue>, Error> {
    let Some(raw) = input_within(limit)? else {
        return Ok(None);
    };
    let raw = if raw.is_empty() { "{}" } else { &raw };
    hub_js::parse(raw)
        .map(Some)
        .map_err(|error| Error(error.to_string()))
}

/// Optional metadata: no failure reaches the native CLI.
pub(super) fn usage_probe(arguments: &Arguments) -> i32 {
    let Some((agent, state_dir)) = target(arguments) else {
        return EXIT_OK;
    };
    let _ = block_on(async {
        let Some(raw) = payload(PROBE_INPUT)? else {
            return Ok(());
        };
        let home = user_home();
        let probe = HookProbe {
            env: &variable,
            home: &home,
            runtime: std::path::Path::new(SCRIPT_RUNTIME),
        };
        let state = DaemonState::new(&state_dir);
        probe
            .run(&state, agent, &raw)
            .await
            .map_err(|error| Error(error.0))
    });
    EXIT_OK
}

/// A failure cannot change the answer of the client or print its private input.
pub(super) fn usage_statusline(arguments: &Arguments) -> i32 {
    let Some((agent, state_dir)) = target(arguments) else {
        return EXIT_OK;
    };
    let output = block_on(async {
        let Some(raw) = payload(STATUSLINE_INPUT)? else {
            return Ok(String::new());
        };
        let statusline = Statusline {
            env: &variable,
            runtime: std::path::Path::new(SCRIPT_RUNTIME),
        };
        let state = DaemonState::new(&state_dir);
        statusline
            .report(&state, agent, &raw)
            .await
            .map_err(|error| Error(error.0))
    });
    if let Ok(line) = output
        && !line.is_empty()
    {
        say(&line);
    }
    EXIT_OK
}

pub(super) fn memory_hook(arguments: &Arguments) -> Result<i32, Error> {
    let (Some(agent), Some(state_dir)) = (&arguments.agent, &arguments.state_dir) else {
        return Ok(EXIT_ERROR);
    };
    let state = DaemonState::new(std::path::Path::new(state_dir));
    let Some(snapshot) = state.load_snapshot(agent) else {
        say("{}");
        return Ok(EXIT_OK);
    };
    let Some(mut event) = payload(HOOK_INPUT)? else {
        return Ok(EXIT_ERROR);
    };
    let observed_at = hub_contracts::core::now_iso();
    let kind = field(&snapshot, "cli_kind");
    let hook_event = arguments.hook_event.as_deref();
    if kind == "antigravity" {
        match hook_event {
            Some(name) => set(&mut event, "hook_event_name", text(name)),
            None => {
                if let JsValue::Object(entries) = &mut event {
                    entries.retain(|(key, _)| key.to_string_lossy() != "hook_event_name");
                }
            }
        }
    }
    // Kiro's hook only delivers context: it records no lifecycle.
    if kind != "kiro" {
        let directory = hub_gateway::memory_outbox::integration_directory(
            std::path::Path::new(state_dir),
            agent,
        );
        hub_gateway::memory_lifecycle::record_lifecycle(&directory, agent, &kind, &event, variable)
            .map_err(|error| Error(error.to_string()))?;
    }
    let probes = Mutex::new(Vec::new());
    let reply = block_on(async {
        let host = HookHost {
            env: &variable,
            cwd: std::env::current_dir()
                .map_err(|error| Error(error.to_string()))?
                .to_string_lossy()
                .into_owned(),
            parent_pid: hub_gateway::platform::parent_id().unwrap_or(0),
            windows: cfg!(windows),
        };
        let call = HookCall {
            agent_id: agent,
            cli_kind: &kind,
            raw: &event,
            event: hook_event,
            observed_at: &observed_at,
        };
        let reply = local_chat_hook(&state, &call, &host, &|probe| {
            let sample = object([
                ("native_id", text(probe.native_id)),
                ("cwd", text(probe.cwd)),
                ("process_id", number(u64::from(probe.process.process_id))),
                ("process_started", text(&probe.process.process_started)),
            ]);
            probes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(sample);
        })
        .await?;
        let samples = std::mem::take(&mut *probes.lock().unwrap_or_else(PoisonError::into_inner));
        for sample in samples {
            probe_apart(agent, &state, &sample).await?;
        }
        Ok(reply)
    })?;
    if let Some(error) = reply.error.as_deref().filter(|error| !error.is_empty()) {
        warn(error);
    }
    if let Some(code) = reply.code.filter(|code| *code != 0) {
        return Ok(code);
    }
    if kind == "kiro" {
        if let Some(context) = reply.text.filter(|context| !context.is_empty()) {
            say(&context);
        }
    } else if let Some(output) = reply.output {
        say(&hub_js::stringify(&output));
    } else {
        // `allow` hands over to the approval policy of the client: no tool is approved here.
        match hook_event {
            Some("PreToolUse") if kind == "antigravity" => say(r#"{"decision":"allow"}"#),
            Some("Stop") if kind == "antigravity" => say(r#"{"decision":"stop"}"#),
            _ => say("{}"),
        }
    }
    Ok(EXIT_OK)
}

/// Starts `usage-probe` on its own process, with the command the clients are told to run.
async fn probe_apart(agent: &str, state: &DaemonState, sample: &JsValue) -> Result<(), Error> {
    let launch = gateway_launch(&variable, &executable()?);
    let mut args = launch.args;
    args.extend([
        "usage-probe".to_owned(),
        "--agent".to_owned(),
        agent.to_owned(),
        "--state-dir".to_owned(),
        state.root().to_string_lossy().into_owned(),
    ]);
    launch_quota_hook_probe(std::path::Path::new(&launch.command), &args, sample).await;
    Ok(())
}

fn current_dir() -> Result<PathBuf, Error> {
    std::env::current_dir().map_err(|error| Error(error.to_string()))
}

/// Writes raw bytes and flushes; a closed stream is ignored.
fn write_to(mut stream: impl Write, bytes: &[u8]) {
    let _ = stream.write_all(bytes).and_then(|()| stream.flush());
}

fn window() -> (u16, u16) {
    let (cols, rows) = size().unwrap_or_default();
    let or = |value: u16, default: u16| if value == 0 { default } else { value };
    (or(cols, 100), or(rows, 30))
}

/// Feeds `typed` with the keys of the person. In Windows a read that waits keeps the mode the
/// console had when it began: the raw mode has to be set before.
fn hear(typed: mpsc::Sender<HostEvent>) -> Result<(), Error> {
    std::thread::Builder::new()
        .name("keyboard".to_owned())
        .spawn(move || {
            let mut input = std::io::stdin().lock();
            let mut buffer = [0_u8; 4096];
            while let Ok(read @ 1..) = input.read(&mut buffer) {
                let sent = typed.blocking_send(HostEvent::Input(buffer[..read].to_vec()));
                if sent.is_err() {
                    return;
                }
            }
        })
        .map(drop)
        .map_err(|error| Error(error.to_string()))
}

/// Tells `events` the size of the terminal and the signals of this process.
fn attend(events: mpsc::Sender<HostEvent>) -> Result<(), Error> {
    #[cfg(unix)]
    {
        use crate::chat::tui::console::Cooked;
        use tokio::signal::unix::{SignalKind, signal};
        let listen = |kind| signal(kind).map_err(|error| Error(error.to_string()));
        let mut resized = listen(SignalKind::window_change())?;
        let mut terminate = listen(SignalKind::terminate())?;
        let mut hangup = listen(SignalKind::hangup())?;
        let mut interrupt = listen(SignalKind::interrupt())?;
        let cooked = Cooked::capture().map_err(|error| Error(error.to_string()))?;
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    _ = resized.recv() => {
                        let (cols, rows) = window();
                        HostEvent::Resize(cols, rows)
                    }
                    _ = terminate.recv() => HostEvent::Terminate,
                    _ = hangup.recv() => HostEvent::Terminate,
                    // Ctrl-C arrives as a key, so this one comes from another process.
                    _ = interrupt.recv() => cooked.end_by(SignalKind::interrupt()),
                };
                if events.send(event).await.is_err() {
                    return;
                }
            }
        });
    }
    // The console has no resize signal: its size is read again.
    #[cfg(windows)]
    tokio::spawn(async move {
        let mut known = window();
        while !events.is_closed() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let found = window();
            if found != known {
                known = found;
                if events
                    .send(HostEvent::Resize(found.0, found.1))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    });
    Ok(())
}

pub(super) fn chat(arguments: &Arguments) -> Result<i32, Error> {
    let (agent, state_dir) = required(arguments)?;
    let state = DaemonState::new(&state_dir);
    let options = TuiOptions {
        agent_id: agent.to_owned(),
        args: arguments.extra.clone(),
        cwd: current_dir()?,
        home: user_home(),
        runtime: PathBuf::from(SCRIPT_RUNTIME),
        env: environment(),
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    block_on(async {
        if passes_through(&options.args, interactive) {
            return run_native(&state, &options).await;
        }
        let failed = |error: std::io::Error| Error(error.to_string());
        let (sender, events) = mpsc::channel(64);
        // It keeps the modes to restore, so it goes before the raw one.
        attend(sender.clone())?;
        let _output = VirtualOutput::enter().map_err(failed)?;
        let _raw = RawMode::enter().map_err(failed)?;
        hear(sender)?;
        let (cols, rows) = window();
        let host = Host {
            events,
            output: Arc::new(|bytes| write_to(std::io::stdout().lock(), bytes)),
            errors: Arc::new(|bytes| write_to(std::io::stderr().lock(), bytes)),
            cols,
            rows,
        };
        run_chat_tui(&state, options, host).await
    })
}

fn terminal_signals()
-> Result<(mpsc::Sender<TerminalSignal>, mpsc::Receiver<TerminalSignal>), Error> {
    let (sender, signals) = mpsc::channel(4);
    let raised = sender.clone();
    #[cfg(unix)]
    {
        use crate::chat::tui::console::Cooked;
        use tokio::signal::unix::{SignalKind, signal};
        let listen = |kind| signal(kind).map_err(|error| Error(error.to_string()));
        let mut interrupt = listen(SignalKind::interrupt())?;
        let mut terminate = listen(SignalKind::terminate())?;
        // A terminal is read in raw mode, so its Ctrl-C arrives as a key and this signal comes
        // from another process.
        let cooked = std::io::stdin()
            .is_terminal()
            .then(Cooked::capture)
            .transpose()
            .map_err(|error| Error(error.to_string()))?;
        tokio::spawn(async move {
            loop {
                let found = tokio::select! {
                    _ = interrupt.recv() => match &cooked {
                        Some(cooked) => cooked.end_by(SignalKind::interrupt()),
                        None => TerminalSignal::Interrupt,
                    },
                    _ = terminate.recv() => TerminalSignal::Terminate,
                };
                if sender.send(found).await.is_err() {
                    return;
                }
            }
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            if sender.send(TerminalSignal::Interrupt).await.is_err() {
                return;
            }
        }
    });
    Ok((raised, signals))
}

type Typed = Box<dyn AsyncBufRead + Unpin + Send>;
/// The modes of the terminal, restored when dropped.
type Restored = Option<(RawMode, VirtualOutput)>;

/// The lines the person writes and what restores the terminal. A terminal is read in raw mode, so
/// Ctrl-C arrives as a key and a line has no limit.
fn typed_input(signals: mpsc::Sender<TerminalSignal>) -> Result<(Typed, Restored), Error> {
    if !std::io::stdin().is_terminal() {
        return Ok((Box::new(BufReader::new(tokio::io::stdin())), None));
    }
    let failed = |error: std::io::Error| Error(error.to_string());
    let raw = RawMode::enter_input().map_err(failed)?;
    let output = VirtualOutput::enter().map_err(failed)?;
    let (lines, mut written) = tokio::io::duplex(65_536);
    tokio::spawn(async move {
        let mut keyboard = tokio::io::stdin();
        let mut editor = LineEditor::default();
        let mut read = [0; 4096];
        loop {
            let count = match keyboard.read(&mut read).await {
                Ok(count) if count > 0 => count,
                _ => return,
            };
            let columns = size().map_or(80, |(columns, _)| usize::from(columns));
            let fed = editor.feed(read.get(..count).unwrap_or_default(), columns);
            if !fed.echo.is_empty() {
                write_to(std::io::stdout().lock(), fed.echo.as_bytes());
            }
            for key in fed.keys {
                match key {
                    Key::Line(line) => {
                        let line = format!("{line}\n");
                        if written.write_all(line.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    Key::Interrupt => {
                        if signals.send(TerminalSignal::Interrupt).await.is_err() {
                            return;
                        }
                    }
                    // Dropping the writer ends the input.
                    Key::End => return,
                    Key::Suspend => suspend(),
                }
            }
        }
    });
    Ok((Box::new(BufReader::new(lines)), Some((raw, output))))
}

/// Stops the process group as the terminal does for Ctrl-Z, with the terminal as it was.
fn suspend() {
    #[cfg(unix)]
    {
        use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
        let stdin = std::io::stdin();
        let Ok(raw) = tcgetattr(&stdin) else {
            return;
        };
        let mut cooked = raw.clone();
        cooked.local_modes.insert(
            rustix::termios::LocalModes::ICANON
                | rustix::termios::LocalModes::ECHO
                | rustix::termios::LocalModes::ISIG,
        );
        let _ = tcsetattr(&stdin, OptionalActions::Now, &cooked);
        let _ = rustix::process::kill_current_process_group(rustix::process::Signal::TSTP);
        let _ = tcsetattr(&stdin, OptionalActions::Now, &raw);
    }
}

pub(super) fn chat_protocol(arguments: &Arguments) -> Result<i32, Error> {
    let (agent, state_dir) = required(arguments)?;
    let state = DaemonState::new(&state_dir);
    let consumption = ConsumptionClient::new(&state, agent);
    let launch = gateway_launch(&variable, &executable()?);
    let cwd = current_dir()?;
    block_on(async {
        let (reported, mut events) = mpsc::unbounded_channel();
        // Best effort: a failed event leaves the session as it is.
        let delivery = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let _ = consumption.ingest(&[event], None).await;
            }
        });
        let ingest: Ingest = Arc::new(move |event| {
            let _ = reported.send(event);
        });
        let options = ChatOptions {
            agent_id: agent.to_owned(),
            extra: arguments.extra.clone(),
            resume: arguments.resume.clone(),
            cwd,
            home: user_home(),
            runtime: PathBuf::from(SCRIPT_RUNTIME),
            gateway: (launch.command, launch.args),
            env: environment(),
            ingest: Some(ingest),
        };
        let (raised, signals) = terminal_signals()?;
        let (input, _restored) = typed_input(raised)?;
        let terminal = Terminal {
            input,
            signals,
            output: Arc::new(|line| write_to(std::io::stdout().lock(), line.as_bytes())),
            errors: Arc::new(|line| write_to(std::io::stderr().lock(), line.as_bytes())),
            interactive: std::io::stdin().is_terminal(),
        };
        let code = run_chat_terminal(&state, options, terminal).await;
        let _ = tokio::time::timeout(INGEST_DRAIN, delivery).await;
        code
    })
}

pub(super) fn chat_bridge(arguments: &Arguments) -> Result<i32, Error> {
    let (agent, state_dir) = required(arguments)?;
    let options = BridgeOptions {
        agent_id: agent.to_owned(),
        orca: variable("ORCA_WORKTREE_ID"),
        emit: Arc::new(|value| {
            let mut output = std::io::stdout().lock();
            writeln!(output, "{}", hub_js::stringify(value))
                .and_then(|()| output.flush())
                .is_ok()
        }),
    };
    block_on(async {
        let state = DaemonState::new(&state_dir);
        let input = BufReader::new(tokio::io::stdin());
        run_chat_bridge(
            &state,
            options,
            input,
            hub_gateway::platform::asked_to_leave(),
        )
        .await
    })
}
