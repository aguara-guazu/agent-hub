//! The native interface of a client over an owned pseudoterminal: its bytes, keys, size and
//! approvals pass through, and a notification is typed only into an empty composer.

pub mod console;
pub mod detect;
pub mod screen;

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use self::detect::{
    Turn, View, busy_hint, is_blank_prompt, is_terminal_reply, state_event, tui_invocation,
    tui_screen,
};
use self::screen::Screen;
use super::client::{ChatError, NativeChatClient, Transport, stopped};
use super::protocol::{Executable, chat_executable, missing_runtime};
use crate::Error;
use crate::js::field;
use crate::quota::now_millis;
use crate::quota::session::{Lookup, SessionQuota};
use crate::state::DaemonState;

/// A draft or an echo is not quiet yet.
const TYPING_MS: i64 = 750;
const PAINTING_MS: i64 = 150;
const PASTE_PAUSE: Duration = Duration::from_millis(100);
/// Bounds the last output of a process whose descendants keep writing.
const DRAIN_LIMIT: Duration = Duration::from_secs(1);
const RETRY: Duration = Duration::from_secs(5);
const RECHECK: Duration = Duration::from_secs(2);

/// What reaches the interface from the terminal of the person.
#[derive(Debug)]
pub enum HostEvent {
    Input(Vec<u8>),
    Resize(u16, u16),
    /// `SIGTERM` or `SIGHUP`.
    Terminate,
}

pub type Bytes = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// The terminal of the person.
pub struct Host {
    pub events: mpsc::Receiver<HostEvent>,
    pub output: Bytes,
    pub errors: Bytes,
    pub cols: u16,
    pub rows: u16,
    /// Whether the standard input is put in raw mode while the interface runs.
    pub raw: bool,
}

pub struct TuiOptions {
    pub agent_id: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub home: PathBuf,
    /// Runs the scripts of the npm installs.
    pub runtime: PathBuf,
    pub env: Lookup,
}

impl TuiOptions {
    fn search_path(&self) -> String {
        let env = |name: &str| (self.env)(name);
        let mut directories = vec![env("PATH").unwrap_or_default()];
        directories.push(self.home.join(".local/bin").to_string_lossy().into_owned());
        if cfg!(windows) {
            directories.extend(env("APPDATA").map(|base| {
                PathBuf::from(base)
                    .join("npm")
                    .to_string_lossy()
                    .into_owned()
            }));
        } else {
            directories.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
        }
        directories.retain(|directory| !directory.is_empty());
        directories.join(if cfg!(windows) { ";" } else { ":" })
    }

    /// The native conversation the arguments ask to continue.
    fn resumed(&self, kind: &str) -> Option<&str> {
        let at = self.args.iter().position(|arg| {
            [
                "--resume-id",
                "--resume",
                "resume",
                "--session",
                "--session-id",
            ]
            .contains(&arg.as_str())
                || (kind == "opencode" && arg == "-s")
        })?;
        let next = self.args.get(at + 1)?;
        (!next.starts_with('-')).then_some(next.as_str())
    }
}

fn failed(error: impl std::fmt::Display) -> Error {
    Error(error.to_string())
}

/// A version 4 identifier.
fn new_id() -> Result<String, Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(failed)?;
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let text = hex::encode(bytes);
    let part = |from, to| text.get(from..to).unwrap_or_default();
    Ok(format!(
        "tui:{}-{}-{}-{}-{}",
        part(0, 8),
        part(8, 12),
        part(12, 16),
        part(16, 20),
        part(20, 32)
    ))
}

