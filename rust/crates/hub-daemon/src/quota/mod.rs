//! Account quota telemetry of the installed clients: it owns only short lived metadata processes
//! and never prompts nor writes into a native terminal (`usage-quota-collector.ts`).

pub mod adapters;
pub mod claude;
pub mod hook;
pub mod http;
pub mod installed;
pub mod session;
pub mod statusline;

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hub_js::JsValue;
use sha2::{Digest, Sha256};

use crate::chat::client::NativeChatClient;
use crate::chat::protocol::ChatProtocol;
use crate::js::{number, object, text};
use adapters::{codex_account_id, codex_quotas, kiro_quotas, opaque_quota_account};

const STALE_LEASE: Duration = Duration::from_secs(60);
const PERIOD: i64 = 120_000;
const LONGEST_BACKOFF: i64 = 1_800_000;

/// A failure that only delays the next probe: it is never shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaError(pub String);

impl<E: std::error::Error> From<E> for QuotaError {
    fn from(error: E) -> Self {
        Self(error.to_string())
    }
}

/// Where the observations of one client go.
pub trait Broker {
    fn usage_enabled(&self) -> bool;
    fn bind(
        &self,
        provider: &str,
        account_ref: Option<&str>,
        sample_started_at: &str,
        profile_ref: Option<&str>,
    ) -> impl Future<Output = Result<JsValue, QuotaError>> + Send;
    fn report(
        &self,
        binding: &JsValue,
        observation: JsValue,
    ) -> impl Future<Output = Result<(), QuotaError>> + Send;
}

impl Broker for NativeChatClient {
    fn usage_enabled(&self) -> bool {
        NativeChatClient::usage_enabled(self)
    }

    async fn bind(
        &self,
        provider: &str,
        account_ref: Option<&str>,
        sample_started_at: &str,
        profile_ref: Option<&str>,
    ) -> Result<JsValue, QuotaError> {
        let started = Some(sample_started_at);
        Ok(self
            .bind_usage(provider, account_ref, started, profile_ref)
            .await?)
    }

    async fn report(&self, binding: &JsValue, observation: JsValue) -> Result<(), QuotaError> {
        Ok(self.report_usage(binding.clone(), observation).await?)
    }
}

pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(0))
}

pub(crate) fn private_directory(path: &Path, recursive: bool) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

pub(crate) fn private_write(path: &Path, content: &str) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    io::Write::write_all(&mut options.open(path)?, content.as_bytes())
}

/// The lock directory of one profile, held while the token file of the owner exists.
struct Lease {
    lock: PathBuf,
    owner: PathBuf,
}

impl Lease {
    fn take(lock: PathBuf) -> Option<Self> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).ok()?;
        let token = hex::encode(random);
        let stale = std::fs::metadata(&lock)
            .and_then(|info| info.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE_LEASE);
        if stale {
            let mut retired = lock.clone().into_os_string();
            retired.push(format!(".retired-{token}"));
            // Losing this race means another process recovered it.
            if std::fs::rename(&lock, &retired).is_ok() {
                let _ = std::fs::remove_dir_all(&retired);
            }
        }
        private_directory(&lock, false).ok()?;
        let owner = lock.join(&token);
        private_write(&owner, "").ok()?;
        Some(Self { lock, owner })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Never recursive: after a takeover the path belongs to another collector.
        let _ = std::fs::remove_file(&self.owner);
        let _ = std::fs::remove_dir(&self.lock);
    }
}

