//! A small terminal front end of the persistent protocols of the clients (`chat-terminal.ts`).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use hub_contracts::usage::ConsumptionEvent;
use hub_js::JsValue;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::sync::{mpsc, oneshot, watch};

use super::client::{NativeChatClient, PriorityForm, Transport};
use super::protocol::{
    ChatProtocol, Format, Handlers, Launch, McpServer, Output, Permission, chat_executable,
    missing_runtime,
};
use crate::Error;
use crate::consumption::kiro::KiroConsumptionObserver;
use crate::js::{field, object, set, text};
use crate::quota::session::{Lookup, SessionQuota};
use crate::state::DaemonState;

/// The program and arguments of the persistent protocol of a client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub command: &'static str,
    pub args: Vec<String>,
    pub format: Format,
}

pub fn chat_invocation(
    kind: &str,
    extra: &[String],
    resume: Option<&str>,
) -> Result<Invocation, Error> {
    let (command, own, format): (_, Vec<&str>, _) = match kind {
        "codex_cli" => ("codex", vec!["app-server"], Format::Codex),
        "gemini_cli" => ("gemini", vec!["--acp"], Format::Acp),
        "kiro" => ("kiro-cli", vec!["acp"], Format::Acp),
        "antigravity" => {
            let mut own = vec![
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ];
            if let Some(resume) = resume.filter(|resume| !resume.is_empty()) {
                own.extend(["--conversation", resume]);
            }
            ("agy", own, Format::Antigravity)
        }
        _ => {
            return Err(Error(
                "La terminal conectada admite Codex, Gemini CLI, Kiro y Antigravity CLI. Claude y OpenCode se conectan desde sus terminales habituales."
                    .into(),
            ));
        }
    };
    let mut args: Vec<String> = own.into_iter().map(str::to_owned).collect();
    args.extend_from_slice(extra);
    Ok(Invocation {
        command,
        args,
        format,
    })
}

fn transport(format: Format) -> Transport {
    match format {
        Format::Codex => Transport::CodexAppserver,
        Format::Acp => Transport::AcpPrompt,
        Format::Antigravity => Transport::AntigravityStream,
    }
}

/// Serializes what the person types and what the broker delivers; a failure never replays a turn.
pub struct ConnectedChatSession {
    protocol: Arc<ChatProtocol>,
    broker: Arc<NativeChatClient>,
    /// Held during a turn. Its waiters are served in order.
    turn: tokio::sync::Mutex<()>,
    stopped: AtomicBool,
    primed: AtomicBool,
}

impl ConnectedChatSession {
    pub fn new(protocol: Arc<ChatProtocol>, broker: Arc<NativeChatClient>) -> Self {
        Self {
            protocol,
            broker,
            turn: tokio::sync::Mutex::new(()),
            stopped: AtomicBool::new(false),
            primed: AtomicBool::new(false),
        }
    }

    async fn event(&self, event: &str) -> Result<(), Error> {
        let sent = self.broker.send(event).await;
        sent.map(|_| ())
            .map_err(|failure| Error(failure.to_string()))
    }

    pub async fn submit(&self, input: &str, automatic: bool) -> Result<(), Error> {
        let _turn = self.turn.lock().await;
        if self.stopped.load(Ordering::SeqCst) {
            return Err(Error("La sesión está cerrada.".into()));
        }
        self.event(if automatic {
            "HubPromptSubmit"
        } else {
            "UserPromptSubmit"
        })
        .await?;
        let form = if self.primed.swap(true, Ordering::SeqCst) {
            PriorityForm::Reminder
        } else {
            PriorityForm::Full
        };
        let context = self.broker.context(form);
        let outcome = async {
            let result = self
                .protocol
                .prompt(&format!("{context}\n\n{input}"))
                .await
                .map_err(|failure| Error(failure.0))?;
            let reason = result
                .get("stopReason")
                .and_then(JsValue::as_str_units)
                .map(|reason| reason.to_string_lossy());
            let interrupted = matches!(reason.as_deref(), Some("cancelled" | "refusal"));
            self.event(if interrupted { "Interrupt" } else { "Stop" })
                .await
        }
        .await;
        if outcome.is_err() {
            let _ = self.event("StopFailure").await;
        }
        outcome
    }

    pub async fn close(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.protocol.close().await;
        let _turn = self.turn.lock().await;
        let _ = self.event("SessionEnd").await;
    }
}

/// What reaches the terminal besides what the person types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalSignal {
    Interrupt,
    Terminate,
}

