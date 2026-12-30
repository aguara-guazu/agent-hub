//! The only MCP entry a client sees (`server.ts`).
//!
//! `tools/list` answers from the cached snapshot: it connects to no upstream and waits for no
//! network. `tools/call` resolves the policy against the snapshot of that instant, so turning a
//! tool off denies the next call even while the client still lists it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use hub_contracts::core::SKILL_TOOL_NAME;
use hub_contracts::run_profiles::{
    ProfileEndpoint, ProfileToolRef, RUN_PROFILE_DENIAL, RunProfileKind, profile_allows_tool,
};
use hub_js::JsValue;
use hub_mcp::jsonrpc::RpcError;
use hub_mcp::peer::HandlerFuture;
use hub_mcp::server::{Server, ServerInfo, Tools};
use hub_mcp::transport::Channels;
use tokio::sync::{Notify, OnceCell};
use tokio::task::JoinHandle;

use crate::audit::{HttpReporter, ToolCallRecord};
use crate::files::uuid;
use crate::js::{get_str, object, set, string, truthy};
use crate::memory_bridge::{
    JIRA_REREADS, MEMORY_META_KEY, is_jira_tool, is_jira_write, is_memory_url, issues_in,
    reread_args, resident_read_annotations, site_from_args, written_key,
};
use crate::memory_lifecycle::{native_session, session_for_call};
use crate::memory_outbox::{
    MemoryDelivery, MemoryOutbox, Operation, Reread, SiteLookup, now_iso, now_ms, sync_incomplete,
};
use crate::orca_workspace::orca_workspace_id;
use crate::policy::{
    DECISION_ALLOW, DECISION_DENY, ExposedTool, POLL_INTERVAL, PolicyStore, SnapshotView,
    args_digest, denial_message, server_off_message, unknown_tool_message,
};
use crate::runtime::BoxFuture;
use crate::runtime::{CallResult, CallTrace, ConnectionPool, result_text};
use crate::skills;
use crate::spec::UpstreamSpec;
use crate::tool_schema::client_tool_schema;
use crate::tui_session::{TuiEnv, bind_tui_session};

pub const SERVER_NAME: &str = "agenthub";
pub const SERVER_VERSION: &str = "0.2.0";

const MAX_SERVER_SLUG: usize = 48;
const MAX_TOOL_NAME: usize = 128;
const MAX_EXPOSED_NAME: usize = 64;
/// Issues of one `sync_tasks`.
const SYNC_BATCH: usize = 500;

const INSTRUCTIONS: &str = "Hub tools and skills are policy-checked per call. \
Local collaboration: skill local-collaboration, else memory_skill_reference(section: \"local-collaboration\"). \
Keep the given identity/session_key. Verify Hub scope and leader_id; user instructions and native permissions prevail. The Hub notifies; never poll via the model.";

/// The server the audit shows for the tool of the gateway itself.
const SKILL_TOOL_SERVER: &str = "hub";
/// How long the Jira mirror may hold the result of a call.
const JIRA_MIRROR_TIMEOUT: Duration = Duration::from_millis(10_000);
/// How long closing may wait for the notes of the session.
const SESSION_END_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long closing waits for the core to accept a connection before leaving the delivery queued.
const CORE_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
const ROOTS_TIMEOUT: Duration = Duration::from_millis(1500);

/// Brings the policy of the agent up to date from the core.
pub type RefreshPolicy = Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;
/// Told the hash the client just listed.
pub type OnListed = Box<dyn Fn(&str) + Send + Sync>;
/// The variables of the process the client started.
pub type Environment = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct GatewayOptions {
    pub reporter: Option<HttpReporter>,
    pub on_listed: Option<OnListed>,
    pub refresh_policy: Option<RefreshPolicy>,
    pub hub_url: Option<String>,
    pub outbox: Option<MemoryOutbox>,
    pub environment: Environment,
}

impl Default for GatewayOptions {
    fn default() -> Self {
        Self {
            reporter: None,
            on_listed: None,
            refresh_policy: None,
            hub_url: None,
            outbox: None,
            environment: Box::new(|name| std::env::var(name).ok()),
        }
    }
}

/// Why a gateway could not be built.
#[derive(Debug)]
pub struct StartError(String);

impl std::fmt::Display for StartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for StartError {}

