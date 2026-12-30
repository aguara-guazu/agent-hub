//! Upstream connections and their pool (`runtime.ts`).
//!
//! One connection per agent and server, reused until the snapshot stops carrying the server, its
//! fingerprint changes or it drops. A failing upstream never breaks a listing, and one that did
//! not connect is not retried during the cooldown.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hub_contracts::interhub::{INTERHUB_JOIN_OPERATION, INTERHUB_JOIN_TIMEOUT_MS};
use hub_js::JsValue;
use hub_mcp::child::{ChildServer, Errors};
use hub_mcp::client::{Client, ClientError};
use hub_mcp::http::RetryBudget;
use hub_mcp::oauth::{AUTH_OAUTH, AUTHORIZATION_REQUIRED_MESSAGE, OAuthStore};
use hub_mcp::protocol::error_code;
use hub_mcp::transport::Channels;

use crate::memory_bridge::is_memory_url;
use crate::policy::args_digest;
use crate::reach::{self, Accounts, Unreachable};
use crate::secrets::SecretResolver;
use crate::spec::UpstreamSpec;

pub const TRANSPORT_STDIO: &str = "stdio";
pub const TRANSPORT_HTTP: &str = "http";

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(20_000);
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(60_000);
pub const DEFAULT_FAILURE_COOLDOWN_MS: u64 = 30_000;
pub const DEFAULT_REDIRECT_URL: &str = "http://127.0.0.1:8765/api/oauth/callback";
pub const CLIENT_NAME: &str = "agenthub";
pub const CLIENT_VERSION: &str = "0.2.0";

const MAX_AUDIT_ERROR: usize = 300;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpstreamErrorKind {
    /// `suppress_cooldown` only when the local core never received the request.
    Connect {
        suppress_cooldown: bool,
    },
    Call,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamError {
    pub kind: UpstreamErrorKind,
    pub slug: String,
    pub reason: String,
}

impl UpstreamError {
    pub fn connect(slug: &str, reason: impl Into<String>) -> Self {
        Self {
            kind: UpstreamErrorKind::Connect {
                suppress_cooldown: false,
            },
            slug: slug.to_owned(),
            reason: reason.into(),
        }
    }

    pub fn call(slug: &str, reason: impl Into<String>) -> Self {
        Self {
            kind: UpstreamErrorKind::Call,
            slug: slug.to_owned(),
            reason: reason.into(),
        }
    }

    pub fn name(&self) -> &'static str {
        match self.kind {
            UpstreamErrorKind::Connect { .. } => "UpstreamConnectError",
            UpstreamErrorKind::Call => "UpstreamCallError",
        }
    }
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "[{}] {}", self.slug, self.reason)
    }
}

impl std::error::Error for UpstreamError {}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub title: String,
    pub description: String,
    pub input_schema: JsValue,
    pub output_schema: Option<JsValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CallResult {
    pub content: Vec<JsValue>,
    pub is_error: bool,
    pub structured_content: Option<JsValue>,
}

