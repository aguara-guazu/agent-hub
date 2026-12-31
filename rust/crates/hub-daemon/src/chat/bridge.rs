//! The child of the OpenCode plugin: its pipe lives as long as the listener of the session
//! (`chat-bridge.ts`).

use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hub_gateway::native_process::{Inspection, inspect_native_process};
use hub_js::JsValue;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::sync::{mpsc, watch};

use super::client::{ChatError, NativeChatClient, PriorityForm, Transport, stopped};
use crate::Error;
use crate::js::{field, number, object, text};
use crate::quota::{now_millis, private_directory};
use crate::state::DaemonState;

const RETRY: Duration = Duration::from_secs(5);
const LIFECYCLE: [&str; 5] = [
    "HubPromptSubmit",
    "UserPromptSubmit",
    "Stop",
    "StopFailure",
    "SessionEnd",
];
const LINE_LIMIT: usize = 16_384;

/// Writes one JSON line to the plugin; false when its pipe is gone.
pub type Emit = Arc<dyn Fn(&JsValue) -> bool + Send + Sync>;

struct Bridge {
    state: DaemonState,
    agent_id: String,
    orca: Option<String>,
    /// The closes this agent has not delivered yet.
    pending: PathBuf,
    stop: watch::Sender<bool>,
    emit: Emit,
}

fn digest(content: &str) -> String {
    hex::encode(Sha256::digest(content))
}

/// Windows does not flush a folder: the rename is the point of durability there.
fn sync_folder(path: &Path) -> io::Result<()> {
    if cfg!(windows) {
        return Ok(());
    }
    std::fs::File::open(path)?.sync_all()
}

async fn alive(pid: &str) -> bool {
    match pid.parse() {
        Ok(pid) => inspect_native_process(pid).await != Inspection::Exited,
        Err(_) => false,
    }
}

impl Bridge {
    fn output(&self, value: &JsValue) {
        if !(self.emit)(value) {
            let _ = self.stop.send(true);
        }
    }

    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    async fn pause(&self) {
        let mut stop = self.stop.subscribe();
        tokio::select! {
            () = stopped(&mut stop) => {}
            () = tokio::time::sleep(RETRY) => {}
        }
    }

    fn client(&self, session: &str, cwd: &str) -> Result<NativeChatClient, Error> {
        NativeChatClient::new(
            &self.state,
            &self.agent_id,
            session,
            cwd,
            Transport::OpencodePrompt,
            self.orca.as_deref(),
        )
    }

    /// The core restarts when the app updates: only a real refusal or a stop ends the attempts.
    async fn register(&self, client: &NativeChatClient) -> Result<JsValue, ChatError> {
        loop {
            match client.start(std::process::id()).await {
                Ok(answer) => return Ok(answer),
                Err(failure) if failure.is_fatal() || self.stopping() => return Err(failure),
                Err(_) => self.pause().await,
            }
        }
    }

    /// Lifecycle events change the authority of the session: they go in order until received.
    async fn deliver(&self, client: &NativeChatClient, event: &str) -> Result<(), ChatError> {
        loop {
            match client.send(event).await {
                Ok(_) => return Ok(()),
                Err(failure) if failure.is_fatal() => return Err(failure),
                Err(_) if self.stopping() => return Ok(()),
                Err(_) => self.pause().await,
            }
        }
    }

    fn pending_name(&self, session: &str) -> String {
        let pair = JsValue::Array(vec![text(&self.agent_id), text(session)]);
        format!("{}.json", digest(&hub_js::stringify(&pair)))
    }

