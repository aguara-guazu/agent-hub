//! Telemetry authenticated by the machine, independent of any conversation
//! (`usage-quota-installed.ts`).

use std::path::Path;
use std::time::Duration;

use hub_js::JsValue;
use url::Url;

use super::adapters::{claude_control_quotas, quota_provider};
use super::claude::read_claude_usage;
use super::http::{HttpQuota, Origins};
use super::{
    Broker, QuotaError, collect_protocol_quota, now_millis, quota_profile_key, quota_profile_ref,
    with_quota_lease,
};
use crate::chat::protocol::{ChatProtocol, Format, Launch, chat_executable};
use crate::chat::wire::{grants, is_local, post};
use crate::js::{field, object, set, text};
use crate::state::DaemonState;

const SEND_TIMEOUT: Duration = Duration::from_secs(10);

pub struct InstalledQuotaClient {
    state: DaemonState,
    pub agent_id: String,
}

impl InstalledQuotaClient {
    pub fn new(state: &DaemonState, agent_id: &str) -> Self {
        Self {
            state: DaemonState::new(state.root()),
            agent_id: agent_id.into(),
        }
    }

    async fn send(&self, payload: JsValue) -> Result<JsValue, QuotaError> {
        let failure = |reason: &str| QuotaError(reason.into());
        if !self.usage_enabled() {
            return Err(failure("usage_disabled"));
        }
        let credentials = self
            .state
            .load_credentials()
            .ok_or_else(|| failure("usage_not_enrolled"))?;
        let url =
            Url::parse(&credentials.control_plane_url)?.join("/api/memory/usage/installed")?;
        if !is_local(&url) {
            return Err(failure("usage_requires_local_hub"));
        }
        let mut body = object([("agent_id", text(&self.agent_id))]);
        if let JsValue::Object(entries) = payload {
            for (key, value) in entries {
                set(&mut body, &key.to_string_lossy(), value);
            }
        }
        let client = hub_mcp::network::loopback_client()?;
        match post(&client, &url, &credentials.token, &body, SEND_TIMEOUT).await {
            Some((200..=299, Some(answer))) => Ok(answer),
            Some((status, _)) => Err(QuotaError(format!("usage_http_{status}"))),
            None => Err(failure("usage_unreachable")),
        }
    }
}

impl Broker for InstalledQuotaClient {
    fn usage_enabled(&self) -> bool {
        grants(
            self.state.load_snapshot(&self.agent_id).as_ref(),
            "usage_status",
        )
    }

    async fn bind(
        &self,
        provider: &str,
        account_ref: Option<&str>,
        sample_started_at: &str,
        profile_ref: Option<&str>,
    ) -> Result<JsValue, QuotaError> {
        let mut payload = object([("action", text("bind")), ("provider", text(provider))]);
        if let Some(account) = account_ref {
            set(&mut payload, "account_ref", text(account));
        }
        if let Some(profile) = profile_ref {
            set(&mut payload, "profile_ref", text(profile));
        }
        set(&mut payload, "sample_started_at", text(sample_started_at));
        let answer = self.send(payload).await?;
        Ok(answer.get("binding").cloned().unwrap_or(JsValue::Null))
    }

    async fn report(&self, binding: &JsValue, observation: JsValue) -> Result<(), QuotaError> {
        let payload = object([
            ("action", text("observe")),
            ("binding", binding.clone()),
            ("observation", observation),
        ]);
        self.send(payload).await.map(|_| ())
    }
}

/// What a probe of the default profile of one client takes from its surroundings.
pub struct Probe<'a> {
    pub home: &'a Path,
    pub env: &'a (dyn Fn(&str) -> Option<String> + Send + Sync),
    /// Runs the scripts of the npm installs.
    pub runtime: &'a Path,
    pub origins: &'a Origins,
}

