//! One persistent CLI process speaking JSON lines (`chat-protocol.ts`): start, handshake and
//! requests. Requests are never replayed after a broken pipe.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hub_gateway::platform::codex_native_launch;
use hub_js::JsValue;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;

use crate::js::{number, object, text};

const CLOSE_GRACE: Duration = Duration::from_secs(3);
const CLIENT_VERSION: &str = "0.10.1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Acp,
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

fn package_bin(package: &Path, command: &str) -> Option<PathBuf> {
    let manifest = std::fs::read(package.join("package.json")).ok()?;
    let manifest = hub_js::parse(&String::from_utf8_lossy(&manifest)).ok()?;
    let bin = match manifest.get("bin")? {
        JsValue::String(single) => single.to_string_lossy(),
        other => other.get(command)?.as_str_units()?.to_string_lossy(),
    };
    Some(package.join(bin)).filter(|script| script.exists())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolError(pub String);

type Waiting = HashMap<u64, oneshot::Sender<Result<JsValue, ProtocolError>>>;

#[derive(Default)]
struct Pending {
    waiting: Waiting,
    failed: Option<ProtocolError>,
}

fn locked(pending: &Mutex<Pending>) -> MutexGuard<'_, Pending> {
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn fail(pending: &Mutex<Pending>, error: ProtocolError) {
    let mut pending = locked(pending);
    let error = pending.failed.get_or_insert(error).clone();
    for (_, waiter) in pending.waiting.drain() {
        let _ = waiter.send(Err(error.clone()));
    }
}

async fn write(
    input: &tokio::sync::Mutex<Option<ChildStdin>>,
    packet: &JsValue,
) -> Result<(), ProtocolError> {
    let closed = || ProtocolError("La sesión de CLI está cerrada.".into());
    let mut input = input.lock().await;
    let pipe = input.as_mut().ok_or_else(closed)?;
    let line = format!("{}\n", hub_js::stringify(packet));
    pipe.write_all(line.as_bytes())
        .await
        .map_err(|_| closed())?;
    pipe.flush().await.map_err(|_| closed())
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

pub struct ChatProtocol {
    format: Format,
    child: Child,
    input: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<Pending>>,
    sequence: u64,
    initialized: Option<JsValue>,
}

pub struct Launch<'a> {
    pub command: &'a str,
    pub args: &'a [String],
    pub cwd: &'a Path,
    /// Set over the environment of this process.
    pub env: &'a [(String, String)],
}

impl ChatProtocol {
    pub fn spawn(format: Format, launch: &Launch<'_>) -> Result<Self, ProtocolError> {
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
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(native) = &native {
            command.envs(native.env.iter().map(|(name, value)| (name, value)));
        }
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command
            .spawn()
            .map_err(|error| ProtocolError(error.to_string()))?;
        let input = Arc::new(tokio::sync::Mutex::new(child.stdin.take()));
        let pending = Arc::new(Mutex::new(Pending::default()));
        if let Some(output) = child.stdout.take() {
            let (input, pending) = (input.clone(), pending.clone());
            tokio::spawn(async move {
                let mut lines = BufReader::new(output).split(b'\n');
                while let Ok(Some(line)) = lines.next_segment().await {
                    let Ok(packet) = hub_js::parse(&String::from_utf8_lossy(&line)) else {
                        let invalid =
                            "La CLI emitió una respuesta inválida para el protocolo de chat.";
                        fail(&pending, ProtocolError(invalid.into()));
                        return;
                    };
                    receive(&packet, &input, &pending).await;
                }
                fail(&pending, ProtocolError("La CLI terminó.".into()));
            });
        }
        Ok(Self {
            format,
            child,
            input,
            pending,
            sequence: 0,
            initialized: None,
        })
    }

    pub async fn request(
        &mut self,
        method: &str,
        params: JsValue,
        limit: Duration,
    ) -> Result<JsValue, ProtocolError> {
        self.sequence += 1;
        let id = self.sequence;
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = locked(&self.pending);
            if let Some(error) = &pending.failed {
                return Err(error.clone());
            }
            pending.waiting.insert(id, sender);
        }
        let packet = object([
            ("jsonrpc", text("2.0")),
            ("id", number(id)),
            ("method", text(method)),
            ("params", params),
        ]);
        let answer = async {
            write(&self.input, &packet).await?;
            receiver
                .await
                .unwrap_or_else(|_| Err(ProtocolError("La sesión de CLI está cerrada.".into())))
        };
        let answer = tokio::time::timeout(limit, answer).await;
        locked(&self.pending).waiting.remove(&id);
        answer.unwrap_or_else(|_| Err(ProtocolError(format!("La CLI no respondió a {method}."))))
    }

    /// Initialize only: no conversation, MCP servers or inference are started.
    pub async fn initialize(&mut self, limit: Duration) -> Result<JsValue, ProtocolError> {
        if let Some(found) = &self.initialized {
            return Ok(found.clone());
        }
        let client = object([
            ("name", text("agent-hub")),
            ("version", text(CLIENT_VERSION)),
        ]);
        let no = JsValue::Bool(false);
        let params = match self.format {
            Format::Codex => object([
                ("clientInfo", client),
                ("capabilities", object([("experimentalApi", no)])),
            ]),
            Format::Acp => {
                let files = object([("readTextFile", no.clone()), ("writeTextFile", no.clone())]);
                object([
                    ("protocolVersion", number(1)),
                    (
                        "clientCapabilities",
                        object([("fs", files), ("terminal", no)]),
                    ),
                    ("clientInfo", client),
                ])
            }
        };
        let answer = self.request("initialize", params, limit).await?;
        if self.format == Format::Codex {
            write(&self.input, &object([("method", text("initialized"))])).await?;
        }
        self.initialized = Some(answer.clone());
        Ok(answer)
    }

    /// Ends the input, then terminates and finally kills a process that does not exit.
    pub async fn close(&mut self) {
        self.input.lock().await.take();
        terminate(&mut self.child, CLOSE_GRACE).await;
    }
}

/// Answers of this process are delivered; what the CLI asks for is rejected.
async fn receive(
    packet: &JsValue,
    input: &tokio::sync::Mutex<Option<ChildStdin>>,
    pending: &Mutex<Pending>,
) {
    let Some(id) = packet.get("id") else {
        return;
    };
    if packet.get("method").is_some() {
        let error = object([
            ("code", JsValue::Number(-32601.0)),
            ("message", text("Método de cliente no soportado")),
        ]);
        let refusal = object([
            ("jsonrpc", text("2.0")),
            ("id", id.clone()),
            ("error", error),
        ]);
        let _ = write(input, &refusal).await;
        return;
    }
    let JsValue::Number(id) = id else {
        return;
    };
    let Some(waiter) = locked(pending).waiting.remove(&(*id as u64)) else {
        return;
    };
    let answer = match packet.get("error") {
        None | Some(JsValue::Null) => Ok(packet.get("result").cloned().unwrap_or(JsValue::Null)),
        Some(error) => Err(ProtocolError(
            error
                .get("message")
                .map_or_else(|| "Error ACP".into(), crate::js::coerce),
        )),
    };
    let _ = waiter.send(answer);
}