/// A lease across processes, so that agents sharing a profile run one probe per period. False
/// when `collect` did not run.
pub async fn with_quota_lease<F>(
    root: &Path,
    profile: &str,
    collect: impl FnOnce() -> F,
) -> io::Result<bool>
where
    F: Future<Output = Result<(), QuotaError>>,
{
    let directory = root.join("usage-probes");
    let key = hex::encode(Sha256::digest(profile));
    private_directory(&directory, true)?;
    let Some(lease) = Lease::take(directory.join(format!("{key}.lock"))) else {
        return Ok(false);
    };
    let schedule = directory.join(format!("{key}.json"));
    let previous = std::fs::read(&schedule)
        .ok()
        .and_then(|bytes| hub_js::parse(&String::from_utf8_lossy(&bytes)).ok())
        .unwrap_or(JsValue::Null);
    let field = |name: &str| match previous.get(name) {
        Some(JsValue::Number(found)) => Some(*found),
        _ => None,
    };
    let now = now_millis();
    if field("next").is_some_and(|next| next > now as f64) {
        return Ok(false);
    }
    let failures = field("failures").unwrap_or(0.0).max(0.0) as u32;
    let save = |next: i64, failures: u32| {
        let record = object([
            ("next", JsValue::Number(next as f64)),
            ("failures", number(u64::from(failures))),
        ]);
        private_write(&schedule, &hub_js::stringify(&record))
    };
    // Reserved before native I/O: a collector that dies cannot cause a retry storm.
    save(now + PERIOD, failures)?;
    let outcome = collect().await;
    if lease.owner.exists() {
        match outcome {
            Ok(()) => save(now_millis() + PERIOD, 0)?,
            Err(_) => {
                let failures = (failures + 1).min(5);
                let wait = (PERIOD << failures).min(LONGEST_BACKOFF);
                save(now_millis() + wait, failures)?;
            }
        }
    }
    Ok(true)
}

const PROFILE_VARIABLES: [&str; 5] = [
    "HOME",
    "USERPROFILE",
    "CODEX_HOME",
    "CLAUDE_CONFIG_DIR",
    "KIRO_CONFIG_DIR",
];

/// Presence and path establish the scope of a configuration; no content is read.
fn profile_parts(
    cli: &str,
    command: &str,
    env: &dyn Fn(&str) -> Option<String>,
    cwd: Option<&Path>,
    include_mtime: bool,
) -> String {
    let relative: &[[&str; 2]] = match cli {
        "codex_cli" => &[[".codex", "config.toml"]],
        "claude_code" => &[
            [".claude", "settings.json"],
            [".claude", "settings.local.json"],
        ],
        _ => &[],
    };
    let mut overrides = Vec::new();
    if let Some(cwd) = cwd.filter(|_| !relative.is_empty()) {
        let cwd = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        for directory in cwd.ancestors() {
            for [folder, file] in relative {
                let config = directory.join(folder).join(file);
                let Ok(info) = std::fs::metadata(&config) else {
                    continue;
                };
                if !info.is_file() {
                    continue;
                }
                let mut entry = config.to_string_lossy().into_owned();
                if include_mtime {
                    let modified = info
                        .modified()
                        .ok()
                        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                        // The arithmetic of `mtimeMs`: seconds and nanoseconds apart.
                        .map_or(0.0, |at| {
                            at.as_secs() as f64 * 1e3 + f64::from(at.subsec_nanos()) / 1e6
                        });
                    entry = format!("{entry}:{}", hub_js::format_number(modified));
                }
                overrides.push(entry);
            }
        }
    }
    overrides.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let mut parts = vec![text(cli), text(command)];
    parts.extend(
        PROFILE_VARIABLES.map(|name| env(name).map_or(JsValue::Null, |value| text(&value))),
    );
    parts.push(JsValue::Array(
        overrides.iter().map(|item| text(item)).collect(),
    ));
    hub_js::stringify(&JsValue::Array(parts))
}

/// Stable across turns, sessions and settings edits; project configurations isolate bindings.
pub fn quota_profile_ref(
    cli: &str,
    command: &str,
    env: &dyn Fn(&str) -> Option<String>,
    cwd: Option<&Path>,
) -> String {
    hex::encode(Sha256::digest(profile_parts(cli, command, env, cwd, false)))
}

/// The key of the lease, which a settings edit renews without changing the profile.
pub fn quota_profile_key(
    cli: &str,
    command: &str,
    env: &dyn Fn(&str) -> Option<String>,
    cwd: Option<&Path>,
) -> String {
    profile_parts(cli, command, env, cwd, true)
}

