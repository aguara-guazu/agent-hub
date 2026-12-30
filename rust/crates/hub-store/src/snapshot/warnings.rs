//! Restore warnings. They live outside the journal so that removing a terminal journal keeps them.
//!
//! A warning is kept as the object stored in `restore-diagnostics.json`, unknown fields included.

use super::capture;
use super::store::{object, put, text};
use crate::functions::locked;
use crate::locks::{ExclusiveLock, LockOptions, acquire_file_lock};
use crate::log::backup_event;
use crate::{Error, Result, durable};
use hub_js::{JsValue, parse, parse_date, stringify};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LOCK: &str = "restore-diagnostics.lock";
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const RECOVERY_WAIT_BUDGET: Duration = Duration::from_secs(10);
const READ_RETRIES: u32 = 3;
const READ_RETRY: Duration = Duration::from_millis(20);
const TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Threads of this process queue here; the file lock refuses a second holder of the process.
static WRITER: Mutex<()> = Mutex::new(());

fn invalid() -> Error {
    Error::rejected("restore_diagnostics_invalid")
}

pub(super) fn busy() -> Error {
    Error::Rejected {
        code: "restore_diagnostics_busy".to_owned(),
        status: 503,
    }
}

pub(super) fn field(value: &JsValue, key: &str) -> Option<String> {
    match value.get(key)? {
        JsValue::String(text) => Some(text.to_string_lossy()),
        _ => None,
    }
}

fn filled(value: &JsValue, key: &str) -> Option<String> {
    field(value, key).filter(|text| !text.is_empty())
}

fn sha256(parts: &str) -> String {
    hex::encode(Sha256::digest(parts.as_bytes()))
}

pub(super) fn identity(warning: &JsValue) -> String {
    let part = |key: &str| field(warning, key).unwrap_or_else(|| "undefined".to_owned());
    if part("code") == "restore_sidecar_quarantined"
        && let (Some(generation), Some(source), Some(hash)) = (
            filled(warning, "generation"),
            filled(warning, "source"),
            filled(warning, "sha256"),
        )
    {
        return sha256(&format!("restore-sidecar\0{generation}\0{source}\0{hash}"));
    }
    if let Some(id) = filled(warning, "id") {
        return id;
    }
    sha256(&format!(
        "{}\0{}\0{}\0{}\0{}",
        part("code"),
        part("database"),
        part("component"),
        part("source"),
        part("quarantine_path")
    ))
}

fn remove(value: &mut JsValue, key: &str) {
    if let JsValue::Object(fields) = value {
        fields.retain(|(name, _)| name.to_utf8().as_deref() != Some(key));
    }
}

fn normalize(warning: &JsValue) -> JsValue {
    let mut next = warning.clone();
    remove(&mut next, "delivered_to");
    let fallback = filled(warning, "updated_at").unwrap_or_else(capture::now);
    let created = field(warning, "created_at")
        .filter(|at| parse_date(at).is_some())
        .unwrap_or(fallback);
    put(&mut next, "id", text(&identity(warning)));
    put(&mut next, "created_at", text(&created));
    for key in ["acknowledged_at", "logged_at"] {
        if field(&next, key).is_none() {
            remove(&mut next, key);
        }
    }
    next
}

fn rank(warning: &JsValue) -> u8 {
    match field(warning, "status").as_deref() {
        Some("completed") => 4,
        Some("invalid") => 3,
        Some("missing") => 2,
        Some("blocked") => 1,
        _ => 0,
    }
}

/// `{ ...base, ...over }`.
pub(super) fn spread(base: &JsValue, over: &JsValue) -> JsValue {
    let mut merged = base.clone();
    if let JsValue::Object(fields) = over {
        for (name, value) in fields {
            put(&mut merged, &name.to_string_lossy(), value.clone());
        }
    }
    merged
}

fn earliest(previous: &JsValue, incoming: &JsValue, key: &str) -> Option<String> {
    [previous, incoming]
        .into_iter()
        .filter_map(|warning| field(warning, key))
        .filter_map(|at| parse_date(&at).map(|millis| (millis, at)))
        .min_by_key(|(millis, _)| *millis)
        .map(|(_, at)| at)
}