/// The text blocks of a result.
pub fn result_text(result: &CallResult) -> String {
    let is_text = JsValue::String("text".into());
    result
        .content
        .iter()
        .filter(|block| block.get("type") == Some(&is_text))
        .map(|block| {
            block
                .get("text")
                .and_then(JsValue::as_str_units)
                .map(hub_js::JsString::to_string_lossy)
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

/// A connected upstream.
pub trait UpstreamConnection: Send + Sync {
    fn list_tools(&self) -> BoxFuture<'_, Result<Vec<ToolDef>, UpstreamError>>;

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        arguments: JsValue,
        meta: Option<JsValue>,
    ) -> BoxFuture<'a, Result<CallResult, UpstreamError>>;

    fn close(&self) -> BoxFuture<'_, ()>;

    fn is_alive(&self) -> bool;
}

/// Puts an upstream of one transport up.
pub trait Runtime: Send + Sync {
    fn connect<'a>(
        &'a self,
        spec: &'a UpstreamSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn UpstreamConnection>, UpstreamError>>;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `Name: message` as the failure reasons of 1.0.1 show an error.
fn describe(error: &ClientError) -> String {
    let message = error.to_string();
    let name = match error {
        ClientError::Rpc(_) => "McpError",
        ClientError::Transport(transport) if transport.undelivered => "CoreUnavailableError",
        ClientError::Transport(_) if message.starts_with("fetch failed") => "TypeError",
        _ => "Error",
    };
    format!("{name}: {message}")
}

fn tool_timeout(name: &str, request: Duration) -> Duration {
    if name == INTERHUB_JOIN_OPERATION {
        request.max(Duration::from_millis(INTERHUB_JOIN_TIMEOUT_MS + 30_000))
    } else {
        request
    }
}

fn text_field(value: &JsValue, key: &str) -> String {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .map(hub_js::JsString::to_string_lossy)
        .unwrap_or_default()
}

/// A connection over an initialized client, with the child process that serves it.
pub struct ClientConnection {
    slug: String,
    client: Client,
    child: Mutex<Option<ChildServer>>,
    request_timeout: Duration,
    alive: AtomicBool,
}

impl ClientConnection {
    fn failed(&self, what: &str, error: &ClientError) -> UpstreamError {
        UpstreamError::call(&self.slug, format!("{what} fallo: {}", describe(error)))
    }
}

impl UpstreamConnection for ClientConnection {
    fn list_tools(&self) -> BoxFuture<'_, Result<Vec<ToolDef>, UpstreamError>> {
        Box::pin(async move {
            let tools = self
                .client
                .list_tools(self.request_timeout)
                .await
                .map_err(|error| {
                    self.alive.store(false, Ordering::Release);
                    self.failed("tools/list", &error)
                })?;
            Ok(tools
                .iter()
                .map(|tool| ToolDef {
                    name: text_field(tool, "name"),
                    title: text_field(tool, "title"),
                    description: text_field(tool, "description"),
                    input_schema: tool.get("inputSchema").cloned().unwrap_or_else(|| {
                        JsValue::Object(vec![
                            ("type".into(), JsValue::String("object".into())),
                            ("properties".into(), JsValue::Object(Vec::new())),
                        ])
                    }),
                    output_schema: tool.get("outputSchema").cloned(),
                })
                .collect())
        })
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        arguments: JsValue,
        meta: Option<JsValue>,
    ) -> BoxFuture<'a, Result<CallResult, UpstreamError>> {
        Box::pin(async move {
            let timeout = tool_timeout(name, self.request_timeout);
            let result = self
                .client
                .call_tool(name, arguments, meta, timeout)
                .await
                .map_err(|error| {
                    // An error the server answered leaves the connection usable.
                    let usable = matches!(&error, ClientError::Rpc(rpc)
                        if rpc.code != error_code::REQUEST_TIMEOUT
                            && rpc.code != error_code::CONNECTION_CLOSED);
                    if !usable {
                        self.alive.store(false, Ordering::Release);
                    }
                    self.failed(&format!("la herramienta {name}"), &error)
                })?;
            let content = match result.get("content") {
                Some(JsValue::Array(blocks)) => blocks.clone(),
                _ => Vec::new(),
            };
            Ok(CallResult {
                content,
                is_error: result.get("isError") == Some(&JsValue::Bool(true)),
                structured_content: result.get("structuredContent").cloned(),
            })
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.alive.store(false, Ordering::Release);
            self.client.close();
            let child = lock(&self.child).take();
            if let Some(child) = child {
                child.close().await;
            }
        })
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.client.is_closed()
    }
}

async fn connect_client(
    slug: &str,
    channels: Channels,
    child: Option<ChildServer>,
    timeout: Duration,
) -> Result<ClientConnection, UpstreamError> {
    // The handshake as a whole has one deadline; each request keeps a later one.
    let handshake = Client::connect(channels, CLIENT_NAME, CLIENT_VERSION, timeout * 2);
    let (reason, suppress_cooldown) = match tokio::time::timeout(timeout, handshake).await {
        Ok(Ok(client)) => {
            return Ok(ClientConnection {
                slug: slug.to_owned(),
                client,
                child: Mutex::new(child),
                request_timeout: DEFAULT_REQUEST_TIMEOUT,
                alive: AtomicBool::new(true),
            });
        }
        Ok(Err(error)) => {
            let undelivered = matches!(&error, ClientError::Transport(x) if x.undelivered);
            (describe(&error), undelivered)
        }
        Err(_) => (
            format!(
                "Error: el MCP server no completo el handshake en {} ms",
                timeout.as_millis()
            ),
            false,
        ),
    };
    if let Some(child) = child {
        child.close().await;
    }
    Err(UpstreamError {
        kind: UpstreamErrorKind::Connect { suppress_cooldown },
        slug: slug.to_owned(),
        reason: format!("no se pudo conectar: {reason}"),
    })
}

fn unreachable(spec: &UpstreamSpec, error: &Unreachable) -> UpstreamError {
    let reason = match error {
        Unreachable::Secret(error) => format!("SecretError: {error}"),
        Unreachable::Start(error) => {
            let detail = match error.kind() {
                std::io::ErrorKind::NotFound => "ENOENT".to_owned(),
                _ => error.to_string(),
            };
            format!(
                "no se pudo conectar: Error: spawn {} {detail}",
                spec.command
            )
        }
        Unreachable::InvalidUrl => "la url del server no es valida".to_owned(),
        Unreachable::NoHttpClient => "no se pudo preparar el cliente HTTP".to_owned(),
        Unreachable::NoAccounts => {
            "este gateway no tiene almacén OAuth configurado (AGENTHUB_OAUTH_DIR)".to_owned()
        }
        Unreachable::Unauthorized => AUTHORIZATION_REQUIRED_MESSAGE.to_owned(),
        Unreachable::Account(error) => format!("no se pudo conectar: Error: {error}"),
        Unreachable::Header(error) => format!("no se pudo conectar: TypeError: {error}"),
    };
    UpstreamError::connect(&spec.slug, reason)
}

/// A stdio server as a child process on this machine.
pub struct HostProcessRuntime {
    resolver: Arc<SecretResolver>,
    connect_timeout: Duration,
}

impl HostProcessRuntime {
    pub fn new(resolver: Arc<SecretResolver>, connect_timeout: Duration) -> Self {
        Self {
            resolver,
            connect_timeout,
        }
    }
}

impl Runtime for HostProcessRuntime {
    fn connect<'a>(
        &'a self,
        spec: &'a UpstreamSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn UpstreamConnection>, UpstreamError>> {
        Box::pin(async move {
            if spec.command.is_empty() {
                return Err(UpstreamError::connect(
                    &spec.slug,
                    "el server stdio no declara comando",
                ));
            }
            let (channels, child) = reach::start(spec, &self.resolver, Errors::Discarded)
                .map_err(|error| unreachable(spec, &error))?;
            let connection =
                connect_client(&spec.slug, channels, Some(child), self.connect_timeout).await?;
            Ok(Arc::new(connection) as Arc<dyn UpstreamConnection>)
        })
    }
}