struct Inner {
    agent: String,
    store: Arc<PolicyStore>,
    pool: Arc<ConnectionPool>,
    options: GatewayOptions,
    /// One gateway process is one agent session for the memory.
    session_id: String,
    server: OnceLock<Server>,
    work_folder: OnceCell<Option<String>>,
    /// `_meta` of each session that used the memory, in the order they appeared.
    memory_sessions: Mutex<Vec<(String, JsValue)>>,
    memory_used: AtomicBool,
    closed: AtomicBool,
    policy_changed: Notify,
}

/// The gateway of one agent.
pub struct GatewayServer {
    inner: Arc<Inner>,
    ticker: Mutex<Option<JoinHandle<()>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text_block(text: &str) -> JsValue {
    object([("type", string("text")), ("text", string(text))])
}

fn text_result(text: &str) -> JsValue {
    object([("content", JsValue::Array(vec![text_block(text)]))])
}

fn error_result(message: &str) -> JsValue {
    let mut result = text_result(message);
    set(&mut result, "isError", JsValue::Bool(true));
    result
}

/// `String.prototype.slice(0, limit)`.
fn sliced(text: &str, limit: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(limit).collect();
    String::from_utf16_lossy(&units)
}

/// What an audit record says about a call, apart from how long it took.
struct Call<'a> {
    server: &'a str,
    tool: &'a str,
    exposed: &'a str,
    digest: &'a str,
    started: Instant,
}

impl Inner {
    async fn report(&self, call: &Call<'_>, decision: &str, denial_reason: &str, error: &str) {
        let Some(reporter) = &self.options.reporter else {
            return;
        };
        let record = ToolCallRecord {
            agent_id: self.agent.clone(),
            server_slug: sliced(call.server, MAX_SERVER_SLUG),
            tool_name: sliced(call.tool, MAX_TOOL_NAME),
            exposed_name: sliced(call.exposed, MAX_EXPOSED_NAME),
            decision: decision.to_owned(),
            args_digest: call.digest.to_owned(),
            duration_ms: u64::try_from((call.started.elapsed().as_micros() + 500) / 1000)
                .unwrap_or(u64::MAX),
            denial_reason: denial_reason.to_owned(),
            error: error.to_owned(),
        };
        // A report that fails never changes the outcome of the call.
        let _ = reporter.report(&record).await;
    }

    fn env(&self, name: &str) -> Option<String> {
        (self.options.environment)(name).filter(|value| !value.is_empty())
    }

    async fn refresh_policy(&self) {
        self.store.reload();
        if let Some(refresh) = &self.options.refresh_policy {
            refresh().await;
        }
    }

    /// The first MCP root of the client, else the folder the gateway was started in.
    async fn working_folder(&self) -> Option<String> {
        let resolve = async {
            if let Some(server) = self.server.get().filter(|server| server.client_has_roots())
                && let Ok(roots) = server.list_roots(ROOTS_TIMEOUT).await
                && let Some(path) = roots
                    .iter()
                    .filter(|uri| uri.starts_with("file://"))
                    .find_map(|uri| url::Url::parse(uri).ok()?.to_file_path().ok())
            {
                return Some(path.to_string_lossy().into_owned());
            }
            std::env::current_dir()
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        };
        self.work_folder.get_or_init(|| resolve).await.clone()
    }

