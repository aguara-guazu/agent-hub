//! `supervisor.ts`: keeps a process of the app alive while the app runs.
//!
//! The child keeps its standard input open as a life line: when this process dies, the child reads
//! its end and leaves. Stopping it asks first (SIGTERM, or the end of its input on Windows) and
//! forces it after a grace.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_gateway::platform::{Signal, kill_tree};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::lock;

/// Length in UTF-16 units at which a line without end is given as it is.
const LONGEST_LINE: usize = 64_000;

/// How long the end of a process waits for what it left written.
const LAST_WORDS: Duration = Duration::from_millis(200);

/// Variables laid over the ones of this process. `None` removes one.
pub type Variables = Vec<(String, Option<OsString>)>;

/// Read at every start of the child, so that what changes reaches the next one.
pub type Environment = Arc<dyn Fn() -> Variables + Send + Sync>;

pub struct Options {
    pub command: PathBuf,
    pub args: Vec<OsString>,
    pub environment: Environment,
    pub max_restarts: u32,
    /// Restarts are counted within this time.
    pub restart_window: Duration,
    /// Wait before the first restart; the n-th one waits n times this.
    pub restart_backoff: Duration,
    pub stop_grace: Duration,
}

impl Options {
    pub fn new(command: PathBuf, args: Vec<OsString>) -> Self {
        Self {
            command,
            args,
            environment: Arc::new(Vec::new),
            max_restarts: 5,
            restart_window: Duration::from_secs(60),
            restart_backoff: Duration::from_millis(500),
            stop_grace: Duration::from_secs(5),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Stopped,
    Starting,
    Running,
    Restarting,
    Stopping,
    Failed,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Restarting => "restarting",
            Self::Stopping => "stopping",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    State(State),
    Exit {
        code: Option<i32>,
        signal: Option<String>,
    },
    /// One line of the output of the child.
    Log(String),
    Error(String),
}

/// Hears the events. It may ask the supervisor, but it runs inside its tasks.
pub type Listener = Arc<dyn Fn(&Event) + Send + Sync>;

#[derive(Clone, Copy)]
enum Order {
    Terminate,
    Kill,
}

struct Process {
    pid: u32,
    orders: mpsc::UnboundedSender<Order>,
    exited: watch::Receiver<bool>,
}

#[derive(Default)]
struct Machine {
    state: State,
    restarts: u32,
    window_start: Option<Instant>,
    stopping: bool,
    /// The stop in course, shared by all who ask for it.
    stop: Option<watch::Receiver<bool>>,
    holds: u32,
    restart_pending: bool,
    process: Option<Process>,
}

impl Machine {
    fn set(&mut self, next: State, events: &mut Vec<Event>) {
        if self.state != next {
            self.state = next;
            events.push(Event::State(next));
        }
    }
}

struct Inner {
    options: Options,
    listener: Listener,
    machine: Mutex<Machine>,
}

/// Its methods are called from within a Tokio runtime.
#[derive(Clone)]
pub struct Supervisor(Arc<Inner>);

/// A hold on the restarts. It stays until `release`: dropping it does not release.
pub struct Hold(Supervisor);

impl Hold {
    pub fn release(self) {
        let supervisor = self.0;
        supervisor.change(|machine, events| {
            machine.holds = machine.holds.saturating_sub(1);
            if machine.holds == 0
                && std::mem::take(&mut machine.restart_pending)
                && !machine.stopping
            {
                supervisor.unexpected_exit(machine, events);
            }
        });
    }
}

impl Supervisor {
    pub fn new(options: Options, listener: Listener) -> Self {
        Self(Arc::new(Inner {
            options,
            listener,
            machine: Mutex::default(),
        }))
    }

    pub fn state(&self) -> State {
        lock(&self.0.machine).state
    }

    pub fn pid(&self) -> Option<u32> {
        lock(&self.0.machine)
            .process
            .as_ref()
            .map(|child| child.pid)
    }

    /// Changes the machine and tells what happened once it is free again.
    fn change<T>(&self, change: impl FnOnce(&mut Machine, &mut Vec<Event>) -> T) -> T {
        let mut events = Vec::new();
        let result = change(&mut lock(&self.0.machine), &mut events);
        for event in &events {
            (self.0.listener)(event);
        }
        result
    }

    /// Starts the child if it is not running.
    pub fn start(&self) {
        self.change(|machine, events| {
            if machine.process.is_some()
                || machine.state == State::Starting
                || machine.stop.is_some()
            {
                return;
            }
            machine.stopping = false;
            machine.window_start = Some(Instant::now());
            machine.restarts = 0;
            self.spawn(machine, events);
        });
    }

    fn spawn(&self, machine: &mut Machine, events: &mut Vec<Event>) {
        let starting = if machine.restarts > 0 {
            State::Restarting
        } else {
            State::Starting
        };
        machine.set(starting, events);
        let options = &self.0.options;
        let mut command = Command::new(&options.command);
        crate::appimage::clean(command.as_std_mut());
        command.args(&options.args);
        for (name, value) in (options.environment)() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        command
            .env("AGENTHUB_STDIN_LIFELINE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let spawned = command.spawn().map_err(|error| {
            let code =
                crate::http::code_of(error.kind()).map_or_else(|| error.to_string(), str::to_owned);
            format!("spawn {} {code}", options.command.display())
        });
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                machine.set(State::Failed, events);
                events.push(Event::Error(error));
                return;
            }
        };
        let (orders, taken) = mpsc::unbounded_channel();
        let (gone, exited) = watch::channel(false);
        // A child that was not waited for yet has its pid.
        let pid = child.id().unwrap_or_default();
        machine.process = Some(Process {
            pid,
            orders,
            exited,
        });
        machine.set(State::Running, events);
        // Both outputs are always read: a pipe without a reader fills and blocks the child.
        let mut said = JoinSet::new();
        if let Some(output) = child.stdout.take() {
            said.spawn(self.clone().read(output));
        }
        if let Some(output) = child.stderr.take() {
            said.spawn(self.clone().read(output));
        }
        // Taken out: `Child::wait` closes the input that it still holds.
        let input = child.stdin.take();
        tokio::spawn(self.clone().attend(child, input, said, taken, gone));
    }

    async fn read(self, mut output: impl AsyncRead + Unpin) {
        let mut lines = Lines::default();
        let mut chunk = [0; 8192];
        loop {
            match output.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => {
                    for line in lines.push(&chunk[..read]) {
                        (self.0.listener)(&Event::Log(line));
                    }
                }
                Err(_) => return,
            }
        }
        if let Some(line) = lines.end() {
            (self.0.listener)(&Event::Log(line));
        }
    }

    async fn attend(
        self,
        mut child: Child,
        mut input: Option<ChildStdin>,
        mut said: JoinSet<()>,
        mut orders: mpsc::UnboundedReceiver<Order>,
        gone: watch::Sender<bool>,
    ) {
        let pid = child.id().unwrap_or_default();
        let status = loop {
            tokio::select! {
                status = child.wait() => break status,
                Some(order) = orders.recv() => match order {
                    // On Windows any signal ends the process at once, without its handlers.
                    Order::Terminate if cfg!(windows) && input.is_some() => drop(input.take()),
                    Order::Terminate => {
                        let _ = kill_tree(pid, Signal::Terminate);
                    }
                    Order::Kill => {
                        if cfg!(windows) {
                            let _ = kill_tree(pid, Signal::Kill);
                        }
                        let _ = child.start_kill();
                    }
                },
            }
        };
        // What it said last goes before its end. Somebody it started may still hold the pipes.
        let all = async { while said.join_next().await.is_some() {} };
        let _ = tokio::time::timeout(LAST_WORDS, all).await;
        said.detach_all();
        let (code, signal) = ending(status.ok());
        self.change(|machine, events| {
            machine.process = None;
            events.push(Event::Exit { code, signal });
            if machine.stopping {
                machine.set(State::Stopped, events);
            } else {
                self.unexpected_exit(machine, events);
            }
        });
        let _ = gone.send(true);
    }

    fn unexpected_exit(&self, machine: &mut Machine, events: &mut Vec<Event>) {
        if machine.holds > 0 {
            machine.restart_pending = true;
            machine.set(State::Restarting, events);
            events.push(Event::Log(
                "[supervisor] el proceso terminó con una retención activa; no se reinicia hasta \
                 liberarla"
                    .to_owned(),
            ));
            return;
        }
        let now = Instant::now();
        let options = &self.0.options;
        if machine
            .window_start
            .is_none_or(|start| now - start > options.restart_window)
        {
            machine.window_start = Some(now);
            machine.restarts = 0;
        }
        machine.restarts += 1;
        if machine.restarts > options.max_restarts {
            machine.set(State::Failed, events);
            events.push(Event::Error(format!(
                "core excedió {} reinicios en la ventana",
                options.max_restarts
            )));
            return;
        }
        let backoff = options.restart_backoff * machine.restarts;
        machine.set(State::Restarting, events);
        let supervisor = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(backoff).await;
            supervisor.change(|machine, events| {
                if machine.stopping {
                    machine.set(State::Stopped, events);
                } else {
                    supervisor.spawn(machine, events);
                }
            });
        });
    }

    pub async fn stop(&self) {
        self.stop_within(self.0.options.stop_grace).await;
    }

    /// Stops the child with another grace. A stop in course is shared.
    pub async fn stop_within(&self, grace: Duration) {
        let done = self.change(|machine, events| {
            if let Some(done) = &machine.stop {
                return Some(done.clone());
            }
            machine.stopping = true;
            let Some(child) = &machine.process else {
                machine.set(State::Stopped, events);
                return None;
            };
            let (orders, exited) = (child.orders.clone(), child.exited.clone());
            machine.set(State::Stopping, events);
            let (told, done) = watch::channel(false);
            machine.stop = Some(done.clone());
            tokio::spawn(self.clone().end(orders, exited, grace, told));
            Some(done)
        });
        if let Some(mut done) = done {
            let _ = done.wait_for(|done| *done).await;
        }
    }

    async fn end(
        self,
        orders: mpsc::UnboundedSender<Order>,
        mut exited: watch::Receiver<bool>,
        grace: Duration,
        done: watch::Sender<bool>,
    ) {
        let _ = orders.send(Order::Terminate);
        if !left_within(&mut exited, grace).await {
            let current = lock(&self.0.machine)
                .process
                .as_ref()
                .map(|child| (child.orders.clone(), child.exited.clone()));
            if let Some((orders, mut exited)) = current {
                let _ = orders.send(Order::Kill);
                left_within(&mut exited, grace).await;
            }
        }
        self.change(|machine, events| {
            machine.process = None;
            machine.stop = None;
            machine.set(State::Stopped, events);
        });
        let _ = done.send(true);
    }

    pub fn hold(&self) -> Hold {
        lock(&self.0.machine).holds += 1;
        Hold(self.clone())
    }
}