/// A remote server over streamable HTTP.
pub struct RemoteHttpRuntime {
    resolver: Arc<SecretResolver>,
    connect_timeout: Duration,
    oauth_store: Option<OAuthStore>,
    redirect_url: String,
}

impl RemoteHttpRuntime {
    pub fn new(
        resolver: Arc<SecretResolver>,
        connect_timeout: Duration,
        oauth_store: Option<OAuthStore>,
        redirect_url: Option<String>,
    ) -> Self {
        Self {
            resolver,
            connect_timeout,
            oauth_store,
            redirect_url: redirect_url.unwrap_or_else(|| DEFAULT_REDIRECT_URL.to_owned()),
        }
    }
}

impl Runtime for RemoteHttpRuntime {
    fn connect<'a>(
        &'a self,
        spec: &'a UpstreamSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn UpstreamConnection>, UpstreamError>> {
        Box::pin(async move {
            if spec.url.is_empty() {
                let reason = "el server http no declara url";
                return Err(UpstreamError::connect(&spec.slug, reason));
            }
            let accounts = Accounts {
                store: self.oauth_store.as_ref(),
                redirect_url: &self.redirect_url,
            };
            // The memory upstream is the local core.
            let retry = is_memory_url(&spec.url).then(RetryBudget::default);
            let timeout = retry.map_or(self.connect_timeout, |retry| {
                self.connect_timeout
                    .max(retry.max_wait + Duration::from_secs(10))
            });
            let channels = reach::remote(spec, &self.resolver, accounts, retry)
                .map_err(|error| unreachable(spec, &error))?;
            let connection = connect_client(&spec.slug, channels, None, timeout)
                .await
                .map_err(|error| {
                    let refused = error.reason.contains(AUTHORIZATION_REQUIRED_MESSAGE);
                    if spec.auth == AUTH_OAUTH && refused {
                        UpstreamError::connect(&spec.slug, AUTHORIZATION_REQUIRED_MESSAGE)
                    } else {
                        error
                    }
                })?;
            Ok(Arc::new(connection) as Arc<dyn UpstreamConnection>)
        })
    }
}

