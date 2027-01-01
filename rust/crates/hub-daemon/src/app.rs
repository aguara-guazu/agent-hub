//! One pass of the daemon: enrolls the machine, brings the snapshots, writes the files
//! of each client and reports back. A hub that does not answer leaves the pass on the disk
//! copies, which never open what was closed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hub_contracts::core::{build_exposed_name, now_iso, slugify_segment};
use hub_gateway::headless::{HeadlessOptions, build_headless_gateway};
use hub_js::JsValue;

use crate::Error;
use crate::SCRIPT_RUNTIME;
use crate::adapters::{
    Action, Applied, DriftItem, Endpoint, FileChange, account_cache_stamp, apply_changes,
    belongs_to, cleanup, plan, plan_memory_hooks, plan_usage_statusline, read_account_skills,
    sweep_stale_temporaries,
};
use crate::config::{DaemonConfig, GatewayLaunch, System, gateway_launch};
use crate::detection::{Clients, detect_clis};
use crate::external_skills::{
    ExternalScan, scan_digest, scan_external_skills, watch_external_skills,
};
use crate::js::{field, object, text};
use crate::naming::final_name_for;
use crate::quota::http::Origins;
use crate::quota::installed::Probe;
use crate::state::{Credentials, DaemonState, ManagedFiles, port_is_free};
use crate::sync::{
    ControlPlaneError, ExternalSkillsOutcome, Report, SnapshotSync, Source, SyncClient,
    SyncOutcome, desktop_session, enroll_machine, enroll_with_session,
};
use crate::unmanaged::read_unmanaged;

/// How often the library is read again without a change being announced.
const EXTERNAL_RESCAN: Duration = Duration::from_secs(60);
/// How often the account cache of Claude Desktop is read again without a visible change.
const ACCOUNT_RECHECK_SECONDS: u64 = 5 * 60;
/// The only client that gets skills through a tool and keeps a cache of its account.
const DESKTOP_KIND: &str = "claude_desktop";
const DAEMON_VERSION: &str = "0.2.0";

impl From<ControlPlaneError> for Error {
    fn from(error: ControlPlaneError) -> Self {
        Self(error.message)
    }
}

fn io(error: std::io::Error) -> Error {
    Error(error.to_string())
}