    /// `SessionEnd` cannot be rebuilt later: it is on disk before the first attempt.
    fn persist_end(&self, session: &str, cwd: &str) -> io::Result<()> {
        private_directory(&self.pending, true)?;
        let record = object([
            ("schema", number(1)),
            ("agent_id", text(&self.agent_id)),
            ("session_id", text(session)),
            ("cwd", text(cwd)),
        ]);
        let path = self.pending.join(self.pending_name(session));
        let mut random = [0; 4];
        getrandom::fill(&mut random).map_err(|failure| io::Error::other(failure.to_string()))?;
        let mut temporary = path.clone().into_os_string();
        temporary.push(format!(
            ".tmp-{}-{}",
            std::process::id(),
            hex::encode(random)
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(hub_js::stringify(&record).as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        sync_folder(&self.pending)
    }

    /// The session and folder of a claimed record that belongs to this agent and name.
    fn record(&self, claim: &Path, name: &str) -> Option<(String, String)> {
        let content = std::fs::read(claim).ok()?;
        let record = hub_js::parse(&String::from_utf8_lossy(&content)).ok()?;
        let string = |key: &str| {
            record
                .get(key)
                .and_then(JsValue::as_str_units)
                .map(|found| found.to_string_lossy())
        };
        let (session, cwd) = (string("session_id")?, string("cwd")?);
        (record.get("schema") == Some(&number(1))
            && string("agent_id").as_deref() == Some(&self.agent_id)
            && self.pending_name(&session) == name)
            .then_some((session, cwd))
    }

    /// One bridge delivers a pending close: it claims it with an atomic rename.
    async fn deliver_claimed(&self, name: &str) {
        let original = self.pending.join(name);
        let claim = self
            .pending
            .join(format!("{name}.sending-{}", std::process::id()));
        if std::fs::rename(&original, &claim).is_err() {
            return;
        }
        let restore = || {
            let _ = std::fs::rename(&claim, &original);
        };
        let Some((session, cwd)) = self.record(&claim, name) else {
            // Foreign or unreadable: set aside, never delivered.
            let aside = self
                .pending
                .join(format!("{name}.invalid-{}", now_millis()));
            let _ = std::fs::rename(&claim, aside);
            return;
        };
        let Ok(client) = self.client(&session, &cwd) else {
            return restore();
        };
        if let Err(failure) = self.deliver(&client, "SessionEnd").await
            && !failure.is_fatal()
        {
            return restore();
        }
        if self.stopping() {
            return restore();
        }
        let _ = std::fs::remove_file(&claim);
        let _ = sync_folder(&self.pending);
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.pending)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }

    async fn drain_pending(&self) {
        // Claims and temporaries of bridges that are gone return to the queue or are removed.
        for name in self.names() {
            let claim = name.rsplit_once(".sending-").filter(|(base, pid)| {
                base.ends_with(".json")
                    && !pid.is_empty()
                    && pid.chars().all(|digit| digit.is_ascii_digit())
            });
            let temporary = name.rsplit_once(".tmp-").and_then(|(_, rest)| {
                let (pid, random) = rest.split_once('-')?;
                (!random.is_empty() && random.chars().all(|c| "0123456789abcdef".contains(c)))
                    .then_some(pid)
            });
            if let Some((base, pid)) = claim {
                if !alive(pid).await {
                    let _ = std::fs::rename(self.pending.join(&name), self.pending.join(base));
                }
            } else if let Some(pid) = temporary
                && !alive(pid).await
            {
                let _ = std::fs::remove_file(self.pending.join(&name));
            }
        }
        for name in self.names() {
            if self.stopping() {
                return;
            }
            if name.ends_with(".json") {
                self.deliver_claimed(&name).await;
            }
        }
    }

    async fn end_session(&self, session: &str, cwd: &str) -> Result<bool, Error> {
        self.persist_end(session, cwd)
            .map_err(|failure| Error(failure.to_string()))?;
        self.deliver_claimed(&self.pending_name(session)).await;
        Ok(!self.stopping())
    }
}

/// The conversation of the plugin once its first line named it.
#[derive(Default)]
struct Conversation {
    client: Option<Arc<NativeChatClient>>,
    session: String,
    cwd: String,
    ended: bool,
    listener: Option<tokio::task::JoinHandle<()>>,
}

enum Failure {
    Broker(ChatError),
    Other,
}

async fn line(
    bridge: &Arc<Bridge>,
    conversation: &mut Conversation,
    drained: &mut watch::Receiver<bool>,
    content: &str,
) -> Result<(), Failure> {
    if content.encode_utf16().count() > LINE_LIMIT {
        return Err(Failure::Other);
    }
    let input = hub_js::parse(content).map_err(|_| Failure::Other)?;
    let string = |key: &str| {
        input
            .get(key)
            .and_then(JsValue::as_str_units)
            .map(|found| found.to_string_lossy())
    };
    let Some(client) = conversation.client.clone() else {
        let session = string("session_id").filter(|session| !session.is_empty());
        let (Some(session), Some(cwd)) = (session, string("cwd")) else {
            return Err(Failure::Other);
        };
        let client = bridge.client(&session, &cwd).map_err(|_| Failure::Other)?;
        conversation.session = session;
        conversation.cwd = cwd;
        // Pending closes go first: an old one of this session never follows its new start.
        stopped(drained).await;
        if bridge.stopping() {
            conversation.client = Some(Arc::new(client));
            return Ok(());
        }
        let registration = bridge.register(&client).await;
        let client = Arc::new(client);
        conversation.client = Some(client.clone());
        let registration = registration.map_err(Failure::Broker)?;
        let mut answer = object([("context", text(&client.context(PriorityForm::Full)))]);
        if let Some(session) = registration.get("session") {
            crate::js::set(&mut answer, "session", session.clone());
        }
        bridge.output(&answer);
        let listening = bridge.clone();
        conversation.listener = Some(tokio::spawn(async move {
            let mut stop = listening.stop.subscribe();
            let delivering = listening.clone();
            let listened = client
                .listen(&mut stop, true, |delivery| {
                    delivering.output(&object([("text", text(&delivery))]));
                    async { Ok(()) }
                })
                .await;
            if listened.is_err() {
                let message = text("Se perdió la conexión de colaboración.");
                listening.output(&object([("error", message)]));
                let _ = listening.stop.send(true);
            }
        }));
        return Ok(());
    };
    let event = field(&input, "event");
    if event == "SessionEnd" {
        let session = conversation.session.clone();
        conversation.ended = bridge
            .end_session(&session, &conversation.cwd)
            .await
            .map_err(|_| Failure::Other)?;
        let _ = bridge.stop.send(true);
    } else if LIFECYCLE.contains(&event.as_str()) {
        bridge
            .deliver(&client, &event)
            .await
            .map_err(Failure::Broker)?;
    }
    Ok(())
}

pub struct BridgeOptions {
    pub agent_id: String,
    /// `ORCA_WORKTREE_ID`.
    pub orca: Option<String>,
    pub emit: Emit,
}

/// Runs the bridge until its input closes or `stop` resolves.
pub async fn run_chat_bridge<I>(
    state: &DaemonState,
    options: BridgeOptions,
    input: I,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<i32, Error>
where
    I: AsyncBufRead + Unpin + Send + 'static,
{
    let kind = state
        .load_snapshot(&options.agent_id)
        .map(|snapshot| field(&snapshot, "cli_kind"));
    if kind.as_deref() != Some("opencode") {
        return Err(Error("Este bridge requiere OpenCode.".into()));
    }
    // One folder per agent: a bridge only sees and claims the closes of its own.
    let pending = state
        .root()
        .join("chat-bridge")
        .join("pending")
        .join(digest(&options.agent_id));
    let bridge = Arc::new(Bridge {
        state: DaemonState::new(state.root()),
        agent_id: options.agent_id,
        orca: options.orca,
        pending,
        stop: watch::Sender::new(false),
        emit: options.emit,
    });
    let signalled = bridge.clone();
    let signal = tokio::spawn(async move {
        stop.await;
        let _ = signalled.stop.send(true);
    });
    let (finished, mut drained) = watch::channel(false);
    let draining = bridge.clone();
    let drain = tokio::spawn(async move {
        draining.drain_pending().await;
        let _ = finished.send(true);
    });
    let (typed, mut lines) = mpsc::unbounded_channel::<String>();
    let reader = tokio::spawn(async move {
        let mut incoming = input.lines();
        while let Ok(Some(line)) = incoming.next_line().await {
            if typed.send(line).is_err() {
                return;
            }
        }
    });

    let mut conversation = Conversation::default();
    let mut stop = bridge.stop.subscribe();
    loop {
        let content = tokio::select! {
            () = stopped(&mut stop) => break,
            content = lines.recv() => content,
        };
        let Some(content) = content else {
            // The plugin closed its end: deliver the close before leaving, however long it takes.
            if conversation.client.is_some() && !conversation.ended && !bridge.stopping() {
                let _ = bridge
                    .end_session(&conversation.session, &conversation.cwd)
                    .await;
            }
            stopped(&mut drained).await;
            break;
        };
        if bridge.stopping() {
            break;
        }
        if let Err(failure) = self::line(&bridge, &mut conversation, &mut drained, &content).await {
            if let (Failure::Broker(ChatError::Refused { status: 409, code }), Some(client)) =
                (&failure, &conversation.client)
                && code.as_deref() != Some("module_disabled")
            {
                let order = client.priority_order();
                if !order.is_empty() {
                    bridge.output(&object([("context", text(&order))]));
                }
            }
            let message = text("No se pudo registrar o actualizar la sesión de colaboración.");
            bridge.output(&object([("error", message)]));
            break;
        }
    }
    let _ = bridge.stop.send(true);
    reader.abort();
    signal.abort();
    let _ = drain.await;
    if let Some(listener) = conversation.listener {
        let _ = listener.await;
    }
    Ok(0)
}