/// The runtime a spec gets, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeChoice {
    pub slug: String,
    pub transport: String,
    pub runtime: String,
    pub isolated: bool,
    pub reason: String,
}

/// Correlation of a call of the core with the run, intent and receipt behind it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallTrace {
    pub call_id: Option<String>,
    pub run_id: Option<String>,
    pub intent_id: Option<String>,
}

/// One attempted call. `args_digest` stands for the arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolCallRecord {
    pub agent_id: String,
    pub server_slug: String,
    pub tool_name: String,
    pub args_digest: String,
    pub duration_ms: u64,
    pub is_error: bool,
    pub error: String,
    pub trace: CallTrace,
}

pub type OnCall = Box<dyn Fn(PoolCallRecord) -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Debug, Default)]
pub struct PoolListing {
    /// In the order of the specs.
    pub tools: Vec<(String, Vec<ToolDef>)>,
    pub errors: Vec<(String, String)>,
}

type Key = (String, String);

#[derive(Clone)]
struct Entry {
    connection: Arc<dyn UpstreamConnection>,
    fingerprint: String,
}

struct Failure {
    message: String,
    at: u64,
    fingerprint: String,
}

#[derive(Default)]
struct PoolState {
    entries: HashMap<Key, Entry>,
    failures: HashMap<Key, Failure>,
    choices: HashMap<Key, RuntimeChoice>,
    locks: HashMap<Key, Arc<tokio::sync::Mutex<()>>>,
}

pub struct PoolOptions {
    pub failure_cooldown_ms: u64,
    pub clock: Box<dyn Fn() -> u64 + Send + Sync>,
    /// Whether podman or docker is installed; see `container_engine_available`.
    pub container_engine: bool,
    pub on_call: Option<OnCall>,
}

impl Default for PoolOptions {
    fn default() -> Self {
        Self {
            failure_cooldown_ms: DEFAULT_FAILURE_COOLDOWN_MS,
            clock: Box::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |elapsed| {
                        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                    })
            }),
            container_engine: false,
            on_call: None,
        }
    }
}

pub async fn container_engine_available() -> bool {
    for engine in ["podman", "docker"] {
        let status = tokio::process::Command::new(engine)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status();
        if let Ok(Ok(status)) = tokio::time::timeout(Duration::from_millis(2000), status).await
            && status.success()
        {
            return true;
        }
    }
    false
}

/// The runtimes of 1.0.1 by transport.
pub fn default_runtimes(
    resolver: Arc<SecretResolver>,
    oauth_store: Option<OAuthStore>,
) -> HashMap<String, Arc<dyn Runtime>> {
    let stdio: Arc<dyn Runtime> = Arc::new(HostProcessRuntime::new(
        Arc::clone(&resolver),
        DEFAULT_CONNECT_TIMEOUT,
    ));
    let http: Arc<dyn Runtime> = Arc::new(RemoteHttpRuntime::new(
        resolver,
        DEFAULT_CONNECT_TIMEOUT,
        oauth_store,
        None,
    ));
    HashMap::from([
        (TRANSPORT_STDIO.to_owned(), stdio),
        (TRANSPORT_HTTP.to_owned(), http),
    ])
}

/// The live connections of each agent.
pub struct ConnectionPool {
    runtimes: HashMap<String, Arc<dyn Runtime>>,
    options: PoolOptions,
    state: Mutex<PoolState>,
}

impl ConnectionPool {
    pub fn new(runtimes: HashMap<String, Arc<dyn Runtime>>, options: PoolOptions) -> Self {
        Self {
            runtimes,
            options,
            state: Mutex::default(),
        }
    }

    pub fn connected_slugs(&self, agent_id: &str) -> Vec<String> {
        let mut slugs: Vec<String> = lock(&self.state)
            .entries
            .keys()
            .filter(|(agent, _)| agent == agent_id)
            .map(|(_, slug)| slug.clone())
            .collect();
        slugs.sort();
        slugs
    }

    /// The choices of one agent, or all of them with an empty id.
    pub fn runtime_choices(&self, agent_id: &str) -> Vec<RuntimeChoice> {
        let mut choices: Vec<RuntimeChoice> = lock(&self.state)
            .choices
            .iter()
            .filter(|((agent, _), _)| agent_id.is_empty() || agent == agent_id)
            .map(|(_, choice)| choice.clone())
            .collect();
        choices.sort_by(|a, b| hub_js::locale_compare(&a.slug, &b.slug));
        choices
    }