fn merge(previous: &JsValue, incoming: &JsValue) -> JsValue {
    let kept = rank(previous) > rank(incoming);
    let (mut merged, status) = if kept {
        (spread(incoming, previous), previous.get("status"))
    } else {
        (spread(previous, incoming), incoming.get("status"))
    };
    if let Some(status) = status {
        put(&mut merged, "status", status.clone());
    }
    if let Some(at) = earliest(previous, incoming, "created_at") {
        put(&mut merged, "created_at", text(&at));
    }
    for key in ["acknowledged_at", "logged_at"] {
        match earliest(previous, incoming, key) {
            Some(at) => put(&mut merged, key, text(&at)),
            None => remove(&mut merged, key),
        }
    }
    merged
}

fn merged(existing: &[JsValue], incoming: &[JsValue]) -> Vec<JsValue> {
    let mut found: Vec<(String, JsValue)> = Vec::new();
    for warning in existing.iter().chain(incoming) {
        let next = normalize(warning);
        let id = field(&next, "id").unwrap_or_default();
        match found.iter_mut().find(|(key, _)| *key == id) {
            Some((_, previous)) => *previous = merge(previous, &next),
            None => found.push((id, next)),
        }
    }
    found.into_iter().map(|(_, warning)| warning).collect()
}

fn visible(warning: &JsValue) -> bool {
    if filled(warning, "acknowledged_at").is_some() {
        return false;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default();
    field(warning, "created_at")
        .or_else(|| field(warning, "updated_at"))
        .and_then(|at| parse_date(&at))
        .is_none_or(|created| now - created < TTL_MS)
}

thread_local! {
    /// Profiles whose warnings this thread has locked.
    static HELD: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

struct Held {
    _lock: ExclusiveLock,
    _writer: MutexGuard<'static, ()>,
    directory: PathBuf,
}

impl Drop for Held {
    fn drop(&mut self) {
        HELD.with_borrow_mut(|held| held.retain(|item| *item != self.directory));
    }
}

/// The warnings of one profile.
pub(super) struct Diagnostics {
    directory: PathBuf,
    /// Time waited for the lock during startup recovery, which caps the total.
    waited: Mutex<Option<Duration>>,
}

impl Diagnostics {
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.to_path_buf(),
            waited: Mutex::new(None),
        }
    }

    /// Bounds every later wait for the lock by one shared budget.
    pub fn start_recovery(&self) {
        *locked(&self.waited) = Some(Duration::ZERO);
    }

    fn file(&self) -> PathBuf {
        self.directory
            .join("backups")
            .join("restore-diagnostics.json")
    }

    fn lock(&self) -> Result<Held> {
        if HELD.with_borrow(|held| held.contains(&self.directory)) {
            backup_event(&self.directory, "restore_diagnostics_reentrant", &[]);
            return Err(Error::rejected("restore_diagnostics_reentrant"));
        }
        let waited = *locked(&self.waited);
        let budget = waited.map_or(LOCK_TIMEOUT, |waited| {
            LOCK_TIMEOUT.min(RECOVERY_WAIT_BUDGET.saturating_sub(waited))
        });
        if budget.is_zero() {
            return Err(self.timed_out(busy()));
        }
        let started = Instant::now();
        let writer = locked(&WRITER);
        let mut delay = Duration::from_millis(10);
        let outcome = loop {
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break Err(busy());
            }
            let options = LockOptions::with_timeout(remaining.min(Duration::from_millis(50)));
            match acquire_file_lock(&self.directory.join("backups").join(LOCK), options) {
                Ok(lock) => break Ok(lock),
                Err(error) if error.to_string() == "snapshot_lock_timeout" => {
                    thread::sleep(delay.min(budget.saturating_sub(started.elapsed())));
                    delay = (delay * 2).min(Duration::from_millis(200));
                }
                Err(error) => break Err(error),
            }
        };
        if let Some(total) = locked(&self.waited).as_mut() {
            *total += started.elapsed();
        }
        let lock = outcome.map_err(|error| self.timed_out(error))?;
        HELD.with_borrow_mut(|held| held.push(self.directory.clone()));
        Ok(Held {
            _lock: lock,
            _writer: writer,
            directory: self.directory.clone(),
        })
    }

    fn timed_out(&self, error: Error) -> Error {
        let message = error.to_string();
        if message == "restore_diagnostics_busy" {
            let fields = [("error", text(&message))];
            backup_event(&self.directory, "restore_diagnostics_lock_timeout", &fields);
        }
        error
    }

    /// Runs `work` while no other writer of the warnings runs.
    pub fn locked<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let _held = self.lock()?;
        work()
    }

    fn read_file(&self) -> Result<Vec<JsValue>> {
        let bytes = match fs::read(self.file()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(invalid()),
        };
        let parsed = parse(&String::from_utf8_lossy(&bytes)).map_err(|_| invalid())?;
        match parsed.get("warnings") {
            Some(JsValue::Array(warnings)) => Ok(warnings
                .iter()
                .filter(|warning| matches!(warning, JsValue::Object(_) | JsValue::Array(_)))
                .cloned()
                .collect()),
            _ => Err(invalid()),
        }
    }

    fn write_file(&self, warnings: &[JsValue]) -> Result<()> {
        let directory = self.directory.join("backups");
        capture::private_directory(&directory, true)?;
        let target = self.file();
        let mut name = target.clone().into_os_string();
        name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            durable::restore_temp_nonce()
        ));
        let temporary = PathBuf::from(name);
        let body = object(vec![
            ("version", JsValue::Number(1.0)),
            ("warnings", JsValue::Array(warnings.to_vec())),
        ]);
        let mut file = durable::create_new(&temporary)?;
        file.write_all(stringify(&body).as_bytes())?;
        file.sync_all()?;
        drop(file);
        durable::rename(&temporary, &target)?;
        durable::sync_directory(&directory)
    }

    /// Writers publish by rename, so reading needs no lock.
    pub fn published(&self) -> Result<Vec<JsValue>> {
        let mut attempt = 1;
        loop {
            match self.read_file() {
                Ok(warnings) => return Ok(merged(&warnings, &[])),
                Err(error) if attempt >= READ_RETRIES => return Err(error),
                Err(_) => thread::sleep(READ_RETRY),
            }
            attempt += 1;
        }
    }

    pub fn pending(&self) -> Result<Vec<JsValue>> {
        Ok(self.published()?.into_iter().filter(visible).collect())
    }

    pub fn has_intents(&self) -> Result<bool> {
        Ok(self
            .published()?
            .iter()
            .any(|warning| field(warning, "status").as_deref() == Some("intent")))
    }

    /// Merges a warning into the file and returns what is durable.
    pub fn upsert(&self, warning: &JsValue) -> Result<JsValue> {
        let next = normalize(warning);
        self.locked(|| {
            let current = merged(&self.read_file()?, &[]);
            let warnings = merged(&current, std::slice::from_ref(&next));
            let id = field(&next, "id");
            let durable = warnings
                .iter()
                .find(|item| field(item, "id") == id)
                .unwrap_or(&next)
                .clone();
            let same = |list: &[JsValue]| stringify(&JsValue::Array(list.to_vec()));
            if same(&current) != same(&warnings) {
                self.write_file(&warnings)?;
            }
            Ok(durable)
        })
    }

    /// Adds a warning of a journal unless its identity is already there.
    pub fn import(&self, warning: &JsValue) -> Result<()> {
        let next = normalize(warning);
        self.locked(|| {
            let current = merged(&self.read_file()?, &[]);
            if current.iter().any(|item| item.get("id") == next.get("id")) {
                return Ok(());
            }
            self.write_file(&merged(&current, std::slice::from_ref(&next)))
        })
    }

    /// Stamps `key` on the warnings of `ids` that lack it; returns those stamped and those that
    /// already had it.
    pub fn stamp(&self, ids: &[String], key: &str) -> Result<(Vec<String>, Vec<String>)> {
        if ids.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        self.locked(|| {
            let mut warnings = merged(&self.read_file()?, &[]);
            let (mut stamped, mut already) = (Vec::new(), Vec::new());
            for warning in &mut warnings {
                let Some(id) = field(warning, "id").filter(|id| ids.contains(id)) else {
                    continue;
                };
                if filled(warning, key).is_some() {
                    already.push(id);
                } else {
                    put(warning, key, text(&capture::now()));
                    stamped.push(id);
                }
            }
            if !stamped.is_empty() {
                self.write_file(&warnings)?;
            }
            Ok((stamped, already))
        })
    }
}
