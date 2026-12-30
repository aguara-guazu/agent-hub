//! One persistent CLI process and one native session speaking JSON lines (`chat-protocol.ts`).
//! Requests are never replayed after a broken pipe.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hub_gateway::platform::codex_native_launch;
use hub_js::JsValue;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::js::{coerce, number, object, set, text};

const CLOSE_GRACE: Duration = Duration::from_secs(3);
/// How long the output of an ended process is read. A grandchild may hold it open for good.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_TIMEOUT: Duration = Duration::from_secs(60);
const STREAM_START_TIMEOUT: Duration = Duration::from_secs(30);
const CLIENT_VERSION: &str = "0.10.1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Acp,
    Antigravity,
    Codex,
}

/// How to run a client: a binary, or a script behind a runtime given in `prefix`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Executable {
    pub command: String,
    pub prefix: Vec<String>,
}

/// The first `command` of `search_path`; the bare name when there is none. The npm installs of
/// Codex and Gemini on Windows run their script with `runtime`.
pub fn chat_executable(
    command: &str,
    search_path: &str,
    runtime: &Path,
    windows: bool,
) -> Executable {
    let found = |command: String, prefix: Vec<String>| Executable { command, prefix };
    let separator = if windows { ';' } else { ':' };
    let suffix = if windows { ".exe" } else { "" };
    for directory in search_path.split(separator).filter(|item| !item.is_empty()) {
        let directory = PathBuf::from(directory);
        let binary = directory.join(format!("{command}{suffix}"));
        if binary.exists() {
            return found(binary.to_string_lossy().into_owned(), Vec::new());
        }
        let package = match command {
            "codex" if windows => "node_modules/@openai/codex",
            "gemini" if windows => "node_modules/@google/gemini-cli",
            _ => continue,
        };
        if let Some(script) = package_bin(&directory.join(package), command) {
            return found(
                runtime.to_string_lossy().into_owned(),
                vec![script.to_string_lossy().into_owned()],
            );
        }
    }
    found(command.to_owned(), Vec::new())
}

/// The failure to show when `executable` is a script of an npm install and `search_path` holds no
/// Node.js to run it.
pub fn missing_runtime(
    executable: &Executable,
    search_path: &str,
    windows: bool,
) -> Option<&'static str> {
    if executable.prefix.is_empty() || executable.command != crate::SCRIPT_RUNTIME {
        return None;
    }
    let separator = if windows { ';' } else { ':' };
    let suffix = if windows { ".exe" } else { "" };
    let name = format!("{}{suffix}", crate::SCRIPT_RUNTIME);
    let mut directories = search_path.split(separator).filter(|item| !item.is_empty());
    let found = directories.any(|directory| Path::new(directory).join(&name).exists());
    (!found).then_some(
        "Falta Node.js: instalalo y dejalo en el PATH para usar esta CLI instalada con npm.",
    )
}

fn package_bin(package: &Path, command: &str) -> Option<PathBuf> {
    let manifest = std::fs::read(package.join("package.json")).ok()?;
    let manifest = hub_js::parse(&String::from_utf8_lossy(&manifest)).ok()?;
    let bin = match manifest.get("bin")? {
        JsValue::String(single) => single.to_string_lossy(),
        other => other.get(command)?.as_str_units()?.to_string_lossy(),
    };
    Some(package.join(bin)).filter(|script| script.exists())
}

