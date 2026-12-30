//! The quota of the statusline of a client (`usage-quota-statusline.ts`). No transcript,
//! credential or prompt leaves the process.

use std::path::Path;
use std::time::Duration;

use hub_js::JsValue;
use sha2::{Digest, Sha256};

use super::adapters::{antigravity_quotas, claude_quotas, quota_provider};
use super::installed::{InstalledQuotaClient, within};
use super::{
    Broker, QuotaError, now_millis, private_directory, private_write, quota_profile_ref,
    with_quota_lease,
};
use crate::chat::protocol::chat_executable;
use crate::js::{field, object, set, text};
use crate::state::DaemonState;

const REMEMBERED_SESSIONS: usize = 4096;

fn string(value: Option<&JsValue>) -> Option<String> {
    value
        .and_then(JsValue::as_str_units)
        .map(|found| found.to_string_lossy())
}

/// The line the statusline shows.
fn line(observations: &[JsValue]) -> String {
    let windows = match observations.first().and_then(|first| first.get("windows")) {
        Some(JsValue::Array(windows)) => windows.as_slice(),
        _ => &[],
    };
    if windows.is_empty() {
        return "Hub · cuota desconocida".into();
    }
    let shown: Vec<String> = windows
        .iter()
        .map(|window| {
            let label = match string(window.get("id")).as_deref() {
                Some("five_hour") => "5h",
                Some("seven_day") => "7d",
                _ => "gasto",
            };
            let used = window
                .get("used")
                .map(crate::js::coerce)
                .unwrap_or_default();
            format!("{label} {used}%")
        })
        .collect();
    format!("Hub · {}", shown.join(" · "))
}

fn fingerprint(observations: &[JsValue], input: &JsValue) -> String {
    let quotas = observations
        .iter()
        .map(|observation| {
            let mut quota = object([]);
            for (from, to) in [
                ("pool_id", "pool"),
                ("windows", "windows"),
                ("complete", "complete"),
            ] {
                if let Some(found) = observation.get(from) {
                    set(&mut quota, to, found.clone());
                }
            }
            quota
        })
        .collect();
    let duration = match input
        .get("cost")
        .and_then(|cost| cost.get("total_api_duration_ms"))
    {
        Some(JsValue::Number(found)) if found.is_finite() && *found > 0.0 => {
            JsValue::Number(*found)
        }
        _ => JsValue::Null,
    };
    let record = object([("quotas", JsValue::Array(quotas)), ("api_cursor", duration)]);
    hex::encode(Sha256::digest(hub_js::stringify(&record)))
}

/// The value unless it is absent or `null`, as the left side of `??`.
fn present(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|found| **found != JsValue::Null)
}

pub struct Statusline<'a> {
    pub env: &'a (dyn Fn(&str) -> Option<String> + Send + Sync),
    pub runtime: &'a Path,
}

impl Statusline<'_> {
    /// Reports the quota in `raw` and returns the text of the statusline.
    pub async fn report(
        &self,
        state: &DaemonState,
        agent_id: &str,
        raw: &JsValue,
    ) -> Result<String, QuotaError> {
        if !matches!(raw, JsValue::Object(_)) {
            return Ok(String::new());
        }
        let cli = state
            .load_snapshot(agent_id)
            .map(|snapshot| field(&snapshot, "cli_kind"))
            .unwrap_or_default();
        let cli = cli.as_str();
        if cli != "claude_code" && cli != "antigravity" {
            return Ok(String::new());
        }
        let antigravity = cli == "antigravity";
        let tui = ((self.env)("AGENTHUB_TUI_AGENT").as_deref() == Some(agent_id))
            .then(|| (self.env)("AGENTHUB_TUI_SESSION"))
            .flatten();
        // Antigravity has quota before any conversation: no registration is awaited.
        let native = if antigravity {
            Some("installed-profile".into())
        } else {
            tui.or_else(|| {
                string(present(raw.get("session_id")).or_else(|| raw.get("conversation_id")))
            })
        };
        let cwd = string(present(raw.get("cwd")).or_else(|| {
            raw.get("workspace")
                .and_then(|workspace| workspace.get("current_dir"))
        }));
        let (Some(native), Some(cwd)) = (
            native.filter(|found| !found.is_empty()),
            cwd.filter(|found| !found.is_empty()),
        ) else {
            return Ok(String::new());
        };
        let search = (self.env)("PATH").unwrap_or_default();
        let name = if antigravity { "agy" } else { "claude" };
        let executable = chat_executable(name, &search, self.runtime, cfg!(windows));
        let profile = quota_profile_ref(cli, &executable.command, self.env, Some(Path::new(&cwd)));
        let started = hub_contracts::core::now_iso();
        let observations = if antigravity {
            antigravity_quotas(raw, now_millis())
        } else {
            vec![claude_quotas(raw, now_millis())]
        };
        let broker = InstalledQuotaClient::new(state, agent_id);
        if !broker.usage_enabled() {
            return Ok(String::new());
        }
        // Sessions of one profile share a lease; the account stays unknown.
        let key = hub_js::stringify(&JsValue::Array(vec![
            text(&format!("{cli}-statusline")),
            text(&profile),
        ]));
        with_quota_lease(state.root(), &key, || async {
            if !broker.usage_enabled() {
                return Ok(());
            }
            let directory = state.root().join("usage-statusline");
            let path = directory.join(format!("{profile}.json"));
            private_directory(&directory, true)?;
            let mut samples = match std::fs::read(&path) {
                Ok(bytes) => hub_js::parse(&String::from_utf8_lossy(&bytes))
                    .map_err(|_| QuotaError("invalid samples".into()))?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => object([]),
                Err(error) => return Err(error.into()),
            };
            let session = hex::encode(Sha256::digest(&native));
            let seen = fingerprint(&observations, raw);
            if string(samples.get(&session)).as_deref() == Some(seen.as_str()) {
                return Ok(());
            }
            // Full: refused rather than forgetting the fingerprint of a live session.
            let full = matches!(&samples, JsValue::Object(entries) if entries.len() >= REMEMBERED_SESSIONS);
            if samples.get(&session).is_none() && full {
                return Ok(());
            }
            let send = async {
                let binding = broker
                    .bind(quota_provider(cli), None, &started, Some(&profile))
                    .await?;
                for observation in observations.clone() {
                    broker.report(&binding, observation).await?;
                }
                Ok(())
            };
            within(Duration::from_secs(8), send).await?;
            set(&mut samples, &session, text(&seen));
            let temporary = directory.join(format!("{profile}.json.tmp"));
            private_write(&temporary, &hub_js::stringify(&samples))?;
            std::fs::rename(&temporary, &path)?;
            Ok(())
        })
        .await?;
        Ok(if antigravity {
            String::new()
        } else {
            line(&observations)
        })
    }
}
