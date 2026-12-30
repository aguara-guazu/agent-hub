//! The quota of a connected conversation, refreshed while it lasts (`startQuotaCollector`). It
//! never prompts nor writes into the native terminal.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hub_js::JsValue;
use tokio::sync::{mpsc, watch};

use super::adapters::{kiro_rate_limit, quota_provider};
use super::installed::within;
use super::{
    QuotaError, collect_protocol_quota, now_millis, quota_probe_compatible_args, quota_profile_key,
    quota_profile_ref, with_quota_lease,
};
use crate::chat::client::{NativeChatClient, stopped};
use crate::chat::protocol::{ChatProtocol, Executable, Format, Launch};

const PERIOD: Duration = Duration::from_secs(60);
const PROBE_LIMIT: Duration = Duration::from_secs(25);
const RATE_LIMIT_PERIOD: i64 = 60_000;

/// A variable of the environment of the person.
pub type Lookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct SessionQuota {
    pub root: PathBuf,
    pub cli: String,
    pub executable: Executable,
    /// The arguments the person gave to the client.
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub lookup: Lookup,
    pub broker: Arc<NativeChatClient>,
    /// The protocol of the conversation; without one the probe starts its own.
    pub protocol: Option<Arc<ChatProtocol>>,
}

impl SessionQuota {
    async fn sample(&self) {
        let lookup = |name: &str| {
            self.env
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.clone())
                .or_else(|| (self.lookup)(name))
        };
        let (cli, command, cwd) = (
            self.cli.as_str(),
            self.executable.command.as_str(),
            Some(self.cwd.as_path()),
        );
        // Opaque on disk and independent of the agent, session and worktree.
        let key = quota_profile_key(cli, command, &lookup, cwd);
        let profile = quota_profile_ref(cli, command, &lookup, cwd);
        // The outcome is in the schedule of the lease.
        let _ = with_quota_lease(&self.root, &key, || async {
            if !self.broker.usage_enabled() {
                return Ok(());
            }
            if let Some(protocol) = &self.protocol {
                let probe = collect_protocol_quota(protocol, cli, &*self.broker, Some(&profile));
                return within(PROBE_LIMIT, probe).await;
            }
            // A transport limitation is not an account quota: nothing is read.
            if !quota_probe_compatible_args(cli, &self.args) {
                return Err(QuotaError("native_probe_unsupported".into()));
            }
            let (format, extra): (Format, &[&str]) = if cli == "codex_cli" {
                (Format::Codex, &["app-server"])
            } else {
                (Format::Acp, &["acp", "--agent-engine=v3"])
            };
            let mut args = self.executable.prefix.clone();
            args.extend(extra.iter().map(|arg| (*arg).to_owned()));
            let launch = Launch {
                command,
                args: &args,
                cwd: &self.cwd,
                env: &self.env,
            };
            let protocol =
                ChatProtocol::spawn(format, &launch).map_err(|failure| QuotaError(failure.0))?;
            let probe = collect_protocol_quota(&protocol, cli, &*self.broker, Some(&profile));
            let outcome = within(PROBE_LIMIT, probe).await;
            protocol.close().await;
            outcome
        })
        .await;
    }

    async fn rate_limited(&self) -> Result<(), QuotaError> {
        let lookup = |name: &str| (self.lookup)(name);
        let profile = quota_profile_ref(
            &self.cli,
            &self.executable.command,
            &lookup,
            Some(&self.cwd),
        );
        let binding = self
            .broker
            .bind_usage(quota_provider("kiro"), None, None, Some(&profile))
            .await?;
        let observation = kiro_rate_limit(now_millis());
        Ok(self.broker.report_usage(binding, observation).await?)
    }

    /// Samples now, every minute and when the protocol says the quota changed, until `stop`.
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        if !["codex_cli", "kiro"].contains(&self.cli.as_str()) {
            return;
        }
        let (sender, mut changes) = mpsc::unbounded_channel::<(bool, Option<JsValue>)>();
        if let Some(protocol) = &self.protocol {
            protocol.on_quota_changed(Some(Arc::new(move |method, params| {
                let limited = method == "_kiro/error/rate_limit";
                let _ = sender.send((limited, params.get("sessionId").cloned()));
            })));
        }
        let mut last_limit = 0;
        while !*stop.borrow() {
            if self.broker.usage_enabled() {
                tokio::select! {
                    () = stopped(&mut stop) => break,
                    () = self.sample() => {}
                }
            }
            let next = tokio::time::sleep(PERIOD);
            tokio::pin!(next);
            loop {
                let changed = tokio::select! {
                    () = stopped(&mut stop) => break,
                    () = &mut next => break,
                    Some(changed) = changes.recv() => changed,
                };
                let (limited, session) = changed;
                let ours = self.cli == "kiro"
                    && self.protocol.as_ref().is_some_and(|protocol| {
                        session == Some(crate::js::text(&protocol.session_id()))
                    });
                if !(limited && ours) {
                    break;
                }
                let recent = now_millis() - last_limit < RATE_LIMIT_PERIOD;
                if self.broker.usage_enabled() && !recent {
                    last_limit = now_millis();
                    let _ = self.rate_limited().await;
                }
            }
        }
        if let Some(protocol) = &self.protocol {
            protocol.on_quota_changed(None);
        }
    }
}