async fn left_within(exited: &mut watch::Receiver<bool>, time: Duration) -> bool {
    tokio::time::timeout(time, exited.wait_for(|gone| *gone))
        .await
        .is_ok()
}

fn ending(status: Option<ExitStatus>) -> (Option<i32>, Option<String>) {
    let Some(status) = status else {
        return (None, None);
    };
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        let name = match signal {
            1 => "SIGHUP",
            2 => "SIGINT",
            6 => "SIGABRT",
            9 => "SIGKILL",
            11 => "SIGSEGV",
            15 => "SIGTERM",
            _ => return (None, Some(signal.to_string())),
        };
        return (None, Some(name.to_owned()));
    }
    (status.code(), None)
}

/// Cuts the output of a child into lines, without the blank ones.
#[derive(Default)]
struct Lines {
    rest: Vec<u8>,
}

impl Lines {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.rest.extend_from_slice(chunk);
        let mut lines = Vec::new();
        let mut start = 0;
        while let Some(end) = self.rest[start..].iter().position(|byte| *byte == b'\n') {
            let line = &self.rest[start..start + end];
            keep(&mut lines, line.strip_suffix(b"\r").unwrap_or(line));
            start += end + 1;
        }
        self.rest.drain(..start);
        // A character cut by the chunk waits for its other bytes.
        let whole = match std::str::from_utf8(&self.rest) {
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            _ => self.rest.len(),
        };
        if hub_js::utf16_len(&String::from_utf8_lossy(&self.rest[..whole])) > LONGEST_LINE {
            keep(&mut lines, &self.rest[..whole]);
            self.rest.drain(..whole);
        }
        lines
    }

    fn end(&mut self) -> Option<String> {
        let mut lines = Vec::new();
        keep(&mut lines, &std::mem::take(&mut self.rest));
        lines.pop()
    }
}

fn keep(lines: &mut Vec<String>, line: &[u8]) {
    let line = String::from_utf8_lossy(line);
    if !line.trim().is_empty() {
        lines.push(line.into_owned());
    }
}