    /// Chooses the runtime of a spec and says why, without connecting.
    pub fn select_runtime(&self, spec: &UpstreamSpec) -> RuntimeChoice {
        self.select(spec).1
    }

    fn select(&self, spec: &UpstreamSpec) -> (Option<Arc<dyn Runtime>>, RuntimeChoice) {
        let choice = |runtime: &str, reason: String| RuntimeChoice {
            slug: spec.slug.clone(),
            transport: spec.transport.clone(),
            runtime: runtime.to_owned(),
            isolated: false,
            reason,
        };
        if spec.transport != TRANSPORT_STDIO {
            let runtime = self.runtimes.get(&spec.transport).cloned();
            let name = if spec.transport == TRANSPORT_HTTP {
                "remote_http"
            } else {
                &spec.transport
            };
            let reason = if runtime.is_some() {
                "el server ya corre fuera de esta maquina".to_owned()
            } else {
                format!("transporte '{}' sin runtime disponible", spec.transport)
            };
            return (runtime, choice(name, reason));
        }
        let reason = if !self.options.container_engine {
            "no hay runtime de contenedores en esta maquina"
        } else if spec.requires_host_access {
            "excepcion declarada: el catalogo dice que este server necesita el filesystem del host"
        } else {
            "aislamiento en contenedor no implementado en esta etapa; corre sin aislar"
        };
        (
            self.runtimes.get(TRANSPORT_STDIO).cloned(),
            choice("host_process", reason.to_owned()),
        )
    }