impl Probe<'_> {
    fn search_path(&self) -> String {
        let mut directories = vec![(self.env)("PATH").unwrap_or_default()];
        directories.push(self.home.join(".local/bin").to_string_lossy().into_owned());
        if !cfg!(windows) {
            directories.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
        }
        directories.retain(|directory| !directory.is_empty());
        directories.join(if cfg!(windows) { ";" } else { ":" })
    }

    /// Refreshes the quota of the default profile, before any team has been launched.
    pub async fn collect(&self, state: &DaemonState, agent_id: &str) -> Result<(), QuotaError> {
        let snapshot = state.load_snapshot(agent_id);
        let cli = snapshot
            .as_ref()
            .map(|snapshot| field(snapshot, "cli_kind"))
            .unwrap_or_default();
        let cli = cli.as_str();
        if !["codex_cli", "claude_code", "kiro", "gemini_cli", "opencode"].contains(&cli) {
            return Ok(());
        }
        let broker = InstalledQuotaClient::new(state, agent_id);
        if !broker.usage_enabled() {
            return Ok(());
        }
        let home = Some(self.home);
        if cli == "gemini_cli" || cli == "opencode" {
            let key = quota_profile_key(cli, cli, self.env, home);
            with_quota_lease(state.root(), &key, || async {
                let sample = async {
                    let started = hub_contracts::core::now_iso();
                    let source = HttpQuota {
                        home: self.home,
                        env: self.env,
                        origins: self.origins,
                    };
                    let observations = source.read(cli).await;
                    if !broker.usage_enabled() {
                        return Ok(());
                    }
                    let profile = quota_profile_ref(cli, cli, self.env, home);
                    let binding = broker
                        .bind(quota_provider(cli), None, &started, Some(&profile))
                        .await?;
                    for observation in observations {
                        broker.report(&binding, observation).await?;
                    }
                    Ok(())
                };
                within(Duration::from_secs(20), sample).await
            })
            .await?;
            return Ok(());
        }
        let search = self.search_path();
        let name = match cli {
            "codex_cli" => "codex",
            "kiro" => "kiro-cli",
            _ => "claude",
        };
        let executable = chat_executable(name, &search, self.runtime, cfg!(windows));
        let mut env = vec![("PATH".to_owned(), search)];
        if !executable.prefix.is_empty() {
            env.push(("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned()));
        }
        let lookup = |wanted: &str| {
            env.iter()
                .find(|(name, _)| name == wanted)
                .map(|(_, value)| value.clone())
                .or_else(|| (self.env)(wanted))
        };
        let key = quota_profile_key(cli, &executable.command, &lookup, home);
        with_quota_lease(state.root(), &key, || async {
            if !broker.usage_enabled() {
                return Ok(());
            }
            let profile = quota_profile_ref(cli, &executable.command, &lookup, home);
            if cli == "claude_code" {
                let sample = async {
                    let started = hub_contracts::core::now_iso();
                    let limit = Duration::from_secs(20);
                    let raw = read_claude_usage(&executable, self.home, &env, limit).await?;
                    let binding = broker
                        .bind("anthropic", None, &started, Some(&profile))
                        .await?;
                    for observation in claude_control_quotas(&raw, now_millis()) {
                        broker.report(&binding, observation).await?;
                    }
                    Ok(())
                };
                return sample.await;
            }
            let (format, extra): (Format, &[&str]) = if cli == "kiro" {
                (Format::Acp, &["acp", "--agent-engine=v3"])
            } else {
                (Format::Codex, &["app-server"])
            };
            let mut args = executable.prefix.clone();
            args.extend(extra.iter().map(|arg| (*arg).to_owned()));
            let launch = Launch {
                command: &executable.command,
                args: &args,
                cwd: self.home,
                env: &env,
            };
            let mut protocol =
                ChatProtocol::spawn(format, &launch).map_err(|error| QuotaError(error.0))?;
            let sample = collect_protocol_quota(&mut protocol, cli, &broker, Some(&profile));
            let outcome = within(Duration::from_secs(35), sample).await;
            protocol.close().await;
            outcome
        })
        .await?;
        Ok(())
    }
}

pub(crate) async fn within(
    limit: Duration,
    sample: impl std::future::Future<Output = Result<(), QuotaError>>,
) -> Result<(), QuotaError> {
    tokio::time::timeout(limit, sample)
        .await
        .unwrap_or_else(|_| Err(QuotaError("native_usage_timeout".into())))
}