/// SIGTERM, then a kill when the process has not exited after `grace`. Windows has no SIGTERM:
/// both end it at once.
pub(crate) async fn terminate(child: &mut Child, grace: Duration) {
    #[cfg(unix)]
    if let Some(pid) = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    #[cfg(windows)]
    let _ = child.start_kill();
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolError(pub String);

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolError {}

fn error(message: &str) -> ProtocolError {
    ProtocolError(message.to_owned())
}

/// Answers a permission the CLI asks for. Only the person at the terminal can grant one.
pub type Permission =
    Arc<dyn Fn(JsValue) -> Pin<Box<dyn Future<Output = JsValue> + Send>> + Send + Sync>;
pub type Output = Arc<dyn Fn(&str) + Send + Sync>;
/// Observers of the side notifications of a session; they never settle a conversation.
pub type Observer = Arc<dyn Fn(&str, &JsValue) + Send + Sync>;

/// What a protocol shows and asks while it runs.
#[derive(Clone)]
pub struct Handlers {
    pub output: Output,
    pub permission: Permission,
}

impl Default for Handlers {
    /// Shows nothing and cancels every permission.
    fn default() -> Self {
        Self {
            output: Arc::new(|_| {}),
            permission: Arc::new(|_| Box::pin(async { object([]) })),
        }
    }
}

/// A server a session is started with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

type Answer = Result<JsValue, ProtocolError>;

#[derive(Default)]
struct State {
    failed: Option<ProtocolError>,
    waiting: HashMap<u64, oneshot::Sender<Answer>>,
    session_id: String,
    turn_id: String,
    turn: Option<oneshot::Sender<Answer>>,
    /// The conversation id a stream announces when it starts.
    stream: Option<Answer>,
    quota: Option<Observer>,
    session_info: Option<Observer>,
    /// Extra `_meta` of every ACP prompt.
    prompt_meta: Option<JsValue>,
}

/// A packet in turn for the input of the process.
struct Line {
    bytes: Vec<u8>,
    written: oneshot::Sender<()>,
}

struct Shared {
    format: Format,
    handlers: Handlers,
    /// The only way to the input: one task writes each line whole.
    lines: mpsc::UnboundedSender<Line>,
    /// Ends that task, which drops the input and what is still queued.
    closing: watch::Sender<bool>,
    state: Mutex<State>,
    changed: watch::Sender<u64>,
    /// Asks the owner of the process to terminate or kill it.
    signal: watch::Sender<Signal>,
    #[cfg(unix)]
    pid: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Signal {
    #[default]
    None,
    /// Raised on Windows only: Unix sends `SIGINT` to the process directly.
    Interrupt,
    Terminate,
    Kill,
}

impl Signal {
    /// The name 1.0.x reports for a process it ended itself.
    fn name(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Interrupt => Some("SIGINT"),
            Self::Terminate => Some("SIGTERM"),
            Self::Kill => Some("SIGKILL"),
        }
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn notify(&self) {
        self.changed.send_modify(|count| *count += 1);
    }

    fn fail(&self, failure: ProtocolError) {
        {
            let mut state = self.state();
            if state.failed.is_some() {
                return;
            }
            state.failed = Some(failure.clone());
            for (_, waiter) in state.waiting.drain() {
                let _ = waiter.send(Err(failure.clone()));
            }
            if let Some(turn) = state.turn.take() {
                let _ = turn.send(Err(failure.clone()));
            }
            state.stream.get_or_insert(Err(failure));
        }
        self.notify();
        self.raise(Signal::Terminate);
    }

    fn raise(&self, wanted: Signal) {
        self.signal.send_if_modified(|current| {
            let raised = wanted > *current;
            if raised {
                *current = wanted;
            }
            raised
        });
    }

    /// Queues the packet on the first poll and waits for it to be written. Dropping the wait
    /// leaves the line in its place.
    async fn write(&self, packet: &JsValue) -> Result<(), ProtocolError> {
        let closed = || error("La sesión de CLI está cerrada.");
        if self.state().failed.is_some() || *self.closing.borrow() {
            return Err(closed());
        }
        let bytes = format!("{}\n", hub_js::stringify(packet)).into_bytes();
        let (written, done) = oneshot::channel();
        self.lines
            .send(Line { bytes, written })
            .map_err(|_| closed())?;
        done.await.map_err(|_| closed())
    }
}

async fn write_lines(
    mut pipe: ChildStdin,
    mut lines: mpsc::UnboundedReceiver<Line>,
    shared: Arc<Shared>,
) {
    let mut closing = shared.closing.subscribe();
    let writing = async {
        while let Some(line) = lines.recv().await {
            if shared.state().failed.is_some() {
                break;
            }
            let written = async {
                pipe.write_all(&line.bytes).await?;
                pipe.flush().await
            };
            if let Err(failure) = written.await {
                shared.fail(ProtocolError(failure.to_string()));
                break;
            }
            // The request may have expired meanwhile.
            let _ = line.written.send(());
        }
    };
    tokio::select! {
        biased;
        () = async { let _ = closing.wait_for(|closing| *closing).await; } => {}
        () = writing => {}
    }
}

fn exit_reason(status: ExitStatus) -> String {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return match signal {
            1 => "SIGHUP".into(),
            2 => "SIGINT".into(),
            6 => "SIGABRT".into(),
            9 => "SIGKILL".into(),
            11 => "SIGSEGV".into(),
            15 => "SIGTERM".into(),
            other => other.to_string(),
        };
    }
    status
        .code()
        .map_or_else(|| "null".into(), |code| code.to_string())
}

#[cfg(unix)]
fn send_signal(pid: Option<u32>, signal: rustix::process::Signal) {
    if let Some(pid) = pid
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(pid, signal);
    }
}