    fn key_lock(&self, key: &Key) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.state).locks.entry(key.clone()).or_default())
    }

    /// The live connection of the upstream, connecting when there is none.
    pub async fn get(
        &self,
        agent_id: &str,
        spec: &UpstreamSpec,
    ) -> Result<Arc<dyn UpstreamConnection>, UpstreamError> {
        let key = (agent_id.to_owned(), spec.slug.clone());
        let fingerprint = spec.fingerprint();
        let gate = self.key_lock(&key);
        let _held = gate.lock().await;

        let stale = {
            let mut state = lock(&self.state);
            match state.entries.get(&key) {
                Some(entry) if entry.fingerprint == fingerprint && entry.connection.is_alive() => {
                    return Ok(Arc::clone(&entry.connection));
                }
                _ => state.entries.remove(&key),
            }
        };
        if let Some(entry) = stale {
            entry.connection.close().await;
        }
        let (runtime, choice) = {
            let now = (self.options.clock)();
            let state = lock(&self.state);
            if let Some(failure) = state.failures.get(&key)
                && failure.fingerprint == fingerprint
                && now.saturating_sub(failure.at) < self.options.failure_cooldown_ms
            {
                return Err(UpstreamError::connect(
                    &spec.slug,
                    format!("upstream en espera tras un fallo: {}", failure.message),
                ));
            }
            self.select(spec)
        };
        lock(&self.state)
            .choices
            .insert(key.clone(), choice.clone());

        let outcome = match runtime {
            Some(runtime) => runtime.connect(spec).await,
            None => Err(UpstreamError::connect(&spec.slug, choice.reason)),
        };
        let now = (self.options.clock)();
        let mut state = lock(&self.state);
        match outcome {
            Ok(connection) => {
                state.failures.remove(&key);
                state.entries.insert(
                    key,
                    Entry {
                        connection: Arc::clone(&connection),
                        fingerprint,
                    },
                );
                Ok(connection)
            }
            Err(error) => {
                let suppressed = error.kind
                    == UpstreamErrorKind::Connect {
                        suppress_cooldown: true,
                    };
                if !suppressed {
                    state.failures.insert(
                        key,
                        Failure {
                            message: error.reason.clone(),
                            at: now,
                            fingerprint,
                        },
                    );
                }
                Err(error)
            }
        }
    }

    /// The tools of every upstream; a failing one only adds its reason.
    pub async fn list_tools(
        self: &Arc<Self>,
        agent_id: &str,
        specs: &[UpstreamSpec],
    ) -> PoolListing {
        let mut work = tokio::task::JoinSet::new();
        for (at, spec) in specs.iter().enumerate() {
            let (pool, agent, spec) = (Arc::clone(self), agent_id.to_owned(), spec.clone());
            work.spawn(async move {
                let outcome = match pool.get(&agent, &spec).await {
                    Ok(connection) => match connection.list_tools().await {
                        Ok(tools) => Ok(tools),
                        Err(error) => {
                            pool.evict(&agent, &spec.slug, Some(&connection)).await;
                            Err(error.reason)
                        }
                    },
                    Err(error) => Err(error.reason),
                };
                (at, spec.slug, outcome)
            });
        }
        let mut finished = Vec::new();
        while let Some(joined) = work.join_next().await {
            if let Ok(done) = joined {
                finished.push(done);
            }
        }
        finished.sort_by_key(|(at, ..)| *at);
        let mut listing = PoolListing::default();
        for (_, slug, outcome) in finished {
            match outcome {
                Ok(tools) => listing.tools.push((slug, tools)),
                Err(reason) => listing.errors.push((slug, reason)),
            }
        }
        listing
    }

    /// Calls a tool, never twice: it may have effects. A call that breaks the connection evicts
    /// it. `on_call` gets one record per attempted call, failed connections included.
    pub async fn call_tool(
        &self,
        agent_id: &str,
        spec: &UpstreamSpec,
        name: &str,
        arguments: JsValue,
        meta: Option<JsValue>,
        trace: CallTrace,
    ) -> Result<CallResult, UpstreamError> {
        let started = (self.options.clock)();
        let digest = args_digest(Some(&arguments));
        let outcome = match self.get(agent_id, spec).await {
            Ok(connection) => {
                let outcome = connection.call_tool(name, arguments, meta).await;
                if outcome.is_err() && !connection.is_alive() {
                    self.evict(agent_id, &spec.slug, Some(&connection)).await;
                }
                outcome
            }
            Err(error) => Err(error),
        };
        if let Some(on_call) = &self.options.on_call {
            let (is_error, error) = match &outcome {
                Ok(result) => (result.is_error, String::new()),
                Err(error) => {
                    let units: Vec<u16> =
                        error.reason.encode_utf16().take(MAX_AUDIT_ERROR).collect();
                    (true, String::from_utf16_lossy(&units))
                }
            };
            on_call(PoolCallRecord {
                agent_id: agent_id.to_owned(),
                server_slug: spec.slug.clone(),
                tool_name: name.to_owned(),
                args_digest: digest,
                duration_ms: (self.options.clock)().saturating_sub(started),
                is_error,
                error,
                trace,
            })
            .await;
        }
        outcome
    }

    /// Closes what the new snapshot drops or redefines, and returns those slugs.
    pub async fn reconcile(&self, agent_id: &str, specs: &[UpstreamSpec]) -> Vec<String> {
        let wanted: HashMap<&str, String> = specs
            .iter()
            .map(|spec| (spec.slug.as_str(), spec.fingerprint()))
            .collect();
        let mut stale: Vec<String> = lock(&self.state)
            .entries
            .iter()
            .filter(|((agent, slug), entry)| {
                agent == agent_id && wanted.get(slug.as_str()) != Some(&entry.fingerprint)
            })
            .map(|((_, slug), _)| slug.clone())
            .collect();
        for slug in &stale {
            self.evict(agent_id, slug, None).await;
        }
        let kept = |(agent, slug): &Key| agent != agent_id || wanted.contains_key(slug.as_str());
        let mut state = lock(&self.state);
        state.failures.retain(|key, _| kept(key));
        state.choices.retain(|key, _| kept(key));
        stale.sort();
        stale
    }

    pub async fn close_agent(&self, agent_id: &str) {
        for slug in self.connected_slugs(agent_id) {
            self.evict(agent_id, &slug, None).await;
        }
    }

    pub async fn close(&self) {
        let entries: Vec<Entry> = {
            let mut state = lock(&self.state);
            state.failures.clear();
            state.choices.clear();
            state.entries.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            entry.connection.close().await;
        }
    }

    /// With `failed`, evicts only while the entry is still that connection.
    async fn evict(
        &self,
        agent_id: &str,
        slug: &str,
        failed: Option<&Arc<dyn UpstreamConnection>>,
    ) {
        let key = (agent_id.to_owned(), slug.to_owned());
        let gate = self.key_lock(&key);
        let entry = {
            let _held = gate.lock().await;
            let mut state = lock(&self.state);
            let replaced = failed.is_some_and(|failed| {
                !state
                    .entries
                    .get(&key)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.connection, failed))
            });
            if replaced {
                None
            } else {
                state.entries.remove(&key)
            }
        };
        if let Some(entry) = entry {
            entry.connection.close().await;
        }
    }
}