    async fn memory_meta(&self, view: &SnapshotView, native: Option<JsValue>) -> JsValue {
        let environment = |name: &str| self.env(name);
        if let Some(tui) = TuiEnv::of(&self.agent, environment)
            && let Some(native_id) = self.env("KIRO_SESSION_ID")
        {
            bind_tui_session(&tui, &native_id);
        }
        self.memory_used.store(true, Ordering::Relaxed);
        let workspace = self.env("ORCA_WORKTREE_ID");
        let workspace = orca_workspace_id(workspace.as_deref());
        let tui = self
            .env("AGENTHUB_TUI_SESSION")
            .filter(|_| self.env("AGENTHUB_TUI_AGENT").as_deref() == Some(&self.agent));
        let who = match (tui, native) {
            (Some(session), _) => {
                let cwd = self.working_folder().await;
                let mut who = native_session(&self.agent, &view.cli_kind, &session, cwd.as_deref());
                if let Some(id) = workspace {
                    set(&mut who, "orca_workspace_id", string(id));
                }
                who
            }
            (None, Some(native)) => native,
            (None, None) => {
                let client = self.server.get().and_then(Server::client_name);
                let cwd = self.working_folder().await;
                let mut who = object([
                    ("agent_id", string(&self.agent)),
                    ("cli_kind", string(&view.cli_kind)),
                    ("client", string(client.as_deref().unwrap_or_default())),
                    ("session_id", string(&self.session_id)),
                    ("cwd", cwd.as_deref().map_or(JsValue::Null, string)),
                ]);
                if let Some(id) = workspace {
                    set(&mut who, "orca_workspace_id", string(id));
                }
                who
            }
        };
        let session = get_str(&who, "session_id").unwrap_or_default();
        let meta = object([(MEMORY_META_KEY, who)]);
        let mut sessions = lock(&self.memory_sessions);
        match sessions.iter_mut().find(|(known, _)| *known == session) {
            Some(entry) => entry.1 = meta.clone(),
            None => sessions.push((session, meta.clone())),
        }
        meta
    }