/// Owns the process: applies what is asked of it and reports how it ended.
async fn supervise(
    mut child: Child,
    shared: Arc<Shared>,
    readers: Vec<JoinHandle<()>>,
    ended: watch::Sender<bool>,
) {
    let mut signal = shared.signal.subscribe();
    // Windows has no signals: a killed process exits with code 1, and 1.0.x reports the signal
    // that was asked for instead.
    let mut sent = None;
    let status = loop {
        let wanted = *signal.borrow_and_update();
        match wanted {
            Signal::None => {}
            #[cfg(unix)]
            Signal::Terminate => send_signal(shared.pid, rustix::process::Signal::TERM),
            _ => {
                // A process that already ended keeps its own exit code.
                let running = matches!(child.try_wait(), Ok(None));
                if child.start_kill().is_ok() && running {
                    sent = wanted.name();
                }
            }
        }
        tokio::select! {
            status = child.wait() => break status,
            changed = signal.changed() => {
                if changed.is_err() {
                    let _ = child.start_kill();
                }
            }
        }
    };
    let reason = match (status, sent) {
        (Ok(_), Some(name)) if cfg!(windows) => name.to_owned(),
        (status, _) => status.map_or_else(|failure| failure.to_string(), exit_reason),
    };
    // What the process wrote before ending may answer the requests in course.
    let drained = async {
        for reader in readers {
            let _ = reader.await;
        }
    };
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, drained).await;
    shared.fail(ProtocolError(format!("La CLI terminó ({reason}).")));
    shared.closing.send_replace(true);
    let _ = ended.send(true);
}

pub struct Launch<'a> {
    pub command: &'a str,
    pub args: &'a [String],
    pub cwd: &'a Path,
    /// Set over the environment of this process.
    pub env: &'a [(String, String)],
}

pub struct ChatProtocol {
    shared: Arc<Shared>,
    ended: watch::Receiver<bool>,
    sequence: std::sync::atomic::AtomicU64,
    initialized: tokio::sync::Mutex<Option<JsValue>>,
}

impl Drop for ChatProtocol {
    fn drop(&mut self) {
        if !*self.ended.borrow() {
            self.shared.raise(Signal::Kill);
        }
    }
}

impl ChatProtocol {
    pub fn spawn(format: Format, launch: &Launch<'_>) -> Result<Self, ProtocolError> {
        Self::spawn_with(format, launch, Handlers::default())
    }