/// `os.platform()` of Node.
fn os_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// Reads one variable of the environment.
pub type Environment = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// What the daemon needs from the process it runs in.
pub struct Surroundings {
    pub env: Environment,
    /// Home of the user of the process, which may differ from the one being written.
    pub home: PathBuf,
    /// This binary, told to the clients when there is no stable launcher.
    pub executable: PathBuf,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Agent {
    pub id: String,
    pub cli_kind: String,
    pub enabled: bool,
    pub raw: JsValue,
}

impl Agent {
    fn from_value(raw: &JsValue) -> Self {
        Self {
            id: field(raw, "id"),
            cli_kind: field(raw, "cli_kind"),
            enabled: raw.get("enabled") != Some(&JsValue::Bool(false)),
            raw: raw.clone(),
        }
    }
}

#[derive(Debug)]
pub struct Enrolled {
    pub machine_id: String,
    pub hostname: String,
    pub user_email: String,
    pub credentials_path: PathBuf,
    pub detected: Clients,
    pub registered: Vec<Agent>,
    pub register_error: String,
}

#[derive(Debug)]
pub struct Pass {
    pub agent: Agent,
    pub outcome: SyncOutcome,
    pub snapshot_hash: String,
    pub port: u16,
    pub changes: Vec<FileChange>,
    pub drift: Vec<DriftItem>,
    pub applied: Option<Applied>,
    pub skipped: String,
}

#[derive(Debug, Default)]
pub struct SyncReport {
    pub agents: Vec<Pass>,
    pub bootstrap_error: String,
    /// What changed in the catalog; `None` when there was nothing new to report.
    pub external_skills: Option<ExternalSkillsOutcome>,
    pub external_scan: Option<ExternalScan>,
    pub external_error: String,
    /// What was removed for the disconnected clients; `None` when the pass does not clean.
    pub cleanup: Option<Applied>,
}

struct External {
    dirty: bool,
    scanned: Option<Instant>,
    digest: String,
}

impl Default for External {
    fn default() -> Self {
        Self {
            dirty: true,
            scanned: None,
            digest: String::new(),
        }
    }
}

pub struct DaemonApp {
    pub config: DaemonConfig,
    pub state: Arc<DaemonState>,
    surroundings: Surroundings,
    max_attempts: u32,
    external: Mutex<External>,
    accounts: Mutex<HashMap<String, (String, Option<JsValue>)>>,
    /// Agents whose pending memory is being delivered.
    deliveries: Arc<Mutex<HashSet<String>>>,
    /// Where the quota probes of the clients that publish it over HTTP go.
    pub quota_origins: Origins,
}

fn running(deliveries: &Mutex<HashSet<String>>) -> MutexGuard<'_, HashSet<String>> {
    deliveries.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A tool name without the prefix a client adds to it.
pub fn normalize_tool_name(raw: &str) -> &str {
    let name = raw.trim();
    ["mcp__hub__", "mcp_hub_", "hub___", "hub__", "hub_"]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .unwrap_or(name)
}

/// The text `agenthub plan` shows for a change.
pub fn diff_for(change: &FileChange) -> String {
    let path = change.path.display();
    match &change.action {
        Action::Delete => format!("- borrar {path}"),
        Action::Symlink(target) => format!("+ enlazar {path} -> {}", target.display()),
        Action::Adopt => format!("= adoptar {path} ({})", change.summary),
        Action::Write(edit) => {
            let region = &change.region;
            let current = std::fs::read_to_string(&change.path).ok();
            let content = edit
                .render(&change.path, region, current.as_deref())
                .unwrap_or_default();
            let lines: Vec<&str> = content.split('\n').collect();
            let mut shown: Vec<String> = lines
                .iter()
                .take(20)
                .map(|line| format!("+ {line}"))
                .collect();
            if lines.len() > 20 {
                shown.push(format!("+ … ({} líneas más)", lines.len() - 20));
            }
            shown.join("\n")
        }
    }
}

fn exposed_name_of(slug: &str) -> String {
    match slug.split_once('/') {
        Some((server, tool)) if !server.is_empty() && !tool.is_empty() => {
            build_exposed_name(server, tool)
        }
        _ => slugify_segment(slug),
    }
}

fn list<'a>(record: &'a JsValue, key: &str) -> &'a [JsValue] {
    match record.get(key) {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

/// The agents of a bootstrap. An answer without the list, or with an agent that cannot be told
/// apart, is not one that disconnects them.
fn agents_of(boot: &JsValue) -> Result<Vec<JsValue>, Error> {
    let identified = |agent: &JsValue| {
        ["id", "cli_kind"]
            .iter()
            .all(|key| !field(agent, key).is_empty())
    };
    match boot.get("agents") {
        Some(JsValue::Array(items)) if items.iter().all(identified) => Ok(items.clone()),
        _ => Err(Error(
            "el control plane devolvió una respuesta sin la lista de agentes".into(),
        )),
    }
}

fn module_on(modules: &JsValue, name: &str) -> bool {
    modules.get(name) != Some(&JsValue::Bool(false))
}

fn registration(clients: &[crate::adapters::Detection]) -> Vec<JsValue> {
    clients
        .iter()
        .map(|client| {
            object([
                ("cli_kind", text(&client.cli_kind)),
                ("cli_version", text("")),
                ("config_path", text(&client.config_path.to_string_lossy())),
            ])
        })
        .collect()
}

impl DaemonApp {
    pub fn new(config: DaemonConfig, surroundings: Surroundings, max_attempts: u32) -> Self {
        Self {
            state: Arc::new(DaemonState::new(&config.state_dir)),
            config,
            surroundings,
            max_attempts,
            external: Mutex::default(),
            accounts: Mutex::default(),
            deliveries: Arc::default(),
            quota_origins: Origins::default(),
        }
    }

    fn with_system<T>(&self, work: impl FnOnce(&System<'_>) -> T) -> T {
        let env = |name: &str| (self.surroundings.env)(name);
        work(&System {
            env: &env,
            home: self.surroundings.home.clone(),
        })
    }

    pub fn detect_clis(&self) -> Clients {
        self.with_system(|system| detect_clis(system, &self.config.home))
    }

    fn client_for(&self, credentials: &Credentials) -> Result<SyncClient, Error> {
        let mut client = SyncClient::new(&self.config.api_base()?, credentials.token.clone())?;
        client.timeout = self.config.request_timeout;
        client.max_attempts = self.max_attempts;
        Ok(client)
    }

    pub fn cached_agents(&self) -> Vec<Agent> {
        self.state
            .load_agents()
            .iter()
            .map(Agent::from_value)
            .collect()
    }

    fn port_of(&self, agent_id: &str) -> Result<u16, Error> {
        let host = &self.config.gateway_host;
        let free = |port: i64| u16::try_from(port).is_ok_and(|port| port_is_free(port, host));
        let port = self
            .state
            .port_for(agent_id, self.config.gateway_base_port, free)?;
        u16::try_from(port).map_err(|_| Error(format!("puerto fuera de rango: {port}")))
    }

    fn launch(&self, agent_id: &str) -> GatewayLaunch {
        let env = |name: &str| (self.surroundings.env)(name);
        let launch = gateway_launch(&env, &self.surroundings.executable);
        self.config.gateway_args(launch, agent_id)
    }

    /// How an agent reaches the gateway, in one line.
    pub fn gateway_pointer(&self, agent_id: &str) -> Result<String, Error> {
        if !self.config.stdio_gateway() {
            return Ok(self.config.gateway_url(self.port_of(agent_id)?));
        }
        let launch = self.launch(agent_id);
        let prefix: String = launch
            .env
            .iter()
            .map(|(name, value)| format!("{name}={value} "))
            .collect();
        Ok(format!(
            "{prefix}{} {}",
            launch.command,
            launch.args.join(" ")
        ))
    }

    /// The pointer to the gateway that goes down to the file of each client.
    pub fn endpoint_for(&self, agent_id: &str) -> Result<Endpoint, Error> {
        if self.config.stdio_gateway() {
            let launch = self.launch(agent_id);
            return Ok(Endpoint {
                command: launch.command,
                args: launch.args,
                env: launch.env,
                ..Endpoint::default()
            });
        }
        let url = self.config.gateway_url(self.port_of(agent_id)?);
        let token = self.state.gateway_token(agent_id).map_err(io)?;
        Ok(Endpoint {
            transport: "http".into(),
            url,
            headers: vec![("Authorization".into(), format!("Bearer {token}"))],
            ..Endpoint::default()
        })
    }

    fn credentials(&self, token: String, machine_id: String, user_email: String) -> Credentials {
        Credentials {
            control_plane_url: self.config.control_plane_url.clone(),
            machine_id,
            user_email,
            token,
        }
    }

    /// Saves the credentials and registers the clients found. A registration that fails is
    /// reported in the result: the machine is enrolled either way.
    async fn finish_enrollment(
        &self,
        credentials: Credentials,
        hostname: &str,
    ) -> Result<Enrolled, Error> {
        self.state.save_credentials(&credentials).map_err(io)?;
        let detected = self.detect_clis();
        let mut registered = Vec::new();
        let mut register_error = String::new();
        if !detected.found.is_empty() {
            let agents = registration(&detected.found);
            let outcome = match self.client_for(&credentials) {
                Ok(client) => client
                    .register_agents(&credentials.machine_id, &agents)
                    .await
                    .map_err(Error::from),
                Err(error) => Err(error),
            };
            match outcome {
                Ok(roster) => {
                    registered = roster.iter().map(Agent::from_value).collect();
                    self.state.save_agents(&roster).map_err(io)?;
                }
                Err(error) => register_error = error.0,
            }
        }
        Ok(Enrolled {
            machine_id: credentials.machine_id,
            hostname: hostname.to_owned(),
            user_email: credentials.user_email,
            credentials_path: self.state.credentials_path(),
            detected,
            registered,
            register_error,
        })
    }

    pub async fn enroll(
        &self,
        email: &str,
        password: &str,
        hostname: &str,
    ) -> Result<Enrolled, Error> {
        let api = self.config.api_base()?;
        let enrollment =
            enroll_machine(&api, email, password, hostname, os_name(), DAEMON_VERSION).await?;
        let user = field(&enrollment.machine, "user_email");
        let user = if user.is_empty() {
            email.to_owned()
        } else {
            user
        };
        let machine = field(&enrollment.machine, "id");
        let credentials = self.credentials(enrollment.token, machine, user);
        self.finish_enrollment(credentials, hostname).await
    }

    /// Self enrollment of the desktop app. The bootstrap secret is never stored.
    pub async fn enroll_local(
        &self,
        bootstrap_token: &str,
        hostname: &str,
    ) -> Result<Enrolled, Error> {
        let api = self.config.api_base()?;
        let (access, user) = desktop_session(&api, bootstrap_token).await?;
        let enrollment =
            enroll_with_session(&api, &access, hostname, os_name(), DAEMON_VERSION).await?;
        let mut email = field(&enrollment.machine, "user_email");
        if email.is_empty() {
            email = field(&user, "email");
        }
        let machine = field(&enrollment.machine, "id");
        let credentials = self.credentials(enrollment.token, machine, email);
        self.finish_enrollment(credentials, hostname).await
    }

    /// Enrollment with the opaque token the console shows once.
    pub async fn enroll_with_token(&self, token: &str, hostname: &str) -> Result<Enrolled, Error> {
        let provisional = self.credentials(token.to_owned(), String::new(), String::new());
        let bootstrap = self.client_for(&provisional)?.bootstrap().await?;
        let machine = field(&bootstrap, "machine_id");
        let email = field(&bootstrap, "user_email");
        if machine.is_empty() || email.is_empty() {
            return Err(Error("el token no identifica una máquina".into()));
        }
        let credentials = self.credentials(token.to_owned(), machine, email);
        self.finish_enrollment(credentials, hostname).await
    }

    /// Asks the hub who the agents are and declares the clients that appeared since.
    async fn refresh_roster(
        &self,
        client: &SyncClient,
        machine_id: &str,
        modules: &mut JsValue,
        roster: &mut Vec<JsValue>,
    ) -> Result<(), Error> {
        let boot = client.bootstrap().await?;
        let agents = agents_of(&boot)?;
        *modules = boot.get("modules").cloned().unwrap_or(JsValue::Null);
        *roster = agents;
        self.state.save_agents(roster).map_err(io)?;
        if !module_on(modules, "agents") {
            return Ok(());
        }
        let known: Vec<String> = roster
            .iter()
            .map(|agent| field(agent, "cli_kind"))
            .collect();
        let mut added = self.detect_clis().found;
        added.retain(|found| !known.contains(&found.cli_kind));
        if added.is_empty() {
            return Ok(());
        }
        client
            .register_agents(machine_id, &registration(&added))
            .await?;
        let refreshed = client.bootstrap().await?;
        *roster = agents_of(&refreshed)?;
        self.state.save_agents(roster).map_err(io)?;
        Ok(())
    }

    /// One pass: brings the snapshots, plans and, with `apply`, writes.
    pub async fn sync_once(&self, apply: bool, wait: i64) -> Result<SyncReport, Error> {
        let credentials = self.state.load_credentials();
        let client = match &credentials {
            Some(credentials) => Some(Arc::new(self.client_for(credentials)?)),
            None => None,
        };
        let mut report = SyncReport::default();
        let mut modules = JsValue::Null;
        let mut roster = self.state.load_agents();

        if let (Some(credentials), Some(client)) = (&credentials, &client) {
            let refreshed = self
                .refresh_roster(client, &credentials.machine_id, &mut modules, &mut roster)
                .await;
            if let Err(error) = refreshed {
                report.bootstrap_error = error.0;
            }
        }

        if let Some(client) = &client
            && report.bootstrap_error.is_empty()
            && module_on(&modules, "skills")
        {
            match self.sync_external_skills(client).await {
                Ok((scan, outcome)) => {
                    report.external_scan = scan;
                    report.external_skills = outcome;
                }
                Err(error) => report.external_error = error.0,
            }
        }

        // One agent waiting for a change must not delay the turn off of another.
        let sync = client.as_ref().map(|client| {
            let mut sync = SnapshotSync::new(client.clone(), self.state.clone());
            sync.poll_seconds = self.config.poll_seconds;
            Arc::new(sync)
        });
        let agents: Vec<Agent> = roster.iter().map(Agent::from_value).collect();
        // Only a roster the hub just answered says who is disconnected.
        if apply && client.is_some() && report.bootstrap_error.is_empty() {
            report.cleanup = Some(self.clean(&agents)?);
        }
        let fetches: Vec<_> = agents
            .iter()
            .map(|agent| {
                let sync = sync.clone();
                let id = agent.id.clone();
                tokio::spawn(async move {
                    match sync {
                        Some(sync) => Some(sync.refresh(&id, Some(wait)).await),
                        None => None,
                    }
                })
            })
            .collect();
        let mut outcomes = Vec::new();
        for fetch in fetches {
            let outcome = fetch.await.map_err(|error| Error(error.to_string()))?;
            outcomes.push(outcome.transpose()?);
        }
        for (agent, outcome) in agents.into_iter().zip(outcomes) {
            let outcome = outcome.unwrap_or_else(|| {
                let snapshot = self.state.load_snapshot(&agent.id);
                SyncOutcome {
                    agent_id: agent.id.clone(),
                    source: match snapshot {
                        Some(_) => Source::Disk,
                        None => Source::Missing,
                    },
                    snapshot,
                    error: "sin credenciales".into(),
                }
            });
            let pass = if agent.enabled {
                self.process(agent, outcome, apply, client.as_deref())
                    .await?
            } else {
                let cleaned = report.cleanup.as_ref();
                self.disconnected(agent, outcome, cleaned, client.as_deref())
                    .await?
            };
            report.agents.push(pass);
        }
        Ok(report)
    }

    /// Reads the library when a change was announced or the interval passed, and sends it only
    /// when it differs from the last one the hub took.
    pub async fn sync_external_skills(
        &self,
        client: &SyncClient,
    ) -> Result<(Option<ExternalScan>, Option<ExternalSkillsOutcome>), Error> {
        let external = || self.external.lock().unwrap_or_else(PoisonError::into_inner);
        {
            let mut state = external();
            let recent = state
                .scanned
                .is_some_and(|at| at.elapsed() < EXTERNAL_RESCAN);
            if !state.dirty && recent {
                return Ok((None, None));
            }
            state.dirty = false;
            state.scanned = Some(Instant::now());
        }
        let scan = scan_external_skills(&self.config.home).map_err(io)?;
        let digest = scan_digest(&scan);
        if digest == external().digest {
            return Ok((Some(scan), None));
        }
        let skills: Vec<JsValue> = scan.skills.iter().map(|skill| skill.to_value()).collect();
        match client.put_external_skills(&skills).await {
            Ok(outcome) => {
                external().digest = digest;
                Ok((Some(scan), Some(outcome)))
            }
            Err(error) => {
                external().dirty = true;
                Err(error.into())
            }
        }
    }

    /// Brings forward the next read of the library.
    pub fn external_skills_changed(&self) {
        self.external
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dirty = true;
    }

    /// Keeps the next read of the library up to date with its changes, until `stop` is true.
    /// `on_change` is called once per change seen.
    pub async fn watch_library(
        &self,
        stop: &tokio::sync::watch::Receiver<bool>,
        on_change: impl Fn(),
    ) {
        watch_external_skills(&self.config.home, stop, || {
            self.external_skills_changed();
            on_change();
        })
        .await;
    }

    /// State of the skills of the snapshot in the account of Claude Desktop.
    fn account_skills_for(&self, agent: &Agent, snapshot: &JsValue, hash: &str) -> Option<JsValue> {
        if agent.cli_kind != DESKTOP_KIND {
            return None;
        }
        let home = &self.config.home;
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        self.with_system(|system| {
            let stamp = format!(
                "{hash}|{}|{}",
                account_cache_stamp(system, home),
                seconds / ACCOUNT_RECHECK_SECONDS
            );
            let mut accounts = self.accounts.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((known, report)) = accounts.get(&agent.id)
                && *known == stamp
            {
                return report.clone();
            }
            let report = read_account_skills(system, snapshot, home, &now_iso());
            accounts.insert(agent.id.clone(), (stamp, report.clone()));
            report
        })
    }

    /// Delivers the memory the gateway of an agent left pending, one delivery per agent.
    fn deliver_memory(&self, agent_id: &str) {
        let deliveries = self.deliveries.clone();
        if !running(&deliveries).insert(agent_id.to_owned()) {
            return;
        }
        let options = HeadlessOptions {
            agent_instance_id: agent_id.to_owned(),
            snapshot_path: self.state.snapshot_path(agent_id),
            control_plane_url: None,
            token: None,
            oauth_dir: Some(self.config.state_dir.join("oauth")),
        };
        let agent_id = agent_id.to_owned();
        tokio::spawn(async move {
            if let Ok((gateway, pool)) = build_headless_gateway(options).await {
                gateway.drain_memory_once().await;
                pool.close().await;
            }
            running(&deliveries).remove(&agent_id);
        });
    }

    /// Refreshes the account quota of the client without holding the pass.
    fn collect_quota(&self, agent_id: &str) {
        let state = self.state.clone();
        let agent_id = agent_id.to_owned();
        let env = self.surroundings.env.clone();
        let home = self.config.home.clone();
        let runtime = PathBuf::from(SCRIPT_RUNTIME);
        let origins = self.quota_origins.clone();
        tokio::spawn(async move {
            let probe = Probe {
                home: &home,
                env: &*env,
                runtime: &runtime,
                origins: &origins,
            };
            let _ = probe.collect(&state, &agent_id).await;
        });
    }

    async fn process(
        &self,
        agent: Agent,
        outcome: SyncOutcome,
        apply: bool,
        client: Option<&SyncClient>,
    ) -> Result<Pass, Error> {
        let stdio = self.config.stdio_gateway();
        let port = if stdio { 0 } else { self.port_of(&agent.id)? };
        let snapshot_hash = outcome
            .snapshot
            .as_ref()
            .map(|snapshot| field(snapshot, "snapshot_hash"))
            .unwrap_or_default();
        let mut pass = Pass {
            snapshot_hash,
            port,
            changes: Vec::new(),
            drift: Vec::new(),
            applied: None,
            skipped: String::new(),
            agent,
            outcome,
        };
        let Some(snapshot) = pass.outcome.snapshot.clone() else {
            pass.skipped = "sin snapshot local todavía".into();
            return Ok(pass);
        };
        let endpoint = self.endpoint_for(&pass.agent.id)?;
        let mut shared = Vec::new();
        if pass.agent.cli_kind == "antigravity" && stdio {
            for other in self.cached_agents() {
                if other.cli_kind == "gemini_cli" && other.id != pass.agent.id {
                    shared.push(self.endpoint_for(&other.id)?);
                }
            }
        }
        let home = &self.config.home;
        let kind = pass.agent.cli_kind.clone();
        let windows = cfg!(windows);
        let client_plan =
            self.with_system(|system| plan(system, &kind, &snapshot, &endpoint, home, &shared));
        let hooks = || {
            self.with_system(|system| {
                plan_memory_hooks(system, &snapshot, &endpoint, home, windows)
            })
        };
        let usage = || plan_usage_statusline(&snapshot, &endpoint, home, windows);

        if !apply {
            for planned in [client_plan, hooks(), usage()] {
                pass.changes.extend(planned.changes);
                pass.drift.extend(planned.drift);
            }
            return Ok(pass);
        }

        let mut applied = apply_changes(&client_plan.changes).map_err(io)?;
        pass.changes = client_plan.changes;
        pass.drift = client_plan.drift;
        // Hooks and the status line live in files the step before may have written.
        for step in 0..2 {
            let planned = if step == 0 { hooks() } else { usage() };
            applied.extend(apply_changes(&planned.changes).map_err(io)?);
            pass.changes.extend(planned.changes);
            pass.drift.extend(planned.drift);
        }
        self.collect_quota(&pass.agent.id);
        self.deliver_memory(&pass.agent.id);
        self.record(&pass.agent.id, &kind, &applied, &pass.drift)?;
        if let Some(client) = client {
            let drift: Vec<&DriftItem> = pass.drift.iter().chain(&applied.drift).collect();
            let account = self.account_skills_for(&pass.agent, &snapshot, &pass.snapshot_hash);
            self.report(client, &pass, &drift, account).await;
        }
        pass.applied = Some(applied);
        Ok(pass)
    }

    /// Removes what the hub wrote for the clients that no enabled agent drives.
    fn clean(&self, agents: &[Agent]) -> Result<Applied, Error> {
        let connected: Vec<&str> = agents
            .iter()
            .filter(|agent| agent.enabled)
            .map(|agent| agent.cli_kind.as_str())
            .collect();
        let home = &self.config.home;
        self.with_system(|system| cleanup(system, home, &connected, cfg!(windows)))
            .map_err(io)
    }

    /// Removes what a process that died left beside the files it was writing.
    pub fn sweep_temporaries(&self) {
        self.with_system(|system| sweep_stale_temporaries(system, &self.config.home));
    }

    /// Removes what the hub wrote for every client, as on an uninstall.
    pub fn clean_all(&self) -> Result<Applied, Error> {
        self.clean(&[])
    }

    /// The pass of a disabled agent: no adapter runs, and what the cleanup did to the files of its
    /// client is reported. `cleaned` is `None` when the pass does not write.
    async fn disconnected(
        &self,
        agent: Agent,
        outcome: SyncOutcome,
        cleaned: Option<&Applied>,
        client: Option<&SyncClient>,
    ) -> Result<Pass, Error> {
        let snapshot_hash = outcome
            .snapshot
            .as_ref()
            .map(|snapshot| field(snapshot, "snapshot_hash"))
            .unwrap_or_default();
        let mut pass = Pass {
            snapshot_hash,
            port: 0,
            changes: Vec::new(),
            drift: Vec::new(),
            applied: None,
            skipped: "desconectado".into(),
            agent,
            outcome,
        };
        let Some(cleaned) = cleaned else {
            return Ok(pass);
        };
        let home = &self.config.home;
        let kind = pass.agent.cli_kind.clone();
        let applied = self.with_system(|system| {
            let own = |path: &str| belongs_to(system, home, &kind, cfg!(windows), Path::new(path));
            Applied {
                removed: cleaned
                    .removed
                    .iter()
                    .filter(|path| own(path))
                    .cloned()
                    .collect(),
                written: cleaned
                    .written
                    .iter()
                    .filter(|path| own(path))
                    .cloned()
                    .collect(),
                drift: cleaned
                    .drift
                    .iter()
                    .filter(|item| own(&item.path))
                    .cloned()
                    .collect(),
                ..Applied::default()
            }
        });
        self.record(&pass.agent.id, &kind, &applied, &[])?;
        if let Some(client) = client {
            let drift: Vec<&DriftItem> = applied.drift.iter().collect();
            self.report(client, &pass, &drift, None).await;
        }
        pass.applied = Some(applied);
        Ok(pass)
    }

    fn record(
        &self,
        agent_id: &str,
        cli_kind: &str,
        applied: &Applied,
        planned: &[DriftItem],
    ) -> Result<(), Error> {
        self.state
            .record_managed(ManagedFiles {
                agent_id: agent_id.to_owned(),
                cli_kind: cli_kind.to_owned(),
                home: self.config.home.to_string_lossy().into_owned(),
                written: applied.written.clone(),
                removed: applied.removed.clone(),
                drift: planned
                    .iter()
                    .chain(&applied.drift)
                    .map(|item| format!("{} [{}]: {}", item.path, item.region, item.reason))
                    .collect(),
            })
            .map_err(io)
    }

    /// The report is informative: a failure is left for the next pass to send again.
    async fn report(
        &self,
        client: &SyncClient,
        pass: &Pass,
        drift: &[&DriftItem],
        account_skills: Option<JsValue>,
    ) {
        let detail: Vec<String> = drift
            .iter()
            .map(|item| format!("{}: {}", item.path, item.reason))
            .collect();
        let home = &self.config.home;
        let unmanaged = self
            .with_system(|system| read_unmanaged(system, &pass.agent.cli_kind, home, &now_iso()));
        let report = Report {
            drift_detected: Some(!drift.is_empty()),
            drift_detail: Some(detail.join("\n")),
            synced_hash: Some(if drift.is_empty() {
                pass.snapshot_hash.clone()
            } else {
                String::new()
            }),
            account_skills,
            unmanaged: Some(unmanaged),
            ..Report::default()
        };
        let _ = client.report(&pass.agent.id, report).await;
    }

    /// Why a tool is or is not available, agent by agent, from the local snapshots.
    pub fn explain_tool(&self, raw: &str) -> Vec<(Agent, String)> {
        let name = normalize_tool_name(raw);
        let mut found = Vec::new();
        for agent in self.cached_agents() {
            let Some(snapshot) = self.state.load_snapshot(&agent.id) else {
                continue;
            };
            let shown = final_name_for(&agent.cli_kind, name);
            let exposed = list(&snapshot, "servers")
                .iter()
                .flat_map(|server| list(server, "tools"))
                .any(|tool| field(tool, "exposed_name") == name);
            let denied = list(&snapshot, "denied")
                .iter()
                .filter(|item| field(item, "resource_type") == "mcp_tool")
                .any(|item| {
                    let exposed = exposed_name_of(&field(item, "slug"));
                    final_name_for(&agent.cli_kind, &exposed) == shown
                });
            if denied {
                let reason = "está apagada en el panel: el gateway deniega la llamada.";
                found.push((agent, format!("'{shown}' {reason}")));
            } else if exposed {
                let reason = "está disponible: el gateway la deja pasar al server de destino.";
                found.push((agent, format!("'{shown}' {reason}")));
            }
        }
        found
    }
}