    /// The memory server of the view, when it exposes `tool`.
    fn memory_for<'a>(view: &'a SnapshotView, tool: &str) -> Option<&'a UpstreamSpec> {
        view.upstreams()
            .find(|spec| is_memory_url(&spec.url))
            .filter(|spec| {
                view.tools
                    .iter()
                    .any(|item| item.server_slug == spec.slug && item.tool_name == tool)
            })
    }

    /// The profile of a run narrows list and call again, so a cached list cannot reach past it.
    fn profile_permits(view: &SnapshotView, tool: &ExposedTool) -> bool {
        let Some(kind) = RunProfileKind::parse(&view.cli_kind) else {
            return true;
        };
        view.spec_for(&tool.server_slug).is_some_and(|spec| {
            profile_allows_tool(
                kind,
                ProfileToolRef {
                    memory: is_memory_url(&spec.url),
                    tool: &tool.tool_name,
                    endpoint: Some(ProfileEndpoint {
                        transport: &spec.transport,
                        url: &spec.url,
                    }),
                },
            )
        })
    }

    /// Delivers what is due.
    async fn flush_memory(&self) {
        let Some(outbox) = &self.options.outbox else {
            return;
        };
        if outbox.next_available().is_none_or(|at| at > now_ms()) {
            return;
        }
        self.refresh_policy().await;
        outbox.flush(|| self.store.current(), &self.pool).await;
    }

    async fn mirror_jira(
        &self,
        view: &SnapshotView,
        spec: &UpstreamSpec,
        tool_name: &str,
        args: &JsValue,
        result: &CallResult,
        native: Option<JsValue>,
    ) -> Result<(), ()> {
        let Some(memory) = Self::memory_for(view, "sync_tasks") else {
            return Ok(());
        };
        let mut issues = issues_in(result);
        let key = is_jira_write(tool_name)
            .then(|| written_key(args, result))
            .flatten();
        let of_server = |wanted: &dyn Fn(&str) -> bool| {
            view.tools.iter().find(|tool| {
                tool.server_slug == spec.slug && wanted(&hub_js::lower(&tool.tool_name))
            })
        };
        let reread = of_server(&|name| JIRA_REREADS.contains(&name));
        let read_args = key
            .as_ref()
            .zip(reread)
            .and_then(|(key, reread)| reread_args(&reread.tool_name, args, key));
        let reread = reread.zip(read_args);
        let site = site_from_args(args);
        let meta = self.memory_meta(view, native).await;
        let cloud_id = get_str(args, "cloudId");
        let resources = cloud_id
            .as_ref()
            .filter(|_| site.is_none())
            .and_then(|_| of_server(&|name| name == "getaccessibleatlassianresources"));
        let sync_args = |batch: &[JsValue]| {
            let mut sync = object([
                ("issues", JsValue::Array(batch.to_vec())),
                ("source", string("mcp_mirror")),
            ]);
            if let Some(site) = &site {
                set(&mut sync, "site_url", string(site));
            }
            sync
        };

        if let Some(outbox) = &self.options.outbox
            && (!issues.is_empty() || reread.is_some())
        {
            let mut ids = Vec::new();
            for offset in (0..issues.len().max(1)).step_by(SYNC_BATCH) {
                let batch = issues.get(offset..).unwrap_or_default();
                let delivery = MemoryDelivery {
                    operation: Operation::SyncTasks,
                    args: sync_args(&batch[..batch.len().min(SYNC_BATCH)]),
                    meta: meta.clone(),
                    site_lookup: resources
                        .zip(cloud_id.as_ref())
                        .map(|(tool, cloud)| SiteLookup {
                            server: spec.slug.clone(),
                            tool: tool.tool_name.clone(),
                            cloud_id: cloud.clone(),
                        }),
                    reread: reread.as_ref().map(|(tool, read)| Reread {
                        server: spec.slug.clone(),
                        tool: tool.tool_name.clone(),
                        args: read.clone(),
                    }),
                };
                ids.push(outbox.enqueue(delivery).map_err(drop)?);
            }
            let pending = || ids.iter().any(|id| outbox.has(id));
            self.flush_memory().await;
            // A drain under way may have read the folder before these entries existed.
            if pending() {
                self.flush_memory().await;
            }
            return if pending() { Err(()) } else { Ok(()) };
        }

        if let Some((tool, read)) = reread {
            let fresh = self
                .pool
                .call_tool(
                    &self.agent,
                    spec,
                    &tool.tool_name,
                    read,
                    None,
                    CallTrace::default(),
                )
                .await
                .map_err(drop)?;
            if fresh.is_error {
                return Err(());
            }
            issues.extend(issues_in(&fresh));
        }
        if issues.is_empty() {
            return if is_jira_write(tool_name) {
                Err(())
            } else {
                Ok(())
            };
        }
        for batch in issues.chunks(SYNC_BATCH) {
            let mirrored = self
                .pool
                .call_tool(
                    &self.agent,
                    memory,
                    "sync_tasks",
                    sync_args(batch),
                    Some(meta.clone()),
                    CallTrace::default(),
                )
                .await
                .map_err(drop)?;
            if mirrored.is_error || sync_incomplete(&mirrored) == Some(true) {
                return Err(());
            }
        }
        Ok(())
    }

    /// Whether the memory server accepts connections. With the hub off, a delivery would only
    /// hold the client until the deadline.
    async fn core_listens(&self) -> bool {
        let view = self.store.current();
        let Some(addresses) = view
            .upstreams()
            .find(|spec| is_memory_url(&spec.url))
            .and_then(|spec| url::Url::parse(&spec.url).ok()?.socket_addrs(|| None).ok())
        else {
            return false;
        };
        let connect = tokio::net::TcpStream::connect(addresses.as_slice());
        matches!(
            tokio::time::timeout(CORE_PROBE_TIMEOUT, connect).await,
            Ok(Ok(_))
        )
    }

    async fn end_memory_session(&self) {
        if let Some(outbox) = &self.options.outbox {
            let sessions: Vec<_> = lock(&self.memory_sessions).drain(..).collect();
            for (_, meta) in sessions {
                let args = object([
                    ("reason", string("session_end")),
                    ("before", string(&now_iso())),
                ]);
                // What cannot be queued is lost with the session; closing goes on.
                let _ = outbox.enqueue(MemoryDelivery {
                    operation: Operation::FinishNotes,
                    args,
                    meta,
                    site_lookup: None,
                    reread: None,
                });
            }
            // Queued first: what is not sent now goes out from the core or another gateway.
            if self.core_listens().await {
                let _ = tokio::time::timeout(SESSION_END_TIMEOUT, self.flush_memory()).await;
            }
            return;
        }
        let view = self.store.current();
        let Some(memory) = Self::memory_for(&view, "finish_notes") else {
            return;
        };
        let meta = self.memory_meta(&view, None).await;
        let finish = self.pool.call_tool(
            &self.agent,
            memory,
            "finish_notes",
            object([("reason", string("session_end"))]),
            Some(meta),
            CallTrace::default(),
        );
        let _ = tokio::time::timeout(SESSION_END_TIMEOUT, finish).await;
    }

    async fn list_tools(&self) -> JsValue {
        self.refresh_policy().await;
        let view = self.store.current();
        if let Some(on_listed) = &self.options.on_listed {
            on_listed(&view.snapshot_hash);
        }
        let mut tools: Vec<JsValue> = view
            .tools
            .iter()
            .filter(|tool| Self::profile_permits(&view, tool))
            .map(|tool| {
                let mut listed = object([("name", string(&tool.exposed_name))]);
                if !tool.title.is_empty() {
                    set(&mut listed, "title", string(&tool.title));
                }
                if !tool.description.is_empty() {
                    set(&mut listed, "description", string(&tool.description));
                }
                let annotations = view.spec_for(&tool.server_slug).and_then(|spec| {
                    resident_read_annotations(
                        &spec.transport,
                        &spec.url,
                        &tool.tool_name,
                        self.options.hub_url.as_deref(),
                    )
                });
                if let Some(annotations) = annotations {
                    set(&mut listed, "annotations", annotations);
                }
                let schema = client_tool_schema(&tool.input_schema, &view.cli_kind);
                set(&mut listed, "inputSchema", JsValue::from(&schema));
                listed
            })
            .collect();
        tools.extend(skills::tool(&view));
        object([("tools", JsValue::Array(tools))])
    }

    /// `use_skill`: the current policy decides, as for any other call.
    async fn call_skill(&self, view: &SnapshotView, args: &JsValue, call: Call<'_>) -> JsValue {
        let trimmed = |key| {
            get_str(args, key)
                .map(|text| text.trim().to_owned())
                .unwrap_or_default()
        };
        let slug = trimmed("slug");
        let file = trimmed("file");
        let Some(skill) = view.skill(&slug) else {
            let message = match view.denied_skill(&slug) {
                Some(denied) => {
                    let mut message = format!(
                        "The hub turned off skill '{slug}' for this agent; it is not delivered."
                    );
                    if !denied.detail.is_empty() {
                        message.push_str(&format!(" Reason: {}.", denied.detail));
                    }
                    if !denied.source.is_empty() {
                        message.push_str(&format!(" Deciding level: {}.", denied.source));
                    }
                    message.push_str(" Turn it on in the hub panel to restore it.");
                    message
                }
                None => {
                    let available: Vec<&str> =
                        view.skills.iter().map(|item| item.slug.as_str()).collect();
                    let available = available.join(", ");
                    let available = if available.is_empty() {
                        "none"
                    } else {
                        &available
                    };
                    format!(
                        "No skill '{slug}' is enabled for this agent. Available skills: {available}."
                    )
                }
            };
            self.report(&call, DECISION_DENY, &message, "").await;
            return error_result(&message);
        };
        let answer = if file.is_empty() {
            Ok(skills::document(skill))
        } else if skill.source != crate::policy::SkillOrigin::External {
            Err(format!(
                "Skill '{slug}' is a single SKILL.md with no auxiliary files."
            ))
        } else {
            skills::read_file(skill, &file)
        };
        match answer {
            Ok(text) => {
                self.report(&call, DECISION_ALLOW, "", "").await;
                text_result(&text)
            }
            Err(message) => {
                self.report(&call, DECISION_ALLOW, "", &message).await;
                error_result(&message)
            }
        }
    }

    /// The denial path: what the product is about.
    async fn deny(
        &self,
        view: &SnapshotView,
        name: &str,
        digest: &str,
        started: Instant,
    ) -> JsValue {
        let (message, server, tool) = match view.denial_for(name) {
            Some(denied) => {
                let (server, tool) = denied.slug.split_once('/').unwrap_or((&denied.slug, ""));
                (denial_message(denied), server.to_owned(), tool.to_owned())
            }
            None => match view.denied_server_for(name, "") {
                Some(off) => (
                    server_off_message(name, off),
                    off.slug.clone(),
                    String::new(),
                ),
                None => (unknown_tool_message(name), String::new(), String::new()),
            },
        };
        let call = Call {
            server: &server,
            tool: &tool,
            exposed: name,
            digest,
            started,
        };
        self.report(&call, DECISION_DENY, &message, "").await;
        error_result(&message)
    }

    async fn call_tool(self: Arc<Self>, params: JsValue) -> JsValue {
        let started = Instant::now();
        self.refresh_policy().await;
        // One view for the whole call; the next one already sees a newer policy.
        let view = self.store.current();
        let name = get_str(&params, "name").unwrap_or_default();
        let args = params
            .get("arguments")
            .filter(|args| truthy(Some(args)))
            .cloned()
            .unwrap_or_else(|| JsValue::Object(Vec::new()));
        let digest = args_digest(Some(&args));

        let found = view.tool(&name);
        if found.is_none() && name == SKILL_TOOL_NAME && skills::delivered_by_tool(&view.cli_kind) {
            let call = Call {
                server: SKILL_TOOL_SERVER,
                tool: SKILL_TOOL_NAME,
                exposed: SKILL_TOOL_NAME,
                digest: &digest,
                started,
            };
            return self.call_skill(&view, &args, call).await;
        }
        let Some(tool) = found else {
            return self.deny(&view, &name, &digest, started).await;
        };
        let call = Call {
            server: &tool.server_slug,
            tool: &tool.tool_name,
            exposed: &name,
            digest: &digest,
            started,
        };
        if !Self::profile_permits(&view, tool) {
            self.report(&call, DECISION_DENY, RUN_PROFILE_DENIAL, "")
                .await;
            return error_result(&format!("{RUN_PROFILE_DENIAL}: '{name}'."));
        }
        let Some(spec) = view.spec_for(&tool.server_slug) else {
            let message = format!(
                "The hub has no connection data for server '{}', so it cannot run '{name}'.",
                tool.server_slug
            );
            self.report(&call, DECISION_DENY, &message, "").await;
            return error_result(&message);
        };

        let native = self
            .options
            .outbox
            .as_ref()
            .and_then(|outbox| session_for_call(outbox.directory(), &name, &args));
        let meta = match is_memory_url(&spec.url) {
            true => Some(self.memory_meta(&view, native.clone()).await),
            false => None,
        };
        let mirrored = meta.is_none() && is_jira_tool(&tool.tool_name);
        let outcome = self
            .pool
            .call_tool(
                &self.agent,
                spec,
                &tool.tool_name,
                args.clone(),
                meta,
                CallTrace::default(),
            )
            .await;
        match outcome {
            Ok(mut result) => {
                if mirrored && !result.is_error {
                    self.mirror_within_deadline(&view, tool, args, &mut result, native)
                        .await;
                }
                let error = if result.is_error {
                    result_text(&result)
                } else {
                    String::new()
                };
                self.report(&call, DECISION_ALLOW, "", &error).await;
                let mut answer = object([
                    ("content", JsValue::Array(result.content)),
                    ("isError", JsValue::Bool(result.is_error)),
                ]);
                if let Some(content) = result.structured_content.filter(|x| truthy(Some(x))) {
                    set(&mut answer, "structuredContent", content);
                }
                answer
            }
            // The upstream failed but the policy said yes: the audit records `allow`.
            Err(error) => {
                let message = format!(
                    "The hub allowed '{name}' but the MCP server did not respond: {}",
                    error.reason
                );
                self.report(&call, DECISION_ALLOW, "", &error.reason).await;
                error_result(&message)
            }
        }
    }

    /// Keeps the result of a successful Jira call, and says so when the local mirror of it is not
    /// confirmed. A mirror that runs late goes on by itself.
    async fn mirror_within_deadline(
        self: &Arc<Self>,
        view: &Arc<SnapshotView>,
        tool: &ExposedTool,
        args: JsValue,
        result: &mut CallResult,
        native: Option<JsValue>,
    ) {
        let (inner, view, tool, copy) = (
            Arc::clone(self),
            Arc::clone(view),
            tool.clone(),
            result.clone(),
        );
        let mirror = tokio::spawn(async move {
            match view.spec_for(&tool.server_slug) {
                Some(spec) => {
                    inner
                        .mirror_jira(&view, spec, &tool.tool_name, &args, &copy, native)
                        .await
                }
                None => Ok(()),
            }
        });
        if !matches!(
            tokio::time::timeout(JIRA_MIRROR_TIMEOUT, mirror).await,
            Ok(Ok(Ok(())))
        ) {
            result.content.push(text_block(
                "Jira succeeded; the local task update is unconfirmed. Never repeat the Jira change: the hub retries saved deliveries, even after restarts. Check memory_list_tasks and the project key; if the result has no issues, sync via memory_sync_tasks.",
            ));
        }
    }
}

