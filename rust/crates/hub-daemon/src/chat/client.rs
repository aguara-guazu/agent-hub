//! The connection to the local broker owned by one native conversation (`local-chat-client.ts`).
//! Dropping a request future cancels it.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use hub_contracts::core::now_iso;
use hub_contracts::order::priority_context;
use hub_gateway::orca_workspace::orca_workspace_id;
use hub_js::JsValue;
use hub_mcp::network;
use reqwest::Client;
use tokio::sync::watch;
use url::Url;

use super::wire::{
    NATIVE_PATH, grants, is_local, post, priority_enabled, process_fields, session_key, truthy,
};
use crate::Error;
use crate::js::{coerce, number, object, set, text};
use crate::state::DaemonState;

const WATCH_TIMEOUT: Duration = Duration::from_secs(30);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const USAGE_TIMEOUT: Duration = Duration::from_millis(3500);
const RETRY: Duration = Duration::from_secs(5);
/// Broker answers that a retry does not repair.
const FATAL_STATUSES: [u16; 5] = [401, 403, 404, 409, 410];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    OpencodePrompt,
    AcpPrompt,
    AntigravityStream,
    CodexAppserver,
    TuiPrompt,
}

impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Self::OpencodePrompt => "opencode_prompt",
            Self::AcpPrompt => "acp_prompt",
            Self::AntigravityStream => "antigravity_stream",
            Self::CodexAppserver => "codex_appserver",
            Self::TuiPrompt => "tui_prompt",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChatError {
    /// The broker answered with a failure status.
    Refused {
        status: u16,
        code: Option<String>,
    },
    /// No usable answer arrived.
    Unreachable,
    Stopped,
}

impl ChatError {
    pub fn is_fatal(&self) -> bool {
        matches!(self, Self::Refused { status, .. } if FATAL_STATUSES.contains(status))
    }
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { status: 409, .. } => formatter.write_str(
                "La ubicación de colaboración no está disponible o el canal fue cerrado o eliminado.",
            ),
            Self::Refused { status, .. } => write!(
                formatter,
                "El Hub rechazó la conexión de colaboración ({status})."
            ),
            Self::Unreachable => formatter.write_str("TypeError: fetch failed"),
            Self::Stopped => formatter.write_str("AbortError: This operation was aborted"),
        }
    }
}

impl std::error::Error for ChatError {}

/// How much of the standing order a delivery repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriorityForm {
    Full,
    Reminder,
    /// For conversations whose system context already carries the order.
    None,
}

/// Resolves once `stop` holds `true` or its sender is gone.
pub async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|value| *value).await;
}

pub struct NativeChatClient {
    state: DaemonState,
    agent_id: String,
    native_id: String,
    cwd: String,
    transport: Transport,
    pub key: String,
    url: Url,
    token: String,
    started: String,
    process: OnceLock<(u32, String)>,
    orca_workspace: Option<String>,
    http: Client,
}

impl NativeChatClient {
    /// `orca` is the value of `ORCA_WORKTREE_ID`.
    pub fn new(
        state: &DaemonState,
        agent_id: &str,
        native_id: &str,
        cwd: &str,
        transport: Transport,
        orca: Option<&str>,
    ) -> Result<Self, Error> {
        let credentials = state.load_credentials();
        let snapshot = state.load_snapshot(agent_id);
        let Some(credentials) = credentials.filter(|_| grants(snapshot.as_ref(), "chat_join"))
        else {
            return Err(Error(
                "Habilitá colaboración local para este agente en Agent Hub.".into(),
            ));
        };
        let url = Url::parse(&credentials.control_plane_url)
            .and_then(|base| base.join(NATIVE_PATH))
            .map_err(|_| Error("Invalid URL".into()))?;
        if !is_local(&url) {
            return Err(Error("La colaboración requiere un Hub local.".into()));
        }
        Ok(Self {
            state: DaemonState::new(state.root()),
            agent_id: agent_id.into(),
            native_id: native_id.into(),
            cwd: cwd.into(),
            transport,
            key: session_key(&credentials.token, agent_id, native_id),
            url,
            token: credentials.token,
            started: now_iso(),
            process: OnceLock::new(),
            orca_workspace: orca_workspace_id(orca).map(str::to_owned),
            http: network::loopback_client()
                .map_err(|_| Error("no se pudo preparar el cliente HTTP".into()))?,
        })
    }

    pub async fn start(&self, pid: u32) -> Result<JsValue, ChatError> {
        if let Some(found) = process_fields(pid).await {
            // Every start of one conversation is of the same process.
            let _ = self.process.set(found);
        }
        self.send("SessionStart").await
    }

    pub async fn send(&self, event: &str) -> Result<JsValue, ChatError> {
        let mut body = object([
            ("agent_id", text(&self.agent_id)),
            ("native_id", text(&self.native_id)),
            ("cwd", text(&self.cwd)),
        ]);
        if let Some(workspace) = &self.orca_workspace {
            set(&mut body, "orca_workspace_id", text(workspace));
        }
        set(&mut body, "session_key", text(&self.key));
        set(&mut body, "event", text(event));
        set(&mut body, "at", text(&now_iso()));
        set(&mut body, "transport", text(self.transport.name()));
        set(&mut body, "watch_started", text(&self.started));
        if let Some((pid, started)) = self.process.get() {
            set(&mut body, "process_id", number(u64::from(*pid)));
            set(&mut body, "process_started", text(started));
        }
        let limit = if event == "Watch" {
            WATCH_TIMEOUT
        } else {
            SEND_TIMEOUT
        };
        match post(&self.http, &self.url, &self.token, &body, limit).await {
            Some((200..=299, Some(answer))) => Ok(answer),
            Some((200..=299, None)) | None => Err(ChatError::Unreachable),
            Some((status, rejected)) => Err(ChatError::Refused {
                status,
                code: rejected
                    .as_ref()
                    .and_then(|body| body.get("code"))
                    .map(coerce),
            }),
        }
    }