    pub fn spawn_with(
        format: Format,
        launch: &Launch<'_>,
        handlers: Handlers,
    ) -> Result<Self, ProtocolError> {
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        // npm's Codex launcher opens a console window for codex.exe on Windows.
        let native = launch.args.first().and_then(|script| {
            codex_native_launch(Path::new(script), launch.env, arch, cfg!(windows))
        });
        let mut command = match &native {
            Some(native) => {
                let mut command = Command::new(&native.command);
                command.args(&launch.args[1..]);
                command
            }
            None => {
                let mut command = Command::new(launch.command);
                command.args(launch.args);
                command
            }
        };
        command
            .current_dir(launch.cwd)
            .envs(launch.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(native) = &native {
            command.envs(native.env.iter().map(|(name, value)| (name, value)));
        }
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command
            .spawn()
            .map_err(|failure| ProtocolError(failure.to_string()))?;
        let (lines, queued) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            format,
            handlers,
            lines,
            closing: watch::Sender::new(false),
            state: Mutex::default(),
            changed: watch::Sender::new(0),
            signal: watch::Sender::new(Signal::None),
            #[cfg(unix)]
            pid: child.id(),
        });
        if let Some(input) = child.stdin.take() {
            tokio::spawn(write_lines(input, queued, shared.clone()));
        }
        let mut readers = Vec::new();
        if let Some(mut errors) = child.stderr.take() {
            let output = shared.handlers.output.clone();
            readers.push(tokio::spawn(async move {
                let mut buffer = [0; 4096];
                while let Ok(read @ 1..) = errors.read(&mut buffer).await {
                    output(&String::from_utf8_lossy(&buffer[..read]));
                }
            }));
        }
        if let Some(stream) = child.stdout.take() {
            let shared = shared.clone();
            readers.push(tokio::spawn(async move {
                let mut lines = BufReader::new(stream).split(b'\n');
                while let Ok(Some(line)) = lines.next_segment().await {
                    let handled = match hub_js::parse(&String::from_utf8_lossy(&line)) {
                        Ok(packet) => receive(&shared, packet).await,
                        Err(_) => Err(error(
                            "La CLI emitió una respuesta inválida para el protocolo de chat.",
                        )),
                    };
                    if let Err(failure) = handled {
                        shared.fail(failure);
                    }
                }
            }));
        }
        let (sender, ended) = watch::channel(false);
        tokio::spawn(supervise(child, shared.clone(), readers, sender));
        Ok(Self {
            shared,
            ended,
            sequence: 0.into(),
            initialized: tokio::sync::Mutex::new(None),
        })
    }

    /// Resolves when the process has ended.
    pub async fn closed(&self) {
        let mut ended = self.ended.clone();
        let _ = ended.wait_for(|ended| *ended).await;
    }

    pub fn session_id(&self) -> String {
        self.shared.state().session_id.clone()
    }

    pub fn on_quota_changed(&self, observer: Option<Observer>) {
        self.shared.state().quota = observer;
    }

    pub fn on_session_info(&self, observer: Option<Observer>) {
        self.shared.state().session_info = observer;
    }

    pub fn set_prompt_meta(&self, meta: Option<JsValue>) {
        self.shared.state().prompt_meta = meta;
    }

    /// A request answered within `limit`; without one it waits for the answer or the end.
    async fn exchange(&self, method: &str, params: JsValue, limit: Option<Duration>) -> Answer {
        let id = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.shared.state();
            if state.failed.is_some() {
                return Err(error("La sesión de CLI está cerrada."));
            }
            state.waiting.insert(id, sender);
        }
        let packet = object([
            ("jsonrpc", text("2.0")),
            ("id", number(id)),
            ("method", text(method)),
            ("params", params),
        ]);
        let answer = async {
            self.shared.write(&packet).await?;
            receiver
                .await
                .unwrap_or_else(|_| Err(error("La sesión de CLI está cerrada.")))
        };
        let answer = match limit {
            Some(limit) => tokio::time::timeout(limit, answer)
                .await
                .unwrap_or_else(|_| Err(ProtocolError(format!("La CLI no respondió a {method}.")))),
            None => answer.await,
        };
        self.shared.state().waiting.remove(&id);
        answer
    }

    pub async fn request(&self, method: &str, params: JsValue, limit: Duration) -> Answer {
        self.exchange(method, params, Some(limit)).await
    }

    /// Initialize only: no conversation, MCP servers or inference are started.
    pub async fn initialize(&self, limit: Duration) -> Answer {
        let mut initialized = self.initialized.lock().await;
        if let Some(found) = initialized.as_ref() {
            return Ok(found.clone());
        }
        let format = self.shared.format;
        if format == Format::Antigravity {
            return Err(error(
                "No hay consulta de cuotas documentada para este transporte.",
            ));
        }
        let client = object([
            ("name", text("agent-hub")),
            ("version", text(CLIENT_VERSION)),
        ]);
        let no = JsValue::Bool(false);
        let params = if format == Format::Codex {
            object([
                ("clientInfo", client),
                ("capabilities", object([("experimentalApi", no)])),
            ])
        } else {
            let files = object([("readTextFile", no.clone()), ("writeTextFile", no.clone())]);
            object([
                ("protocolVersion", number(1)),
                (
                    "clientCapabilities",
                    object([("fs", files), ("terminal", no)]),
                ),
                ("clientInfo", client),
            ])
        };
        let answer = self.request("initialize", params, limit).await?;
        if format == Format::Codex {
            self.shared
                .write(&object([("method", text("initialized"))]))
                .await?;
        }
        *initialized = Some(answer.clone());
        Ok(answer)
    }

    async fn stream_id(&self) -> Answer {
        let mut changed = self.shared.changed.subscribe();
        let ready = async {
            loop {
                if let Some(ready) = self.shared.state().stream.clone() {
                    return ready;
                }
                if changed.changed().await.is_err() {
                    return Err(error("La sesión de CLI está cerrada."));
                }
            }
        };
        tokio::time::timeout(STREAM_START_TIMEOUT, ready)
            .await
            .unwrap_or_else(|_| Err(error("Antigravity no inició el protocolo stream-json.")))
    }

    /// Starts or resumes the native session and returns its id. The CLI's configured model,
    /// approvals, sandbox and credentials stay authoritative.
    pub async fn start(
        &self,
        cwd: &str,
        servers: &[McpServer],
        resume: Option<&str>,
    ) -> Result<String, ProtocolError> {
        let resume = resume.filter(|resume| !resume.is_empty());
        match self.shared.format {
            Format::Codex => self.start_thread(cwd, servers, resume).await,
            Format::Antigravity => Ok(coerce(&self.stream_id().await?)),
            Format::Acp => self.start_session(cwd, servers, resume).await,
        }
    }

    async fn start_thread(
        &self,
        cwd: &str,
        servers: &[McpServer],
        resume: Option<&str>,
    ) -> Result<String, ProtocolError> {
        self.initialize(Duration::from_secs(10)).await?;
        let mut config = object([]);
        for server in servers {
            let mut env = object([]);
            for (name, value) in &server.env {
                set(&mut env, name, text(value));
            }
            let args = server.args.iter().map(|arg| text(arg)).collect();
            let entry = object([
                ("command", text(&server.command)),
                ("args", JsValue::Array(args)),
                ("env", env),
            ]);
            set(&mut config, &format!("mcp_servers.{}", server.name), entry);
        }
        let mut params = object([("cwd", text(cwd)), ("config", config)]);
        let method = match resume {
            Some(resume) => {
                set(&mut params, "threadId", text(resume));
                "thread/resume"
            }
            None => "thread/start",
        };
        let result = self.request(method, params, SESSION_TIMEOUT).await?;
        let id = result
            .get("thread")
            .and_then(|thread| thread.get("id"))
            .and_then(JsValue::as_str_units)
            .map(|id| id.to_string_lossy())
            .unwrap_or_default();
        self.shared.state().session_id.clone_from(&id);
        if id.is_empty() || resume.is_some_and(|resume| resume != id) {
            return Err(error("Codex no devolvió la conversación solicitada."));
        }
        Ok(id)
    }

    async fn start_session(
        &self,
        cwd: &str,
        servers: &[McpServer],
        resume: Option<&str>,
    ) -> Result<String, ProtocolError> {
        let init = self.initialize(Duration::from_secs(10)).await?;
        let loads = init
            .get("agentCapabilities")
            .and_then(|capabilities| capabilities.get("loadSession"));
        if resume.is_some() && !matches!(loads, Some(JsValue::Bool(true))) {
            return Err(error(
                "Esta versión de la CLI no permite retomar sesiones por ACP.",
            ));
        }
        self.shared.state().session_id = resume.unwrap_or_default().to_owned();
        let servers = servers
            .iter()
            .map(|server| {
                let env = server
                    .env
                    .iter()
                    .map(|(name, value)| object([("name", text(name)), ("value", text(value))]))
                    .collect();
                object([
                    ("name", text(&server.name)),
                    ("command", text(&server.command)),
                    (
                        "args",
                        JsValue::Array(server.args.iter().map(|arg| text(arg)).collect()),
                    ),
                    ("env", JsValue::Array(env)),
                ])
            })
            .collect();
        let mut params = object([("cwd", text(cwd)), ("mcpServers", JsValue::Array(servers))]);
        let method = match resume {
            Some(resume) => {
                set(&mut params, "sessionId", text(resume));
                "session/load"
            }
            None => "session/new",
        };
        let result = self.request(method, params, SESSION_TIMEOUT).await?;
        let id = resume.map(str::to_owned).unwrap_or_else(|| {
            result
                .get("sessionId")
                .and_then(JsValue::as_str_units)
                .map(|id| id.to_string_lossy())
                .unwrap_or_default()
        });
        self.shared.state().session_id.clone_from(&id);
        if id.is_empty() {
            return Err(error("La CLI no devolvió una identidad de sesión."));
        }
        Ok(id)
    }

    /// One turn of the session; its result has the `stopReason` when the CLI gives one.
    pub async fn prompt(&self, input: &str) -> Answer {
        let session = self.session_id();
        let block = JsValue::Array(vec![object([
            ("type", text("text")),
            ("text", text(input)),
        ])]);
        if self.shared.format == Format::Acp {
            let mut params = object([("sessionId", text(&session)), ("prompt", block)]);
            if let Some(meta) = self.shared.state().prompt_meta.clone() {
                set(&mut params, "_meta", meta);
            }
            return self.exchange("session/prompt", params, None).await;
        }
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.shared.state();
            if state.failed.is_some() {
                return Err(error("La sesión de CLI está cerrada."));
            }
            if state.turn.is_some() {
                return Err(error("La sesión ya tiene un turno activo."));
            }
            state.turn = Some(sender);
        }
        let ended = |answer: Result<Answer, oneshot::error::RecvError>| {
            answer.unwrap_or_else(|_| Err(error("La sesión de CLI está cerrada.")))
        };
        if self.shared.format == Format::Antigravity {
            let message = object([("content", text(input))]);
            let packet = object([("event", text("user")), ("message", message)]);
            if let Err(failure) = self.shared.write(&packet).await {
                self.shared.state().turn = None;
                return Err(failure);
            }
            return ended(receiver.await);
        }
        let params = object([("threadId", text(&session)), ("input", block)]);
        let started = self.request("turn/start", params, REQUEST_TIMEOUT);
        let mut receiver = receiver;
        tokio::select! {
            answer = &mut receiver => ended(answer),
            started = started => match started {
                Ok(result) => {
                    {
                        let mut state = self.shared.state();
                        let id = result.get("turn").and_then(|turn| turn.get("id"));
                        if state.turn.is_some()
                            && let Some(id) = id.and_then(JsValue::as_str_units)
                        {
                            state.turn_id = id.to_string_lossy();
                        }
                    }
                    ended(receiver.await)
                }
                Err(failure) => {
                    self.shared.state().turn = None;
                    Err(failure)
                }
            },
        }
    }

    /// Cancels the turn in progress.
    pub async fn cancel(&self) -> Result<(), ProtocolError> {
        let (session, turn) = {
            let state = self.shared.state();
            if state.failed.is_some() {
                return Ok(());
            }
            (state.session_id.clone(), state.turn_id.clone())
        };
        match self.shared.format {
            Format::Acp => {
                let params = object([("sessionId", text(&session))]);
                let packet = object([
                    ("jsonrpc", text("2.0")),
                    ("method", text("session/cancel")),
                    ("params", params),
                ]);
                self.shared.write(&packet).await
            }
            Format::Codex => {
                if turn.is_empty() {
                    return Ok(());
                }
                let params = object([("threadId", text(&session)), ("turnId", text(&turn))]);
                if let Err(failure) = self
                    .request("turn/interrupt", params, REQUEST_TIMEOUT)
                    .await
                {
                    self.shared.fail(failure);
                }
                Ok(())
            }
            Format::Antigravity => {
                #[cfg(unix)]
                send_signal(self.shared.pid, rustix::process::Signal::INT);
                if cfg!(windows) {
                    self.shared.raise(Signal::Interrupt);
                }
                Ok(())
            }
        }
    }

    /// Ends the input, then terminates and finally kills a process that does not exit.
    pub async fn close(&self) {
        if *self.ended.borrow() {
            return;
        }
        self.shared.closing.send_replace(true);
        self.shared.raise(Signal::Terminate);
        if tokio::time::timeout(CLOSE_GRACE, self.closed())
            .await
            .is_err()
        {
            self.shared.raise(Signal::Kill);
            self.closed().await;
        }
    }
}