/// The surroundings of a connected terminal.
pub struct Terminal<I> {
    pub input: I,
    pub signals: mpsc::Receiver<TerminalSignal>,
    pub output: Output,
    pub errors: Output,
    /// Whether the input is a terminal, without which no permission can be granted.
    pub interactive: bool,
}

/// Where the consumption a Kiro session reports goes.
pub type Ingest = Arc<dyn Fn(ConsumptionEvent) + Send + Sync>;

pub struct ChatOptions {
    pub agent_id: String,
    pub extra: Vec<String>,
    pub resume: Option<String>,
    pub cwd: PathBuf,
    pub home: PathBuf,
    /// Runs the scripts of the npm installs.
    pub runtime: PathBuf,
    /// How the client launches the gateway: command and arguments.
    pub gateway: (String, Vec<String>),
    pub env: Lookup,
    pub ingest: Option<Ingest>,
}

impl ChatOptions {
    fn search_path(&self) -> String {
        let env = |name: &str| (self.env)(name);
        let mut directories = vec![env("PATH").unwrap_or_default()];
        directories.push(self.home.join(".local/bin").to_string_lossy().into_owned());
        let joined = |base: Option<String>, below: &str| {
            base.map(|base| Path::new(&base).join(below).to_string_lossy().into_owned())
        };
        if cfg!(windows) {
            directories.extend(joined(env("APPDATA"), "npm"));
            directories.extend(joined(env("LOCALAPPDATA"), "agy/bin"));
        } else {
            directories.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
        }
        directories.retain(|directory| !directory.is_empty());
        directories.join(if cfg!(windows) { ";" } else { ":" })
    }
}

/// The answer a pending permission waits for.
type Reply = Arc<Mutex<Option<oneshot::Sender<String>>>>;

fn answer(reply: &Reply, line: String) -> bool {
    let waiting = reply.lock().unwrap_or_else(PoisonError::into_inner).take();
    waiting.is_some_and(|waiting| waiting.send(line).is_ok())
}

fn cancelled() -> JsValue {
    object([("outcome", object([("outcome", text("cancelled"))]))])
}

/// Asks the person for one of the options. An approval pauses the same native turn.
fn permission(
    say: Output,
    reply: Reply,
    interactive: bool,
    ended: watch::Receiver<bool>,
) -> Permission {
    Arc::new(move |params: JsValue| {
        let (say, reply, ended) = (say.clone(), reply.clone(), ended.clone());
        Box::pin(async move {
            let Some(JsValue::Array(options)) = params.get("options") else {
                return cancelled();
            };
            if !interactive || *ended.borrow() {
                return cancelled();
            }
            let title = params
                .get("toolCall")
                .and_then(|call| call.get("title"))
                .map_or_else(|| "herramienta".into(), crate::js::coerce);
            let listed: Vec<String> = options
                .iter()
                .enumerate()
                .map(|(index, option)| format!("{}. {}", index + 1, field(option, "name")))
                .collect();
            let (sender, receiver) = oneshot::channel();
            *reply.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
            say(&format!(
                "\nPermiso solicitado: {title}\n{}\nElegí un número; Enter cancela: ",
                listed.join("\n")
            ));
            let line = receiver.await.unwrap_or_default();
            let line = line.trim();
            let selected = (line.starts_with(|first: char| ('1'..='9').contains(&first))
                && line.chars().all(|digit| digit.is_ascii_digit()))
            .then(|| line.parse::<usize>().ok())
            .flatten()
            .and_then(|number| options.get(number - 1));
            let Some(selected) = selected else {
                return cancelled();
            };
            let mut outcome = object([("outcome", text("selected"))]);
            if let Some(id) = selected.get("optionId") {
                set(&mut outcome, "optionId", id.clone());
            }
            object([("outcome", outcome)])
        })
    })
}

/// One turn in line: a typed line, or a delivery whose listener waits for its outcome.
struct Queued {
    text: String,
    delivered: Option<oneshot::Sender<Result<(), Error>>>,
}

/// Submits the turns one at a time, in the order they were queued.
async fn take_turns(
    session: Arc<ConnectedChatSession>,
    mut turns: mpsc::UnboundedReceiver<Queued>,
    errors: Output,
    say: Output,
    ended: watch::Receiver<bool>,
) {
    while let Some(Queued { text, delivered }) = turns.recv().await {
        let outcome = session.submit(&text, delivered.is_some()).await;
        match delivered {
            // A listener that stopped waits no longer.
            Some(delivered) => drop(delivered.send(outcome)),
            None => {
                if let Err(failure) = outcome {
                    errors(&format!("\n{}\n", failure.0));
                }
                if !*ended.borrow() {
                    say("\n> ");
                }
            }
        }
    }
}