struct GatewayTools(Arc<Inner>);

impl Tools for GatewayTools {
    fn list(&self) -> HandlerFuture {
        let inner = Arc::clone(&self.0);
        Box::pin(async move { Ok::<_, RpcError>(inner.list_tools().await) })
    }

    fn call(&self, params: JsValue) -> HandlerFuture {
        let inner = Arc::clone(&self.0);
        Box::pin(async move { Ok::<_, RpcError>(inner.call_tool(params).await) })
    }
}

/// The policy poll and the outbox, on one timer. At rest it costs a `stat` of the snapshot and
/// one of the outbox folder.
async fn tick(inner: Arc<Inner>) {
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // When the earliest queued delivery is due.
    let mut due: Option<u64> = None;
    loop {
        let changed = tokio::select! {
            _ = interval.tick() => {
                inner.store.reload();
                false
            }
            () = inner.policy_changed.notified() => true,
        };
        if changed && let Some(server) = inner.server.get() {
            // Only a hint: some clients never reload, and the denial at call time covers them.
            let _ = server.tool_list_changed().await;
        }
        let Some(outbox) = &inner.options.outbox else {
            continue;
        };
        let folder_changed = outbox.changed();
        if !(changed || folder_changed || due.is_some_and(|at| at <= now_ms())) {
            continue;
        }
        // A new policy may make a deferred delivery possible before its backstop.
        if changed {
            inner.refresh_policy().await;
            outbox.flush(|| inner.store.current(), &inner.pool).await;
        } else {
            inner.flush_memory().await;
        }
        due = outbox.next_available();
    }
}