fn string_at(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .map(|found| found.to_string_lossy())
}

fn member<'a>(value: &'a JsValue, key: &str) -> &'a JsValue {
    value.get(key).unwrap_or(&JsValue::Null)
}

fn option(id: &str, name: &str, kind: &str) -> JsValue {
    object([
        ("optionId", text(id)),
        ("name", text(name)),
        ("kind", text(kind)),
    ])
}

fn yes_or_no() -> JsValue {
    JsValue::Array(vec![
        option("accept", "Permitir una vez", "allow_once"),
        option("decline", "Rechazar", "reject_once"),
    ])
}

/// The option the person selected; `cancel` for anything else.
fn chosen(result: &JsValue) -> String {
    let outcome = member(result, "outcome");
    let selected = (string_at(outcome, "outcome").as_deref() == Some("selected"))
        .then(|| string_at(outcome, "optionId"))
        .flatten();
    match selected {
        Some(id) if id == "accept" || id == "decline" => id,
        _ => "cancel".into(),
    }
}

async fn reply(shared: &Shared, id: &JsValue, key: &str, value: JsValue, versioned: bool) {
    let mut packet = object([]);
    if versioned {
        set(&mut packet, "jsonrpc", text("2.0"));
    }
    set(&mut packet, "id", id.clone());
    set(&mut packet, key, value);
    // A closed pipe has already failed the protocol.
    let _ = shared.write(&packet).await;
}

