//! Durable local delivery to the memory. Only memory writes and Jira reads
//! are replayed, never Jira mutations. The folder is shared with other gateways and with 1.0.1.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hub_contracts::core::sha256;
use hub_js::JsValue;

use crate::files::{create_private_dir, replace_private, uuid, write_private};
use crate::js::{get_str, object, remove, set, string, truthy};
use crate::memory_bridge::{JIRA_REREADS, is_memory_url, issues_in, site_from_resources};
use crate::policy::SnapshotView;
use crate::runtime::{CallResult, CallTrace, ConnectionPool, result_text};

const BLOCKED_BACKSTOP_MS: u64 = 5 * 60_000;
const RETRY_MAX_MS: u64 = 5 * 60_000;
/// Attempts after which a delivery counts as chronic: its waits grow up to `CHRONIC_MAX_MS`.
const CHRONIC_ATTEMPTS: u64 = 20;
const CHRONIC_MAX_MS: u64 = 60 * 60_000;
const LOCK_BACKOFF_MAX_MS: u64 = 30_000;
/// A lock this old is older than any delivery.
const LOCK_ABANDONED: Duration = Duration::from_secs(15 * 60);
/// A lock without a readable pid: its owner died before writing it.
const LOCK_WITHOUT_PID: Duration = Duration::from_secs(60);
/// Longest time the folder goes unread while its date stays the same, for file systems that do
/// not update it.
const FULL_READ_EVERY: Duration = Duration::from_secs(5 * 60);