async fn account(protocol: &ChatProtocol) -> Result<Option<String>, QuotaError> {
    let params = object([("refreshToken", JsValue::Bool(false))]);
    let answer = protocol
        .request("account/read", params, Duration::from_secs(5))
        .await
        .map_err(|error| QuotaError(error.0))?;
    Ok(codex_account_id(&answer))
}

/// Reads the account quota of `cli` over its protocol and reports it.
pub async fn collect_protocol_quota(
    protocol: &ChatProtocol,
    cli: &str,
    broker: &impl Broker,
    profile_ref: Option<&str>,
) -> Result<(), QuotaError> {
    if !broker.usage_enabled() {
        return Ok(());
    }
    let started = hub_contracts::core::now_iso();
    protocol
        .initialize(Duration::from_secs(15))
        .await
        .map_err(|error| QuotaError(error.0))?;
    if cli == "codex_cli" {
        let before = account(protocol).await?;
        let account_ref = before
            .as_deref()
            .map(|id| opaque_quota_account("openai", id));
        let binding = broker
            .bind("openai", account_ref.as_deref(), &started, profile_ref)
            .await?;
        let raw = protocol
            .request(
                "account/rateLimits/read",
                object([]),
                Duration::from_secs(5),
            )
            .await
            .map_err(|error| QuotaError(error.0))?;
        let after = account(protocol).await?;
        let answered = raw.get("accountId").and_then(JsValue::as_str_units);
        let contradicted = before.as_ref().is_some_and(|before| {
            answered.is_some_and(|answered| answered.to_string_lossy() != *before)
        });
        if before != after || contradicted {
            // A switched account invalidates the profile binding even without new data; an answer
            // that contradicts itself cannot name the account, so the profile is detached.
            let current = after
                .as_ref()
                .filter(|_| before != after)
                .map(|id| opaque_quota_account("openai", id));
            let later = now_millis().max(hub_js::parse_date(&started).unwrap_or(0) + 1);
            let later = hub_js::iso_string(later).unwrap_or_default();
            broker
                .bind("openai", current.as_deref(), &later, profile_ref)
                .await?;
            return Ok(());
        }
        let observations = codex_quotas(&raw, account_ref.as_deref(), now_millis());
        if observations.is_empty() {
            return Err(QuotaError("native_usage_unavailable".into()));
        }
        for observation in observations {
            broker.report(&binding, observation).await?;
        }
    } else if cli == "kiro" {
        let binding = broker.bind("kiro", None, &started, profile_ref).await?;
        // Kiro 3 answers this method without listing it in `extensionMethods`.
        let raw = protocol
            .request(
                "_kiro/account/getUsage",
                object([]),
                Duration::from_secs(10),
            )
            .await
            .map_err(|error| QuotaError(error.0))?;
        broker
            .report(&binding, kiro_quotas(&raw, now_millis()))
            .await?;
    }
    Ok(())
}

/// Only flags that cannot change the account or the profile are ignored by the probe.
pub fn quota_probe_compatible_args(cli: &str, args: &[String]) -> bool {
    let valued: &[&str] = if cli == "kiro" {
        &["--model", "--effort", "--agent"]
    } else {
        &["--model", "-m"]
    };
    let effort = |value: &str| {
        value
            .strip_prefix("model_reasoning_effort=")
            .is_some_and(|level| {
                let level = level
                    .strip_prefix('"')
                    .and_then(|level| level.strip_suffix('"'))
                    .unwrap_or(level);
                ["low", "medium", "high", "xhigh", "max"].contains(&level)
            })
    };
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let next = args.get(index + 1);
        if cli == "codex_cli"
            && ["-c", "--config"].contains(&arg.as_str())
            && next.is_some_and(|value| effort(value))
        {
            index += 2;
        } else if valued.iter().any(|flag| {
            arg.strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='))
        }) {
            index += 1;
        } else if valued.contains(&arg.as_str())
            && next.is_some_and(|value| !value.is_empty() && !value.starts_with('-'))
        {
            index += 2;
        } else {
            return false;
        }
    }
    true
}