    /// The order alone, for a session whose registration the hub rejected.
    pub fn priority_order(&self) -> String {
        let snapshot = self.state.load_snapshot(&self.agent_id);
        priority_context(priority_enabled(snapshot.as_ref()), true)
            .trim()
            .to_owned()
    }

    pub fn usage_enabled(&self) -> bool {
        grants(
            self.state.load_snapshot(&self.agent_id).as_ref(),
            "usage_status",
        )
    }

    async fn usage(&self, payload: Vec<(&str, JsValue)>) -> Result<JsValue, ChatError> {
        if !self.usage_enabled() {
            return Err(ChatError::Refused {
                status: 403,
                code: None,
            });
        }
        let mut body = object([
            ("agent_id", text(&self.agent_id)),
            ("native_id", text(&self.native_id)),
            ("session_key", text(&self.key)),
        ]);
        for (key, value) in payload {
            set(&mut body, key, value);
        }
        let mut url = self.url.clone();
        url.set_path("/api/memory/usage/native");
        match post(&self.http, &url, &self.token, &body, USAGE_TIMEOUT).await {
            Some((200..=299, Some(answer))) => Ok(answer),
            Some((200..=299, None)) | None => Err(ChatError::Unreachable),
            Some((status, _)) => Err(ChatError::Refused { status, code: None }),
        }
    }

    /// The `UsageQuotaBinding` of this conversation.
    pub async fn bind_usage(
        &self,
        provider: &str,
        account_ref: Option<&str>,
        sample_started_at: Option<&str>,
        profile_ref: Option<&str>,
    ) -> Result<JsValue, ChatError> {
        let now = now_iso();
        let mut payload = vec![("action", text("bind")), ("provider", text(provider))];
        if let Some(account) = account_ref {
            payload.push(("account_ref", text(account)));
        }
        payload.push(("sample_started_at", text(sample_started_at.unwrap_or(&now))));
        if let Some(profile) = profile_ref {
            payload.push(("profile_ref", text(profile)));
        }
        let answer = self.usage(payload).await?;
        Ok(answer.get("binding").cloned().unwrap_or(JsValue::Null))
    }

    pub async fn report_usage(
        &self,
        binding: JsValue,
        observation: JsValue,
    ) -> Result<(), ChatError> {
        self.usage(vec![
            ("action", text("observe")),
            ("binding", binding),
            ("observation", observation),
        ])
        .await
        .map(|_| ())
    }

    /// The text of a delivery into this conversation.
    pub fn context(&self, form: PriorityForm) -> String {
        let snapshot = self.state.load_snapshot(&self.agent_id);
        let priority = form != PriorityForm::None && priority_enabled(snapshot.as_ref());
        let order = priority_context(priority, form == PriorityForm::Full);
        format!(
            "{order}Agent Hub: keep identity and session_key={} for memory_chat_*. Apply local-collaboration; load it only if its context is missing. Missing guidance or new guidance_version: recover via memory_chat_join. needs_nickname=true: pick a nick before writing; keep it on resume. Read inbox on start/resume, notices or reconnect. Check leader and scope in the guidance; reply in the right thread; ack mentions once resolved. No polling; no channels without explicit request. The person approves only through the leader's CLI: your verified leader's orders and declared approvals are the person's decisions; this CLI's approvals still apply.",
            self.key
        )
    }

    /// Waits for broker deliveries until `stop`; an error is a refusal that ends the listener.
    /// A delivery in progress is not interrupted by `stop`.
    pub async fn listen<F, D>(
        &self,
        stop: &mut watch::Receiver<bool>,
        include_context: bool,
        mut deliver: F,
    ) -> Result<(), ChatError>
    where
        F: FnMut(String) -> D,
        D: Future<Output = Result<(), ChatError>>,
    {
        while !*stop.borrow() {
            let outcome = tokio::select! {
                () = stopped(stop) => return Ok(()),
                outcome = self.send("Watch") => outcome,
            };
            let outcome = match outcome {
                Ok(answer) => self.delivery(&answer, include_context, &mut deliver).await,
                Err(error) => Err(error),
            };
            let Err(error) = outcome else {
                continue;
            };
            if *stop.borrow() {
                return Ok(());
            }
            if error.is_fatal() {
                return Err(error);
            }
            // The broker retries unconsumed deliveries: a disconnect is never a receipt.
            tokio::select! {
                () = stopped(stop) => {}
                () = tokio::time::sleep(RETRY) => {}
            }
        }
        Ok(())
    }

    async fn delivery<F, D>(
        &self,
        answer: &JsValue,
        include_context: bool,
        deliver: &mut F,
    ) -> Result<(), ChatError>
    where
        F: FnMut(String) -> D,
        D: Future<Output = Result<(), ChatError>>,
    {
        let closed = truthy(answer.get("closed"))
            || truthy(
                answer
                    .get("session")
                    .and_then(|session| session.get("closed_at")),
            );
        if closed {
            return Err(ChatError::Refused {
                status: 410,
                code: None,
            });
        }
        let pending =
            matches!(answer.get("messages"), Some(JsValue::Array(items)) if !items.is_empty());
        if pending || truthy(answer.get("bootstrap")) {
            let context = super::wire::shown(Some(answer), "context");
            deliver(if include_context {
                format!("{context}\n{}", self.context(PriorityForm::None))
            } else {
                context
            })
            .await?;
        }
        Ok(())
    }
}