/// An event for the broker, in the order it happened; a delivery waits for the answer to its own.
type Report = (&'static str, Option<oneshot::Sender<Result<(), ChatError>>>);

/// What the listener of the broker asks of the loop that owns the interface.
enum Request {
    Registered,
    /// Answered once the composer can take a notification.
    Ready(oneshot::Sender<()>),
    /// Types the notification when the composer is still empty; answers whether it did.
    Inject(String, oneshot::Sender<bool>),
}

struct Interface {
    kind: String,
    screen: Screen,
    writer: std::sync::mpsc::Sender<Vec<u8>>,
    events: mpsc::UnboundedSender<Report>,
    turn: Turn,
    ready: bool,
    injecting: Option<(Instant, oneshot::Sender<bool>)>,
    held: Vec<u8>,
    last_input: i64,
    last_output: i64,
    draft: bool,
    composer_seen: bool,
    input_since_blank: bool,
    /// The screen is reported only once the hub knows the session, and registering reports it.
    registered: bool,
    reported: &'static str,
    timer: Option<Instant>,
    waiting: Option<oneshot::Sender<()>>,
}

fn after(millis: u64) -> Instant {
    Instant::now() + Duration::from_millis(millis)
}

impl Interface {
    fn write(&self, bytes: Vec<u8>) {
        // A closed pseudoterminal is reported by the exit of its process.
        let _ = self.writer.send(bytes);
    }

    fn emit(&mut self, event: &'static str) {
        self.reported = event;
        let _ = self.events.send((event, None));
    }

    fn set_ready(&mut self, ready: bool) {
        self.ready = ready;
        if ready && let Some(waiting) = self.waiting.take() {
            let _ = waiting.send(());
        }
    }

    fn inspect(&mut self) {
        self.timer = None;
        let (_, cursor_y) = self.screen.cursor();
        let claude = self.kind == "claude_code";
        // Any input since the composer was last blank makes its text a draft.
        if claude && is_blank_prompt(&self.screen.row(cursor_y, false)) {
            self.input_since_blank = false;
        }
        let lines = self.screen.lines(&self.kind, self.input_since_blank);
        let view = tui_screen(&self.kind, &lines, cursor_y);
        let empty = view == View::Empty;
        self.composer_seen |= empty;
        let now = now_millis();
        let quiet = now - self.last_input >= TYPING_MS && now - self.last_output >= PAINTING_MS;
        self.turn = self
            .turn
            .advance(empty, busy_hint(&lines, cursor_y), quiet, now);
        if empty && quiet {
            self.draft = false;
        }
        let next = empty && quiet && !self.turn.pending && self.injecting.is_none();
        // A momentary lack of quiet or a draft keeps the last report; only a dialog blocks.
        let event = state_event(next, view, quiet, self.turn.pending, self.reported);
        if let Some(event) = event
            && self.registered
            && event != self.reported
        {
            self.emit(event);
        }
        if next != self.ready {
            self.set_ready(next);
        }
        let again = (empty && !quiet)
            || view == View::Dialog
            || self.turn.pending
            || self.reported == "Interrupt";
        if !next && again {
            self.timer = Some(after(if empty && !quiet { 750 } else { 2000 }));
        }
    }

    fn input(&mut self, data: Vec<u8>) {
        let text = String::from_utf8_lossy(&data);
        // Answers of the terminal are neither prompts nor drafts.
        let reply = is_terminal_reply(&text);
        if !reply {
            self.last_input = now_millis();
            self.input_since_blank = true;
            if self.composer_seen && text.contains(['\r', '\n']) && self.draft {
                self.turn = Turn::start(now_millis());
                self.draft = false;
                self.composer_seen = false;
                self.emit("UserPromptSubmit");
            } else if self.composer_seen && text.chars().any(|typed| typed > '\x1f') {
                self.draft = true;
            }
            self.ready = false;
        }
        if self.injecting.is_some() {
            self.held.extend_from_slice(&data);
        } else {
            self.write(data);
        }
        if !reply {
            self.timer = Some(after(750));
        }
    }

    fn output(&mut self, data: &[u8]) {
        self.last_output = now_millis();
        self.screen.write(data);
        self.inspect();
        self.timer = Some(after(200));
    }

    fn inject(&mut self, text: &str, done: oneshot::Sender<bool>) {
        self.inspect();
        if !self.ready {
            let _ = done.send(false);
            return;
        }
        self.injecting = Some((Instant::now() + PASTE_PAUSE, done));
        self.ready = false;
        self.turn = Turn::start(now_millis());
        self.emit("HubPromptSubmit");
        let plain: String = text
            .chars()
            .map(|c| if c < ' ' || c == '\x7f' { ' ' } else { c })
            .collect();
        self.write(format!("\x1b[200~{plain}\x1b[201~").into_bytes());
    }

    /// Submits the pasted notification and passes on what the person typed meanwhile.
    fn submit(&mut self) {
        let Some((_, done)) = self.injecting.take() else {
            return;
        };
        self.write(b"\r".to_vec());
        self.turn = Turn::start(now_millis());
        if !self.held.is_empty() {
            let held = std::mem::take(&mut self.held);
            self.write(held);
        }
        let _ = done.send(true);
    }
}

async fn pause(stop: &mut watch::Receiver<bool>, limit: Duration) {
    tokio::select! {
        () = stopped(stop) => {}
        () = tokio::time::sleep(limit) => {}
    }
}

/// Registers the conversation and hands each delivery to the interface until it can be typed.
async fn listen(
    broker: Arc<NativeChatClient>,
    requests: mpsc::Sender<Request>,
    events: mpsc::UnboundedSender<Report>,
    mut stop: watch::Receiver<bool>,
    errors: Bytes,
    mut quota: Option<SessionQuota>,
) -> Option<tokio::task::JoinHandle<()>> {
    let mut collector = None;
    while !*stop.borrow() {
        let outcome = match broker.start(std::process::id()).await {
            Ok(_) => {
                let _ = requests.send(Request::Registered).await;
                if let Some(quota) = quota.take() {
                    collector = Some(tokio::spawn(quota.run(stop.clone())));
                }
                let (requests, events) = (&requests, &events);
                let ended = stop.clone();
                broker
                    .listen(&mut stop, false, |text| {
                        deliver(requests, events, ended.clone(), text)
                    })
                    .await
            }
            Err(error) => Err(error),
        };
        let Err(error) = outcome else {
            break;
        };
        // Missing authorization is not repaired by retrying; the interface stays usable.
        if error.is_fatal() {
            errors(format!("\r\nAgent Hub: {error}\r\n").as_bytes());
            break;
        }
        pause(&mut stop, RETRY).await;
    }
    collector
}

/// The broker marks a delivery as notified when it hands it over: it is typed eventually.
async fn deliver(
    requests: &mpsc::Sender<Request>,
    events: &mpsc::UnboundedSender<Report>,
    mut stop: watch::Receiver<bool>,
    text: String,
) -> Result<(), ChatError> {
    while !*stop.borrow() {
        let (ready, becomes) = oneshot::channel();
        if requests.send(Request::Ready(ready)).await.is_err() {
            break;
        }
        tokio::select! {
            () = stopped(&mut stop) => break,
            answer = becomes => if answer.is_err() { break },
        }
        // The delivery may have waited behind a draft while its recipient was removed.
        let (sent, answered) = oneshot::channel();
        if events.send(("Heartbeat", Some(sent))).is_err() {
            break;
        }
        let Ok(answer) = answered.await else {
            break;
        };
        answer?;
        let (done, typed) = oneshot::channel();
        if requests
            .send(Request::Inject(text.clone(), done))
            .await
            .is_err()
            || typed.await.unwrap_or(true)
        {
            break;
        }
    }
    Ok(())
}

/// Help, version and piped commands keep their native behavior and create no agent.
pub fn passes_through(args: &[String], interactive: bool) -> bool {
    !interactive
        || args
            .iter()
            .any(|arg| ["--help", "-h", "--version", "-V"].contains(&arg.as_str()))
}

struct Prepared {
    kind: String,
    executable: Executable,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

fn prepare(state: &DaemonState, options: &TuiOptions) -> Result<Prepared, Error> {
    let snapshot = state
        .load_snapshot(&options.agent_id)
        .ok_or_else(|| failed("Sincronizá este cliente con Agent Hub antes de abrirlo."))?;
    let kind = field(&snapshot, "cli_kind");
    let (command, args) = tui_invocation(&kind, &options.args)?;
    let search = options.search_path();
    let executable = chat_executable(command, &search, &options.runtime, cfg!(windows));
    if let Some(reason) = missing_runtime(&executable, &search, cfg!(windows)) {
        return Err(failed(reason));
    }
    Ok(Prepared {
        kind,
        executable,
        args,
        env: vec![("PATH".into(), search)],
    })
}

/// Runs the client with the standard streams of this process.
pub async fn run_native(state: &DaemonState, options: &TuiOptions) -> Result<i32, Error> {
    let prepared = prepare(state, options)?;
    let status = tokio::process::Command::new(&prepared.executable.command)
        .args(&prepared.executable.prefix)
        .args(&prepared.args)
        .envs(prepared.env)
        .status()
        .await
        .map_err(failed)?;
    Ok(status.code().unwrap_or(1))
}

/// Runs the native interface until its process ends.
pub async fn run_chat_tui(
    state: &DaemonState,
    options: TuiOptions,
    mut host: Host,
) -> Result<i32, Error> {
    let Prepared {
        kind,
        executable,
        args,
        mut env,
    } = prepare(state, &options)?;
    let bindings = state.root().join("tui-sessions").join(&options.agent_id);
    let resumed = hub_gateway::tui_session::resumed_tui_session(&bindings, options.resumed(&kind));
    let id = match resumed {
        Some(id) => id,
        None => new_id()?,
    };
    let cwd = options.cwd.to_string_lossy().into_owned();
    let orca = (options.env)("ORCA_WORKTREE_ID");
    let broker = Arc::new(NativeChatClient::new(
        state,
        &options.agent_id,
        &id,
        &cwd,
        Transport::TuiPrompt,
        orca.as_deref(),
    )?);

    let size = |cols, rows| PtySize {
        cols,
        rows,
        pixel_width: 0,
        pixel_height: 0,
    };
    let pair = native_pty_system()
        .openpty(size(host.cols, host.rows))
        .map_err(failed)?;
    let mut command = CommandBuilder::new(&executable.command);
    command.args(&executable.prefix);
    command.args(&args);
    command.cwd(&options.cwd);
    let term = (options.env)("TERM").filter(|term| !term.is_empty());
    env.extend([
        (
            "TERM".into(),
            term.unwrap_or_else(|| "xterm-256color".into()),
        ),
        (
            "AGENTHUB_TUI_BINDINGS".into(),
            bindings.to_string_lossy().into_owned(),
        ),
        ("AGENTHUB_TUI_SESSION".into(), id),
        ("AGENTHUB_TUI_AGENT".into(), options.agent_id.clone()),
        ("AGENTHUB_TUI_KEY".into(), broker.key.clone()),
    ]);
    if !executable.prefix.is_empty() {
        env.push(("ELECTRON_RUN_AS_NODE".into(), "1".into()));
    }
    for (name, value) in &env {
        command.env(name, value);
    }
    let _raw = host
        .raw
        .then(console::RawMode::enter)
        .transpose()
        .map_err(failed)?;
    let mut reader = pair.master.try_clone_reader().map_err(failed)?;
    let mut writer = pair.master.take_writer().map_err(failed)?;
    let mut child = pair.slave.spawn_command(command).map_err(failed)?;
    drop(pair.slave);
    let mut killer = child.clone_killer();

    // The pseudoterminal blocks: one thread reads it, one writes it and one waits its process.
    let (painted, mut paint) = mpsc::channel::<Vec<u8>>(16);
    std::thread::spawn(move || {
        let mut chunk = [0; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    let data = chunk.get(..read).unwrap_or_default().to_vec();
                    if painted.blocking_send(data).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    let (typed, keys) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        while let Ok(data) = keys.recv() {
            if writer
                .write_all(&data)
                .and_then(|()| writer.flush())
                .is_err()
            {
                break;
            }
        }
    });
    let (exited, mut exit) = oneshot::channel();
    std::thread::spawn(move || {
        // A death by signal ends with code 0, as `node-pty` reports it.
        let _ = exited.send(child.wait().map(|status| match status.signal() {
            Some(_) => 0,
            None => status.exit_code(),
        }));
    });

    let (finish, stop) = watch::channel(false);
    let (events, mut queued) = mpsc::unbounded_channel::<Report>();
    let reporting = broker.clone();
    let reporter = tokio::spawn(async move {
        while let Some((event, answer)) = queued.recv().await {
            let sent = reporting.send(event).await;
            if let Some(answer) = answer {
                let _ = answer.send(sent.map(drop));
            }
        }
    });
    let (requests, mut asked) = mpsc::channel(4);
    // Claude Code reports its own quota.
    let quota = (kind != "claude_code").then(|| SessionQuota {
        root: state.root().to_path_buf(),
        cli: kind.clone(),
        executable: executable.clone(),
        args: options.args.clone(),
        cwd: options.cwd.clone(),
        env: env.first().cloned().into_iter().collect(),
        lookup: options.env.clone(),
        broker: broker.clone(),
        protocol: None,
    });
    let listener = tokio::spawn(listen(
        broker.clone(),
        requests,
        events.clone(),
        stop,
        host.errors.clone(),
        quota,
    ));

    let mut interface = Interface {
        kind,
        screen: Screen::new(host.cols, host.rows),
        writer: typed,
        events,
        turn: Turn::default(),
        ready: false,
        injecting: None,
        held: Vec::new(),
        last_input: 0,
        last_output: 0,
        draft: false,
        composer_seen: false,
        input_since_blank: false,
        registered: false,
        reported: "",
        timer: None,
        waiting: None,
    };
    interface.inspect();
    let mut recheck = tokio::time::interval(RECHECK);
    let mut hosted = true;
    let mut painting = true;
    // The listener drops its end when the hub refuses the session for good.
    let mut listening = true;
    let code = loop {
        let timer = interface.timer;
        let paste = interface.injecting.as_ref().map(|(at, _)| *at);
        tokio::select! {
            data = paint.recv(), if painting => match data {
                Some(data) => {
                    (host.output)(&data);
                    interface.output(&data);
                }
                None => painting = false,
            },
            event = host.events.recv(), if hosted => match event {
                Some(HostEvent::Input(data)) => interface.input(data),
                Some(HostEvent::Resize(cols, rows)) => {
                    interface.screen.resize(cols, rows);
                    let _ = pair.master.resize(size(cols, rows));
                    interface.inspect();
                }
                Some(HostEvent::Terminate) | None => {
                    hosted = false;
                    let _ = finish.send(true);
                    let _ = killer.kill();
                }
            },
            status = &mut exit => break status.map_err(failed).and_then(|status| status.map_err(failed)),
            request = asked.recv(), if listening => match request {
                Some(Request::Registered) => {
                    interface.registered = true;
                    interface.reported = "";
                    interface.inspect();
                }
                Some(Request::Ready(waiting)) => {
                    interface.waiting = Some(waiting);
                    interface.inspect();
                    let ready = interface.ready;
                    interface.set_ready(ready);
                }
                Some(Request::Inject(text, done)) => interface.inject(&text, done),
                None => listening = false,
            },
            () = tokio::time::sleep_until(timer.unwrap_or_else(Instant::now)), if timer.is_some() => interface.inspect(),
            () = tokio::time::sleep_until(paste.unwrap_or_else(Instant::now)), if paste.is_some() => interface.submit(),
            _ = recheck.tick(), if interface.waiting.is_some() => interface.inspect(),
        }
    };
    // What the process wrote before ending.
    let drained = async {
        while let Ok(Some(data)) = tokio::time::timeout(PASTE_PAUSE, paint.recv()).await {
            (host.output)(&data);
        }
    };
    let _ = tokio::time::timeout(DRAIN_LIMIT, drained).await;

    let _ = finish.send(true);
    drop(interface);
    drop(asked);
    if let Ok(Some(collector)) = listener.await {
        let _ = collector.await;
    }
    let _ = reporter.await;
    let _ = broker.send("SessionEnd").await;
    code.map(|code| i32::try_from(code).unwrap_or(1))
}