fn unsupported(message: &str) -> JsValue {
    object([
        ("code", JsValue::Number(-32601.0)),
        ("message", text(message)),
    ])
}

/// An empty form is a yes or no consent, not a request to invent values.
fn consent(params: &JsValue) -> bool {
    let schema = member(params, "requestedSchema");
    let empty_properties =
        matches!(schema.get("properties"), Some(JsValue::Object(entries)) if entries.is_empty());
    let nothing_required = match schema.get("required") {
        None | Some(JsValue::Null) => true,
        Some(JsValue::Array(items)) => items.is_empty(),
        Some(_) => false,
    };
    string_at(params, "mode").as_deref() == Some("form")
        && string_at(params, "serverName").is_some()
        && string_at(params, "message").is_some()
        && string_at(schema, "type").as_deref() == Some("object")
        && empty_properties
        && nothing_required
}

async fn codex_request(shared: Arc<Shared>, id: JsValue, method: String, params: JsValue) {
    let (session, turn) = {
        let state = shared.state();
        (state.session_id.clone(), state.turn_id.clone())
    };
    let ours = string_at(&params, "threadId").as_deref() == Some(session.as_str());
    let ask = |request: JsValue| (shared.handlers.permission)(request);
    match method.as_str() {
        "mcpServer/elicitation/request" => {
            let matching = match params.get("turnId") {
                None | Some(JsValue::Null) => true,
                Some(_) => string_at(&params, "turnId")
                    .is_some_and(|found| !found.is_empty() && found == turn),
            };
            let result = if ours && matching && consent(&params) {
                let server = string_at(&params, "serverName").unwrap_or_default();
                let message = string_at(&params, "message").unwrap_or_default();
                let title = format!("{server}: {message}");
                let elicitation =
                    object([("serverName", text(&server)), ("message", text(&message))]);
                ask(object([
                    ("toolCall", object([("title", text(&title))])),
                    ("elicitation", elicitation),
                    ("options", yes_or_no()),
                ]))
                .await
            } else {
                object([])
            };
            let action = chosen(&result);
            let mut answer = object([("action", text(&action))]);
            if action == "accept" {
                set(&mut answer, "content", object([]));
            }
            reply(&shared, &id, "result", answer, false).await;
        }
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            let result = if ours {
                let command =
                    string_at(&params, "command").unwrap_or_else(|| "Cambios de archivos".into());
                let title: Vec<String> = [
                    Some(command),
                    string_at(&params, "reason"),
                    string_at(&params, "cwd"),
                ]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
                .collect();
                ask(object([
                    ("toolCall", object([("title", text(&title.join("\n")))])),
                    ("options", yes_or_no()),
                ]))
                .await
            } else {
                object([])
            };
            let decision = object([("decision", text(&chosen(&result)))]);
            reply(&shared, &id, "result", decision, false).await;
        }
        _ => {
            let refused = unsupported("Solicitud no soportada por esta terminal del Hub");
            reply(&shared, &id, "error", refused, false).await;
        }
    }
}