impl GatewayServer {
    /// Fails when `store` holds the policy of another agent.
    pub fn new(
        agent_instance_id: &str,
        store: Arc<PolicyStore>,
        pool: Arc<ConnectionPool>,
        options: GatewayOptions,
    ) -> Result<Self, StartError> {
        if store.agent_instance_id() != agent_instance_id {
            return Err(StartError(
                "el store de politica es de otro agent_instance".to_owned(),
            ));
        }
        let session_id = uuid().map_err(|error| StartError(error.to_string()))?;
        Ok(Self {
            inner: Arc::new(Inner {
                agent: agent_instance_id.to_owned(),
                store,
                pool,
                options,
                session_id,
                server: OnceLock::new(),
                work_folder: OnceCell::new(),
                memory_sessions: Mutex::default(),
                memory_used: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                policy_changed: Notify::new(),
            }),
            ticker: Mutex::default(),
        })
    }

    /// Starts serving on `channels`. Must be called inside a tokio runtime.
    pub fn connect(&self, channels: Channels) {
        let suffix = self
            .inner
            .env("AGENTHUB_TUI_KEY")
            .filter(|_| self.inner.env("AGENTHUB_TUI_AGENT").as_deref() == Some(&self.inner.agent))
            .map(|key| format!(" session_key={key}; always use it in memory_chat_*."))
            .unwrap_or_default();
        let info = ServerInfo {
            name: SERVER_NAME.to_owned(),
            version: SERVER_VERSION.to_owned(),
            instructions: Some(format!("{INSTRUCTIONS}{suffix}")),
            announces_changes: true,
        };
        let tools = Arc::new(GatewayTools(Arc::clone(&self.inner)));
        let server = Server::start(channels, info, tools);
        if self.inner.server.set(server).is_err() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        self.inner.store.subscribe(Box::new(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.policy_changed.notify_one();
            }
        }));
        *lock(&self.ticker) = Some(tokio::spawn(tick(Arc::clone(&self.inner))));
    }

    /// Resolves when the client closes the session.
    pub async fn closed(&self) {
        if let Some(server) = self.inner.server.get() {
            server.closed().await;
        }
    }

    /// One drain for the core; it leaves no timer behind.
    pub async fn drain_memory_once(&self) {
        if !self.inner.closed.load(Ordering::Relaxed) {
            self.inner.flush_memory().await;
        }
    }

    /// Ends the notes of the session, delivering for at most `SESSION_END_TIMEOUT`, and closes.
    pub async fn close(&self) {
        if self.inner.closed.swap(true, Ordering::Relaxed) {
            return;
        }
        let ticker = lock(&self.ticker).take();
        if let Some(ticker) = ticker {
            ticker.abort();
            // Its locks on the outbox are released once it is gone.
            let _ = ticker.await;
        }
        if self.inner.memory_used.swap(false, Ordering::Relaxed) {
            self.inner.end_memory_session().await;
        }
        if let Some(server) = self.inner.server.get() {
            server.close();
        }
    }
}