pub fn integration_directory(state_dir: &Path, agent_id: &str) -> PathBuf {
    state_dir
        .join("memory-delivery")
        .join(sha256(agent_id.as_bytes()))
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// `new Date().toISOString()`.
pub(crate) fn now_iso() -> String {
    i64::try_from(now_ms())
        .ok()
        .and_then(hub_js::iso_string)
        .unwrap_or_default()
}

/// An upstream call that completes a delivery when it runs.
pub struct Reread {
    pub server: String,
    pub tool: String,
    pub args: JsValue,
}

pub struct SiteLookup {
    pub server: String,
    pub tool: String,
    pub cloud_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    SyncTasks,
    FinishNotes,
}

impl Operation {
    pub fn tool(self) -> &'static str {
        match self {
            Self::SyncTasks => "sync_tasks",
            Self::FinishNotes => "finish_notes",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [Self::SyncTasks, Self::FinishNotes]
            .into_iter()
            .find(|operation| operation.tool() == name)
    }
}

pub struct MemoryDelivery {
    pub operation: Operation,
    pub args: JsValue,
    pub meta: JsValue,
    pub site_lookup: Option<SiteLookup>,
    pub reread: Option<Reread>,
}

impl MemoryDelivery {
    fn record(self) -> JsValue {
        let mut record = object([
            ("operation", string(self.operation.tool())),
            ("args", self.args),
            ("meta", self.meta),
        ]);
        if let Some(lookup) = self.site_lookup {
            let value = object([
                ("server", string(&lookup.server)),
                ("tool", string(&lookup.tool)),
                ("cloudId", string(&lookup.cloud_id)),
            ]);
            set(&mut record, "siteLookup", value);
        }
        if let Some(reread) = self.reread {
            let value = object([
                ("server", string(&reread.server)),
                ("tool", string(&reread.tool)),
                ("args", reread.args),
            ]);
            set(&mut record, "reread", value);
        }
        record
    }
}

fn is_object(value: Option<&JsValue>) -> bool {
    matches!(value, Some(JsValue::Object(_)))
}

fn number(value: Option<&JsValue>) -> Option<f64> {
    match value {
        Some(JsValue::Number(number)) if number.is_finite() => Some(*number),
        _ => None,
    }
}

fn filled(value: &JsValue, key: &str) -> bool {
    get_str(value, key).is_some_and(|text| !text.is_empty())
}

/// `^[\da-f-]{36}$`
fn is_entry_id(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

/// The entry of the file `name` when it has the shape and the identity of one.
fn entry_of(name: &str, record: &JsValue) -> Option<Operation> {
    let id = get_str(record, "id")?;
    let operation = Operation::parse(&get_str(record, "operation")?)?;
    let attempts = number(record.get("attempts"))?;
    let valid = is_entry_id(&id)
        && name.strip_suffix(".json") == Some(id.as_str())
        && is_object(record.get("args"))
        && is_object(record.get("meta"))
        && attempts >= 0.0
        && attempts.fract() == 0.0
        && attempts <= 9_007_199_254_740_991.0
        && number(record.get("available_at")).is_some()
        && matches!(record.get("blocked_hash"), None | Some(JsValue::String(_)))
        && record.get("reread").is_none_or(|read| {
            filled(read, "server") && filled(read, "tool") && is_object(read.get("args"))
        })
        && record.get("siteLookup").is_none_or(|lookup| {
            filled(lookup, "server") && filled(lookup, "tool") && filled(lookup, "cloudId")
        });
    valid.then_some(operation)
}

fn read_record(path: &Path) -> io::Result<JsValue> {
    let bytes = std::fs::read(path)?;
    hub_js::parse(&String::from_utf8_lossy(&bytes))
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
}

/// `Number(value) > 0` for what a tool result carries.
fn positive(value: Option<&JsValue>) -> bool {
    match value {
        Some(JsValue::Number(number)) => *number > 0.0,
        Some(JsValue::Bool(flag)) => *flag,
        Some(JsValue::String(text)) => text
            .to_string_lossy()
            .trim()
            .parse::<f64>()
            .is_ok_and(|number| number > 0.0),
        _ => false,
    }
}

/// Whether the memory left part of a `sync_tasks` out. `None` when the result says nothing.
pub(crate) fn sync_incomplete(result: &CallResult) -> Option<bool> {
    let summary = match &result.structured_content {
        Some(content) => content.clone(),
        None => hub_js::parse(&result_text(result)).ok()?,
    };
    let unmatched =
        matches!(summary.get("unmatched"), Some(JsValue::Array(items)) if !items.is_empty());
    Some(positive(summary.get("invalid")) || unmatched)
}

fn age(path: &Path) -> Option<Duration> {
    std::fs::metadata(path)
        .and_then(|info| info.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
}

/// Removes the lock of an owner that will not return.
fn recover(lock: &Path) {
    let without_pid = || age(lock).is_some_and(|age| age > LOCK_WITHOUT_PID);
    let abandoned = match std::fs::read(lock.join("pid")) {
        Ok(pid) => match String::from_utf8_lossy(&pid).trim().parse::<u32>() {
            Ok(pid) if pid > 0 => {
                !crate::platform::process_alive(pid)
                    || age(lock).is_some_and(|age| age > LOCK_ABANDONED)
            }
            _ => without_pid(),
        },
        Err(_) => without_pid(),
    };
    if abandoned {
        let _ = std::fs::remove_dir_all(lock);
    }
}

struct Lock(PathBuf);

impl Lock {
    fn take(path: PathBuf) -> Option<Self> {
        crate::files::claim_private_dir(&path).ok()?;
        let lock = Self(path);
        write_private(
            &lock.0.join("pid"),
            std::process::id().to_string().as_bytes(),
        )
        .ok()?;
        Some(lock)
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A delivery whose lock was taken by another process.
struct LockWait {
    until: u64,
    failures: u32,
}

#[derive(Default)]
struct State {
    /// By file name.
    lock_waits: HashMap<String, LockWait>,
    /// Date of the folder and moment of the last time `changed` reported it.
    seen: Option<(Option<SystemTime>, Instant)>,
}

/// Not due yet, unless the policy that blocked it is another one now.
fn waits(record: &JsValue, snapshot_hash: &str) -> bool {
    let blocked_hash = get_str(record, "blocked_hash");
    let same_policy = !snapshot_hash.is_empty() && blocked_hash.as_deref() == Some(snapshot_hash);
    number(record.get("available_at")).is_some_and(|at| at > now_ms() as f64)
        && (blocked_hash.is_none() || same_policy)
}

fn retry_wait(attempts: u64) -> u64 {
    if attempts > CHRONIC_ATTEMPTS {
        CHRONIC_MAX_MS
    } else {
        (5000 << attempts.saturating_sub(1).min(6)).min(RETRY_MAX_MS)
    }
}

/// How a delivery ended.
enum Outcome {
    Delivered,
    /// The policy does not allow it now.
    Blocked,
    Failed,
}

pub struct MemoryOutbox {
    directory: PathBuf,
    state: Mutex<State>,
    draining: tokio::sync::Mutex<()>,
}

impl MemoryOutbox {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            state: Mutex::default(),
            draining: tokio::sync::Mutex::default(),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn path_of(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.json"))
    }

    /// Whether the folder has to be read again: its date changed, or it went unread for too long.
    /// Costs one `stat`.
    pub fn changed(&self) -> bool {
        let modified = std::fs::metadata(&self.directory)
            .and_then(|info| info.modified())
            .ok();
        let mut state = self.state();
        let same = state
            .seen
            .is_some_and(|(seen, at)| seen == modified && at.elapsed() < FULL_READ_EVERY);
        if !same {
            state.seen = Some((modified, Instant::now()));
        }
        !same
    }

    pub fn enqueue(&self, delivery: MemoryDelivery) -> io::Result<String> {
        create_private_dir(&self.directory)?;
        let id = uuid()?;
        let mut record = delivery.record();
        set(&mut record, "id", string(&id));
        set(&mut record, "attempts", JsValue::Number(0.0));
        set(&mut record, "available_at", JsValue::Number(0.0));
        self.save(&id, &record)?;
        Ok(id)
    }

    fn save(&self, id: &str, record: &JsValue) -> io::Result<()> {
        replace_private(&self.path_of(id), hub_js::stringify(record).as_bytes())
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.strip_suffix(".json").is_some_and(is_entry_id))
            .collect();
        names.sort();
        names
    }

    pub fn pending(&self) -> usize {
        self.names().len()
    }

    /// Earliest retry time of a queued delivery, in milliseconds since the epoch. `None` when the
    /// outbox is empty. An entry that cannot be read is due now, so a drain isolates it.
    pub fn next_available(&self) -> Option<u64> {
        self.names()
            .iter()
            .map(|name| {
                self.peek(name)
                    .and_then(|record| number(record.get("available_at")))
                    .map_or(0, |at| at.max(0.0) as u64)
                    .max(self.locked_until(name))
            })
            .min()
    }

    fn peek(&self, name: &str) -> Option<JsValue> {
        read_record(&self.directory.join(name))
            .ok()
            .filter(|record| entry_of(name, record).is_some())
    }

    fn locked_until(&self, name: &str) -> u64 {
        self.state()
            .lock_waits
            .get(name)
            .map_or(0, |wait| wait.until)
    }

    /// Takes the lock of a delivery. Otherwise backs off from it and, when its owner will not
    /// return, removes it.
    fn take(&self, name: &str) -> Option<Lock> {
        let path = self.directory.join(format!("{name}.lock"));
        if let Some(lock) = Lock::take(path.clone()) {
            self.state().lock_waits.remove(name);
            return Some(lock);
        }
        let mut state = self.state();
        let wait = state.lock_waits.entry(name.to_owned()).or_insert(LockWait {
            until: 0,
            failures: 0,
        });
        wait.until = now_ms() + (1000u64 << wait.failures.min(5)).min(LOCK_BACKOFF_MAX_MS);
        wait.failures += 1;
        drop(state);
        recover(&path);
        None
    }

    pub fn has(&self, id: &str) -> bool {
        std::fs::read(self.path_of(id)).is_ok()
    }

    /// Delivers what is due. Concurrent callers take turns.
    pub async fn flush(
        &self,
        view: impl Fn() -> std::sync::Arc<SnapshotView>,
        pool: &ConnectionPool,
    ) {
        let _turn = self.draining.lock().await;
        let names = self.names();
        self.state()
            .lock_waits
            .retain(|name, _| names.binary_search(name).is_ok());
        for name in names {
            // Every lock changes the folder that the other gateways read: only a due delivery
            // takes one.
            if self.locked_until(&name) > now_ms()
                || self
                    .peek(&name)
                    .is_some_and(|record| waits(&record, &view().snapshot_hash))
            {
                continue;
            }
            let path = self.directory.join(&name);
            let Some(_lock) = self.take(&name) else {
                continue;
            };
            let record = read_record(&path)
                .ok()
                .and_then(|record| Some((entry_of(&name, &record)?, record)));
            let Some((operation, record)) = record else {
                // Delivered and removed by another process since the folder was read.
                if !path.exists() {
                    continue;
                }
                // Not a delivery: kept aside, never deleted.
                let quarantine = self.directory.join("quarantine");
                let _ = create_private_dir(&quarantine)
                    .and_then(|()| std::fs::rename(&path, quarantine.join(&name)));
                continue;
            };
            self.deliver_entry(&path, operation, record, &view(), pool)
                .await;
        }
    }

    async fn deliver_entry(
        &self,
        path: &Path,
        operation: Operation,
        mut record: JsValue,
        view: &SnapshotView,
        pool: &ConnectionPool,
    ) {
        if waits(&record, &view.snapshot_hash) {
            return;
        }
        let id = get_str(&record, "id").unwrap_or_default();
        match Self::send(operation, &record, view, pool).await {
            Outcome::Delivered => {
                let _ = std::fs::remove_file(path);
                return;
            }
            Outcome::Blocked => {
                let before = (get_str(&record, "blocked_hash").as_deref()
                    == Some(view.snapshot_hash.as_str()))
                .then(|| number(record.get("blocked_for")))
                .flatten()
                .map_or(0, |wait| (wait.max(0.0) as u64).min(CHRONIC_MAX_MS));
                let wait = (before * 2).clamp(BLOCKED_BACKSTOP_MS, CHRONIC_MAX_MS);
                set(&mut record, "blocked_for", JsValue::Number(wait as f64));
                set(&mut record, "blocked_hash", string(&view.snapshot_hash));
                let at = now_ms() + wait;
                set(&mut record, "available_at", JsValue::Number(at as f64));
            }
            Outcome::Failed => {
                let attempts = number(record.get("attempts")).unwrap_or_default() + 1.0;
                set(&mut record, "attempts", JsValue::Number(attempts));
                remove(&mut record, "blocked_hash");
                remove(&mut record, "blocked_for");
                let at = now_ms() + retry_wait(attempts as u64);
                set(&mut record, "available_at", JsValue::Number(at as f64));
            }
        }
        // A delivery that cannot be rescheduled stays as it was.
        let _ = self.save(&id, &record);
    }

    async fn send(
        operation: Operation,
        record: &JsValue,
        view: &SnapshotView,
        pool: &ConnectionPool,
    ) -> Outcome {
        let exposed = |server: &str, tool: &str| {
            view.tools
                .iter()
                .any(|item| item.server_slug == server && item.tool_name == tool)
        };
        let Some(memory) = view.upstreams().find(|spec| is_memory_url(&spec.url)) else {
            return Outcome::Blocked;
        };
        if !exposed(&memory.slug, operation.tool()) {
            return Outcome::Blocked;
        }
        let agent = view.agent_instance_id.as_str();
        let call = async |server: &str, tool: &str, args: JsValue| {
            let spec = view
                .upstreams()
                .find(|spec| spec.slug == server)
                .filter(|_| exposed(server, tool))?;
            Some(
                pool.call_tool(agent, spec, tool, args, None, CallTrace::default())
                    .await,
            )
        };
        let mut args = record.get("args").cloned().unwrap_or(JsValue::Null);
        if let Some(lookup) = record.get("siteLookup") {
            let part = |key| get_str(lookup, key).unwrap_or_default();
            let tool = part("tool");
            if hub_js::lower(&tool) != "getaccessibleatlassianresources" {
                return Outcome::Blocked;
            }
            let empty = JsValue::Object(Vec::new());
            let Some(resources) = call(&part("server"), &tool, empty).await else {
                return Outcome::Blocked;
            };
            let site = resources
                .ok()
                .filter(|resources| !resources.is_error)
                .and_then(|resources| site_from_resources(&resources, &part("cloudId")));
            let Some(site) = site else {
                return Outcome::Failed;
            };
            set(&mut args, "site_url", string(&site));
        }
        if let Some(read) = record.get("reread") {
            let part = |key| get_str(read, key).unwrap_or_default();
            let tool = part("tool");
            if !JIRA_REREADS.contains(&hub_js::lower(&tool).as_ref()) {
                return Outcome::Blocked;
            }
            let read_args = read.get("args").cloned().unwrap_or(JsValue::Null);
            let Some(fresh) = call(&part("server"), &tool, read_args).await else {
                return Outcome::Blocked;
            };
            let issues = fresh
                .ok()
                .filter(|fresh| !fresh.is_error)
                .map(|fresh| issues_in(&fresh))
                .unwrap_or_default();
            if issues.is_empty() {
                return Outcome::Failed;
            }
            set(&mut args, "issues", JsValue::Array(issues));
        }
        let meta = record
            .get("meta")
            .filter(|meta| truthy(Some(meta)))
            .cloned();
        let result = pool
            .call_tool(
                agent,
                memory,
                operation.tool(),
                args,
                meta,
                CallTrace::default(),
            )
            .await;
        match result {
            Ok(result) if !result.is_error => match operation {
                Operation::SyncTasks if sync_incomplete(&result) != Some(false) => Outcome::Failed,
                _ => Outcome::Delivered,
            },
            _ => Outcome::Failed,
        }
    }
}