fn codex_notification(shared: &Shared, method: &str, params: &JsValue) {
    let mut state = shared.state();
    if string_at(params, "threadId").as_deref() != Some(state.session_id.as_str()) {
        return;
    }
    let output = &shared.handlers.output;
    let turn = member(params, "turn");
    match method {
        "turn/started" => state.turn_id = string_at(turn, "id").unwrap_or_default(),
        "item/agentMessage/delta" => output(&string_at(params, "delta").unwrap_or_default()),
        "item/started" => {
            let item = member(params, "item");
            let kind = string_at(item, "type").unwrap_or_default();
            if ["commandExecution", "fileChange", "mcpToolCall"].contains(&kind.as_str()) {
                let shown = string_at(item, "command")
                    .or_else(|| string_at(item, "tool"))
                    .unwrap_or(kind);
                output(&format!("\n[{shown}]\n"));
            }
        }
        "turn/completed" if string_at(turn, "id").as_deref() == Some(state.turn_id.as_str()) => {
            state.turn_id.clear();
            let Some(waiter) = state.turn.take() else {
                return;
            };
            let status = string_at(turn, "status");
            let answer = if status.as_deref() == Some("failed") {
                let message = string_at(member(turn, "error"), "message")
                    .unwrap_or_else(|| "Codex no pudo completar el turno.".into());
                Err(ProtocolError(message))
            } else {
                let reason = if status.as_deref() == Some("interrupted") {
                    "cancelled"
                } else {
                    "end_turn"
                };
                Ok(object([("stopReason", text(reason))]))
            };
            let _ = waiter.send(answer);
        }
        _ => {}
    }
}