struct Running {
    session: Arc<ConnectedChatSession>,
    broker: Arc<NativeChatClient>,
    turns: mpsc::UnboundedSender<Queued>,
}

impl Running {
    fn submit(&self, text: String) {
        // The consumer outlives every sender.
        let _ = self.turns.send(Queued {
            text,
            delivered: None,
        });
    }
}

/// Runs a connected conversation until the input, the process or a signal ends it.
pub async fn run_chat_terminal<I>(
    state: &DaemonState,
    options: ChatOptions,
    terminal: Terminal<I>,
) -> Result<i32, Error>
where
    I: AsyncBufRead + Unpin + Send + 'static,
{
    let Terminal {
        input,
        mut signals,
        output: say,
        errors,
        interactive,
    } = terminal;
    let snapshot = state.load_snapshot(&options.agent_id).ok_or_else(|| {
        Error("Sincronizá este agente con Agent Hub antes de abrir la terminal conectada.".into())
    })?;
    let kind = field(&snapshot, "cli_kind");
    let resume = options.resume.as_deref();
    let invocation = chat_invocation(&kind, &options.extra, resume)?;
    let cwd = options.cwd.to_string_lossy().into_owned();
    let orca = (options.env)("ORCA_WORKTREE_ID");
    let broker_of = |native: &str| {
        NativeChatClient::new(
            state,
            &options.agent_id,
            native,
            &cwd,
            transport(invocation.format),
            orca.as_deref(),
        )
    };
    // Checked before any native process starts; the registration uses its real id later.
    broker_of("preflight")?;

    let (finish, ended) = watch::channel(false);
    let reply: Reply = Arc::default();
    let search = options.search_path();
    let executable = chat_executable(invocation.command, &search, &options.runtime, cfg!(windows));
    if let Some(reason) = missing_runtime(&executable, &search, cfg!(windows)) {
        return Err(Error(reason.into()));
    }
    let mut env = vec![
        ("PATH".to_owned(), search),
        ("AGENTHUB_CHAT_SESSION".to_owned(), "1".to_owned()),
    ];
    if !executable.prefix.is_empty() {
        env.push(("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned()));
    }
    let mut args = executable.prefix.clone();
    args.extend(invocation.args.iter().cloned());
    let launch = Launch {
        command: &executable.command,
        args: &args,
        cwd: &options.cwd,
        env: &env,
    };
    let handlers = Handlers {
        output: say.clone(),
        permission: permission(say.clone(), reply.clone(), interactive, ended.clone()),
    };
    let protocol = Arc::new(
        ChatProtocol::spawn_with(invocation.format, &launch, handlers)
            .map_err(|failure| Error(failure.0))?,
    );

    let mut lines = input.lines();
    let (typed, mut inbox) = mpsc::unbounded_channel::<Option<String>>();
    let reader = tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            if typed.send(Some(line)).is_err() {
                return;
            }
        }
        let _ = typed.send(None);
    });

    let mut gateway_args = options.gateway.1.clone();
    gateway_args.extend([
        "gateway".to_owned(),
        "--agent".to_owned(),
        options.agent_id.clone(),
        "--state-dir".to_owned(),
        state.root().to_string_lossy().into_owned(),
    ]);
    let servers = [McpServer {
        name: "hub".into(),
        command: options.gateway.0.clone(),
        args: gateway_args,
        env: vec![("ELECTRON_RUN_AS_NODE".into(), "1".into())],
    }];

    let mut queued = VecDeque::new();
    let mut running: Option<Running> = None;
    let mut background = Vec::new();
    let starting = async {
        let native = protocol
            .start(&cwd, &servers, resume)
            .await
            .map_err(|failure| Error(failure.0))?;
        let broker = broker_of(&native)?;
        let registration = broker
            .start(std::process::id())
            .await
            .map_err(|failure| Error(failure.to_string()))?;
        Ok::<_, Error>((native, Arc::new(broker), registration))
    };
    tokio::pin!(starting);
    let mut started = false;
    let (lost, mut listener_lost) = mpsc::channel::<String>(1);

    let outcome = loop {
        tokio::select! {
            result = &mut starting, if !started => {
                started = true;
                let (native, broker, registration) = match result {
                    Ok(started) => started,
                    Err(failure) => break Err(failure),
                };
                let session = Arc::new(ConnectedChatSession::new(protocol.clone(), broker.clone()));
                let hub_session = registration
                    .get("session")
                    .and_then(|session| session.get("id"))
                    .and_then(JsValue::as_str_units)
                    .map(|id| id.to_string_lossy());
                if kind == "kiro"
                    && let (Some(ingest), Some(hub_session)) = (&options.ingest, hub_session)
                {
                    // Updates replayed by `session/load` came before and are never counted.
                    let summary = object([("contextBreakdown", text("summary"))]);
                    protocol.set_prompt_meta(Some(object([("kiro", summary)])));
                    let ingest = ingest.clone();
                    let observer = Mutex::new(KiroConsumptionObserver::new(
                        &hub_session,
                        &native,
                        None,
                    ));
                    protocol.on_session_info(Some(Arc::new(move |_, update| {
                        let observed = observer
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .observe(&update.to_serde());
                        if let Ok(Some(event)) = observed {
                            ingest(event);
                        }
                    })));
                }
                let quota = SessionQuota {
                    root: state.root().to_path_buf(),
                    cli: kind.clone(),
                    executable: executable.clone(),
                    args: options.extra.clone(),
                    cwd: options.cwd.clone(),
                    env: Vec::new(),
                    lookup: options.env.clone(),
                    broker: broker.clone(),
                    protocol: Some(protocol.clone()),
                };
                background.push(tokio::spawn(quota.run(ended.clone())));
                let label = registration
                    .get("session")
                    .and_then(|session| session.get("label"))
                    .map(crate::js::coerce)
                    .unwrap_or_default();
                say(&format!(
                    "\n{label} · {cwd}\nSesión {native}. Escucha activa; /exit para cerrar.\n> "
                ));
                let (turns, waiting) = mpsc::unbounded_channel();
                background.push(tokio::spawn(take_turns(
                    session.clone(),
                    waiting,
                    errors.clone(),
                    say.clone(),
                    ended.clone(),
                )));
                let current = Running { session, broker: broker.clone(), turns };
                // What was typed while the session opened goes before any delivery.
                for line in queued.drain(..) {
                    current.submit(line);
                }
                // `submit` adds the context once; the listener adds none.
                let (listening, delivering) = (broker, current.turns.clone());
                let (mut stop, lost) = (ended.clone(), lost.clone());
                background.push(tokio::spawn(async move {
                    let listened = listening
                        .listen(&mut stop, false, |delivery| {
                            let (delivered, outcome) = oneshot::channel();
                            let _ = delivering.send(Queued {
                                text: delivery,
                                delivered: Some(delivered),
                            });
                            async move {
                                match outcome.await {
                                    Ok(Ok(())) => Ok(()),
                                    _ => Err(super::client::ChatError::Unreachable),
                                }
                            }
                        })
                        .await;
                    if let Err(failure) = listened {
                        let _ = lost.send(failure.to_string()).await;
                    }
                }));
                running = Some(current);
            }
            line = inbox.recv() => {
                let Some(Some(line)) = line else {
                    break Ok(0);
                };
                if answer(&reply, line.clone()) {
                    continue;
                }
                match line.trim() {
                    "/exit" => break Ok(0),
                    "" => {}
                    _ => match &running {
                        Some(current) => current.submit(line),
                        None => queued.push_back(line),
                    },
                }
            }
            Some(signal) = signals.recv() => {
                if signal == TerminalSignal::Terminate {
                    break Ok(0);
                }
                // A turn that cannot be cancelled ends with the process.
                let cancelling = protocol.clone();
                let report = errors.clone();
                let reply = reply.clone();
                tokio::spawn(async move {
                    let cancel = cancelling.cancel();
                    tokio::pin!(cancel);
                    // The cancel is written before the answer of a pending permission.
                    let done = tokio::select! {
                        biased;
                        done = &mut cancel => Some(done),
                        () = std::future::ready(()) => None,
                    };
                    answer(&reply, String::new());
                    let done = match done {
                        Some(done) => done,
                        None => cancel.await,
                    };
                    if let Err(failure) = done {
                        report(&format!("\n{}\n", failure.0));
                    }
                });
                if let Some(current) = &running {
                    let broker = current.broker.clone();
                    let report = errors.clone();
                    tokio::spawn(async move {
                        if let Err(failure) = broker.send("Interrupt").await {
                            report(&format!("\n{failure}\n"));
                        }
                    });
                }
                say("\nTurno cancelado. /exit para cerrar.\n> ");
            }
            Some(failure) = listener_lost.recv() => {
                errors(&format!("\n{failure}\n"));
                break Ok(0);
            }
            () = protocol.closed(), if started => break Ok(0),
        }
    };

    let _ = finish.send(true);
    answer(&reply, String::new());
    reader.abort();
    match running {
        // Dropping its sender ends the turns once the queued ones are answered.
        Some(current) => current.session.close().await,
        None => protocol.close().await,
    }
    for task in background {
        let _ = task.await;
    }
    outcome
}