fn antigravity_event(shared: &Shared, packet: &JsValue) -> Result<(), ProtocolError> {
    let event = string_at(packet, "event").unwrap_or_default();
    if event == "init" {
        let id = string_at(packet, "conversation_id")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| error("Antigravity no informó conversation_id."))?;
        {
            let mut state = shared.state();
            state.session_id.clone_from(&id);
            state.stream.get_or_insert(Ok(text(&id)));
        }
        shared.notify();
    }
    let delta = string_at(member(packet, "step_update"), "text_delta");
    if event == "step_update"
        && let Some(delta) = delta.filter(|delta| !delta.is_empty())
    {
        (shared.handlers.output)(&delta);
    }
    if event == "result" {
        let result = member(packet, "result");
        let mut state = shared.state();
        if string_at(result, "conversation_id").as_deref() != Some(state.session_id.as_str()) {
            return Err(error("Antigravity cambió de conversación inesperadamente."));
        }
        let Some(waiter) = state.turn.take() else {
            return Ok(());
        };
        let status = result.get("status").map(coerce).unwrap_or_default();
        let answer = if status == "SUCCESS" {
            Ok(result.clone())
        } else {
            let message = string_at(result, "error")
                .filter(|found| !found.is_empty())
                .unwrap_or_else(|| {
                    format!(
                        "Antigravity: {status}. Revisá los permisos o la autenticación en su CLI."
                    )
                });
            Err(ProtocolError(message))
        };
        let _ = waiter.send(answer);
    }
    Ok(())
}

async fn receive(shared: &Arc<Shared>, packet: JsValue) -> Result<(), ProtocolError> {
    let id = packet.get("id").cloned();
    let method = string_at(&packet, "method");
    let params = packet
        .get("params")
        .filter(|params| **params != JsValue::Null)
        .cloned()
        .unwrap_or_else(|| object([]));
    if let (None, Some(method @ ("account/rateLimits/updated" | "_kiro/error/rate_limit"))) =
        (&id, method.as_deref())
    {
        let observer = shared.state().quota.clone();
        if let Some(observer) = observer {
            observer(method, &params);
        }
        return Ok(());
    }
    if shared.format == Format::Codex
        && let Some(method) = method.clone()
    {
        match id {
            // A permission waits for the person while the stream goes on.
            Some(id) => {
                tokio::spawn(codex_request(shared.clone(), id, method, params));
            }
            None => codex_notification(shared, &method, &params),
        }
        return Ok(());
    }
    if shared.format == Format::Antigravity {
        return antigravity_event(shared, &packet);
    }
    match (method, id) {
        (Some(method), Some(id)) => {
            let shared = shared.clone();
            tokio::spawn(async move {
                if method != "session/request_permission" {
                    let refused = unsupported("Método de cliente no soportado");
                    return reply(&shared, &id, "error", refused, true).await;
                }
                let session = shared.state().session_id.clone();
                let result = if string_at(&params, "sessionId") == Some(session) {
                    (shared.handlers.permission)(params).await
                } else {
                    let outcome = object([("outcome", text("cancelled"))]);
                    object([("outcome", outcome)])
                };
                reply(&shared, &id, "result", result, true).await;
            });
        }
        (_, Some(JsValue::Number(id))) => {
            let waiter = shared.state().waiting.remove(&(id as u64));
            let Some(waiter) = waiter else {
                return Ok(());
            };
            let answer = match packet.get("error") {
                None | Some(JsValue::Null) => {
                    Ok(packet.get("result").cloned().unwrap_or(JsValue::Null))
                }
                Some(failure) => Err(ProtocolError(
                    string_at(failure, "message").unwrap_or_else(|| "Error ACP".into()),
                )),
            };
            let _ = waiter.send(answer);
        }
        (Some(method), None) if method == "session/update" || method == "session/notification" => {
            session_update(shared, &params);
        }
        _ => {}
    }
    Ok(())
}

fn session_update(shared: &Shared, params: &JsValue) {
    let (session, observer) = {
        let state = shared.state();
        (state.session_id.clone(), state.session_info.clone())
    };
    if string_at(params, "sessionId") != Some(session) {
        return;
    }
    let update = member(params, "update");
    let output = &shared.handlers.output;
    match string_at(update, "sessionUpdate").as_deref() {
        Some("session_info_update") => {
            if let Some(observer) = observer {
                observer("session_info_update", update);
            }
        }
        Some("agent_message_chunk") => {
            let content = member(update, "content");
            if string_at(content, "type").as_deref() == Some("text") {
                output(&string_at(content, "text").unwrap_or_default());
            }
        }
        Some("tool_call") => {
            let title = string_at(update, "title").unwrap_or_else(|| "Herramienta".into());
            output(&format!("\n[{title}]\n"));
        }
        _ => {}
    }
}
