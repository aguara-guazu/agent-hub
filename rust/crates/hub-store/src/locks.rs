//! Cross-process data locks.
//!
//! A lock is a rollback-journal SQLite database next to the protected path: shared holders keep a
//! read transaction and the exclusive holder runs `BEGIN EXCLUSIVE`. The system releases both when
//! the process dies. Every acquisition blocks the calling thread.

use crate::durable;
use crate::log::At;
use crate::paths::{FileIdentity, database_lock_path, resolve, sibling, sort_as_text};
use crate::platform::stat_path;
use crate::restore::{read_json, restore_published_state_block, string};
use crate::{Error, Result};
use hub_js::JsValue;
use hub_js::path::realpath_sync;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy)]
pub struct LockOptions {
    pub timeout: Duration,
    pub retry: Duration,
}

impl Default for LockOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            retry: Duration::from_millis(10),
        }
    }
}

impl LockOptions {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            ..Self::default()
        }
    }

    fn pause(&self, started: Instant) -> Result<()> {
        let elapsed = started.elapsed();
        if elapsed >= self.timeout {
            return Err(Error::rejected("snapshot_lock_timeout"));
        }
        let retry = self.retry.max(Duration::from_millis(5));
        thread::sleep(retry.min(self.timeout - elapsed));
        Ok(())
    }
}

enum State {
    AcquiringShared,
    Shared {
        _database: Connection,
        holders: usize,
    },
    /// Held or being acquired by one caller of this process.
    Exclusive,
    /// Reserved while a probe holds a connection to the lock database.
    Probing,
}

/// Wait between looks at a key that a probe has reserved.
const PROBE_WAIT: Duration = Duration::from_millis(1);

/// Lock state of this process, keyed by lock database path.
static STATES: LazyLock<Mutex<HashMap<PathBuf, State>>> = LazyLock::new(Mutex::default);

fn states() -> std::sync::MutexGuard<'static, HashMap<PathBuf, State>> {
    crate::functions::locked(&STATES)
}

pub(crate) fn lock_database_path(path: &Path) -> Result<PathBuf> {
    let absolute = resolve(path)?;
    let parent = absolute.parent().unwrap_or(&absolute);
    let directory = realpath_sync(parent).unwrap_or_else(|_| parent.to_path_buf());
    let mut name = absolute.file_name().unwrap_or_default().to_owned();
    name.push(".sqlite");
    Ok(directory.join(name))
}

fn ensure_lock_database(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let folder = path.parent().unwrap_or(Path::new("."));
    builder.create(folder).at(folder)?;
    if sibling(path, "-wal").exists() {
        return Err(Error::rejected("snapshot_lock_wal_present"));
    }
    for _ in 0..3 {
        match fs::symlink_metadata(path) {
            Ok(info) if info.is_file() => return Ok(()),
            Ok(_) => break,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).at(path),
        }
        match durable::create_new(path) {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).at(path),
        }
    }
    Err(Error::rejected("snapshot_lock_unavailable"))
}

fn text_pragma(database: &Connection, pragma: &str) -> Result<String> {
    let value: String = database.query_row(pragma, [], |row| row.get(0))?;
    Ok(value.to_ascii_lowercase())
}

/// First bytes of a SQLite database.
const HEADER: &[u8] = b"SQLite format 3\0";

/// A lock database holds nothing: a file in its place that is not one is emptied, which keeps its
/// inode and so the locks of whoever has it, and an empty folder is removed.
///
/// Closing a descriptor of a file drops every POSIX lock that the process has on it. This opens the
/// file outside SQLite, so it is only to be called with the key of `path` reserved in [`STATES`],
/// as `begin_shared` and `begin_exclusive` are: then nothing else here has it open.
fn mend_lock_database(path: &Path) -> Result<()> {
    let Ok(info) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if info.is_dir() {
        // Only an empty one goes.
        let _ = fs::remove_dir(path);
        return Ok(());
    }
    if !info.is_file() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if info.permissions().mode() & 0o400 == 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).at(path)?;
        }
    }
    let mut start = Vec::new();
    let file = fs::File::open(path).at(path)?;
    file.take(HEADER.len() as u64)
        .read_to_end(&mut start)
        .at(path)?;
    if !start.is_empty() && start != HEADER {
        let file = fs::OpenOptions::new().write(true).open(path).at(path)?;
        file.set_len(0).at(path)?;
    }
    Ok(())
}

fn open_lock_database(path: &Path) -> Result<Connection> {
    mend_lock_database(path)?;
    ensure_lock_database(path)?;
    let database = Connection::open(path)?;
    database.busy_timeout(Duration::ZERO)?;
    if text_pragma(&database, "PRAGMA journal_mode")? != "delete" {
        return Err(Error::rejected("snapshot_lock_not_delete"));
    }
    if text_pragma(&database, "PRAGMA locking_mode=NORMAL")? != "normal" {
        return Err(Error::rejected("snapshot_lock_mode_invalid"));
    }
    if sibling(path, "-wal").exists() {
        return Err(Error::rejected("snapshot_lock_wal_present"));
    }
    Ok(database)
}

fn contended(error: &Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    error.is_busy() || message.contains("busy") || message.contains("locked")
}

fn begin_shared(path: &Path) -> Result<Connection> {
    let database = open_lock_database(path)?;
    database.execute_batch("BEGIN")?;
    database.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
    Ok(database)
}

/// A shared lease; dropping the last one of the process releases the file lock.
#[derive(Debug)]
pub struct SharedLock {
    path: PathBuf,
}

impl Drop for SharedLock {
    fn drop(&mut self) {
        let mut states = states();
        if let Some(State::Shared { holders, .. }) = states.get_mut(&self.path) {
            *holders -= 1;
            if *holders == 0 {
                // Closing the connection rolls the read transaction back.
                states.remove(&self.path);
            }
        }
    }
}

pub fn acquire_shared_lock(path: &Path, options: LockOptions) -> Result<SharedLock> {
    let admission = admission_for_lock(path)?;
    if admission != Admission::Open {
        return Err(admission.error());
    }
    let lock = lock_database_path(path)?;
    let started = Instant::now();
    loop {
        {
            let mut states = states();
            match states.get_mut(&lock) {
                Some(State::Probing) => {
                    drop(states);
                    thread::sleep(PROBE_WAIT);
                    continue;
                }
                Some(State::Shared { holders, .. }) => {
                    *holders += 1;
                    return Ok(SharedLock { path: lock });
                }
                Some(_) => {}
                None => {
                    states.insert(lock.clone(), State::AcquiringShared);
                    drop(states);
                    match begin_shared(&lock) {
                        Ok(database) => {
                            let state = State::Shared {
                                _database: database,
                                holders: 1,
                            };
                            self::states().insert(lock.clone(), state);
                            return Ok(SharedLock { path: lock });
                        }
                        Err(error) => {
                            self::states().remove(&lock);
                            if !contended(&error) {
                                return Err(error);
                            }
                        }
                    }
                }
            }
        }
        options.pause(started)?;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockOwner {
    pub pid: u32,
    pub started: String,
    pub token: String,
}

/// Start mark of this process, which tells its owner files from those of an earlier pid holder.
fn self_start() -> &'static str {
    static START: LazyLock<String> = LazyLock::new(|| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        format!("{}:{}", std::process::id(), now.as_millis())
    });
    &START
}

pub fn lock_owner(path: &Path) -> Option<LockOwner> {
    let value = read_json(path).ok()??;
    let Some(JsValue::Number(pid)) = value.get("pid") else {
        return None;
    };
    Some(LockOwner {
        pid: (*pid >= 0.0 && *pid <= f64::from(u32::MAX) && pid.fract() == 0.0)
            .then_some(*pid as u32)?,
        started: string(&value, "started")?,
        token: string(&value, "token")?,
    })
}

fn owner_alive(owner: &LockOwner) -> Option<bool> {
    if owner.pid == std::process::id() {
        return Some(owner.started == self_start());
    }
    crate::process::alive(owner.pid)
}

/// `Some(false)` when there is no owner file; `None` when it cannot be decided.
pub fn lock_owner_alive(path: &Path) -> Option<bool> {
    if !path.exists() {
        return Some(false);
    }
    owner_alive(&lock_owner(path)?)
}

/// The exclusive side of a lock. The owner file is diagnostic; the lock itself is the database.
#[derive(Debug)]
pub struct ExclusiveLock {
    lock: PathBuf,
    owner_path: PathBuf,
    token: String,
    database: Option<Connection>,
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        drop(self.database.take());
        if lock_owner(&self.owner_path).is_some_and(|owner| owner.token == self.token) {
            let _ = fs::remove_file(&self.owner_path);
        }
        states().remove(&self.lock);
    }
}

fn begin_exclusive(
    path: &Path,
    options: LockOptions,
    started: Instant,
    on_wait: &mut dyn FnMut(Duration),
) -> Result<Connection> {
    let database = open_lock_database(path)?;
    loop {
        match database
            .execute_batch("BEGIN EXCLUSIVE")
            .map_err(Error::from)
        {
            Ok(()) => return Ok(database),
            Err(error) => {
                let _ = database.execute_batch("ROLLBACK");
                if !contended(&error) {
                    return Err(error);
                }
                on_wait(started.elapsed());
                options.pause(started)?;
            }
        }
    }
}

/// `on_wait` receives the time already spent each time the lock is found taken.
pub fn acquire_file_lock_reporting(
    path: &Path,
    options: LockOptions,
    on_wait: &mut dyn FnMut(Duration),
) -> Result<ExclusiveLock> {
    let lock = lock_database_path(path)?;
    let owner_path = resolve(path)?;
    let started = Instant::now();
    loop {
        {
            let mut states = states();
            match states.get(&lock) {
                Some(State::Probing) => {
                    drop(states);
                    thread::sleep(PROBE_WAIT);
                    continue;
                }
                Some(State::Exclusive) => {
                    return Err(Error::rejected("snapshot_lock_reentrant"));
                }
                Some(_) => {}
                None => {
                    states.insert(lock.clone(), State::Exclusive);
                    drop(states);
                    match begin_exclusive(&lock, options, started, on_wait) {
                        Ok(database) => {
                            let mut held = ExclusiveLock {
                                lock,
                                owner_path,
                                token: uuid::Uuid::new_v4().to_string(),
                                database: Some(database),
                            };
                            held.write_owner()?;
                            return Ok(held);
                        }
                        Err(error) => {
                            self::states().remove(&lock);
                            if !contended(&error) {
                                return Err(error);
                            }
                        }
                    }
                }
            }
        }
        on_wait(started.elapsed());
        options.pause(started)?;
    }
}

impl ExclusiveLock {
    fn write_owner(&mut self) -> Result<()> {
        let value = JsValue::Object(vec![
            ("pid".into(), JsValue::Number(f64::from(std::process::id()))),
            ("started".into(), JsValue::String(self_start().into())),
            ("token".into(), JsValue::String(self.token.as_str().into())),
        ]);
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.owner_path)?;
        std::io::Write::write_all(&mut file, hub_js::stringify(&value).as_bytes())?;
        Ok(())
    }
}

pub fn acquire_file_lock(path: &Path, options: LockOptions) -> Result<ExclusiveLock> {
    acquire_file_lock_reporting(path, options, &mut |_| {})
}

/// Data lock paths of several databases, unique and in the order every process takes them.
pub fn data_lock_paths(files: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut paths = files
        .iter()
        .map(|file| resolve(&database_lock_path(file)?))
        .collect::<Result<Vec<_>>>()?;
    sort_as_text(&mut paths);
    paths.dedup();
    Ok(paths)
}

pub fn acquire_shared_locks(files: &[PathBuf], options: LockOptions) -> Result<Vec<SharedLock>> {
    data_lock_paths(files)?
        .iter()
        .map(|path| acquire_shared_lock(path, options))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Open,
    Closing,
    /// A restore is published: only a restart opens the database again.
    ClosedPending,
}

impl Admission {
    pub fn error(self) -> Error {
        match self {
            Self::ClosedPending => Error::unavailable("restart_required"),
            _ => Error::unavailable("database_admission_closed"),
        }
    }
}

static ADMISSIONS: LazyLock<Mutex<HashMap<PathBuf, Admission>>> = LazyLock::new(Mutex::default);

pub fn admission_for_lock(lock_path: &Path) -> Result<Admission> {
    let key = resolve(lock_path)?;
    let admissions = crate::functions::locked(&ADMISSIONS);
    Ok(admissions.get(&key).copied().unwrap_or(Admission::Open))
}

fn set_admission<'a>(lock_paths: impl Iterator<Item = &'a PathBuf>, state: Admission) {
    let mut admissions = crate::functions::locked(&ADMISSIONS);
    for path in lock_paths {
        admissions.insert(path.clone(), state);
    }
}

/// An owner of open handles that must close them before the exclusive lock is taken.
pub trait DataHandleProvider: Send + Sync {
    /// `false` when there was nothing to suspend.
    fn suspend(&self) -> Result<bool>;
    fn resume(&self) -> Result<()>;
    fn restart_required(&self) {}
}

type Providers = HashMap<PathBuf, Vec<(u64, Arc<dyn DataHandleProvider>)>>;

static PROVIDERS: LazyLock<Mutex<Providers>> = LazyLock::new(Mutex::default);

/// Removes its provider when dropped.
#[derive(Debug)]
pub struct Registration {
    path: PathBuf,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut providers = crate::functions::locked(&PROVIDERS);
        if let Some(found) = providers.get_mut(&self.path) {
            found.retain(|(id, _)| *id != self.id);
            if found.is_empty() {
                providers.remove(&self.path);
            }
        }
    }
}

pub fn register_data_handle_provider(
    lock_path: &Path,
    provider: Arc<dyn DataHandleProvider>,
) -> Result<Registration> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let path = resolve(lock_path)?;
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    crate::functions::locked(&PROVIDERS)
        .entry(path.clone())
        .or_default()
        .push((id, provider));
    Ok(Registration { path, id })
}

/// Closed admission with the providers suspended for it. [`Suspension::resume`] reopens both.
pub struct Suspension {
    files: Vec<PathBuf>,
    lock_paths: Vec<PathBuf>,
    started: Vec<Arc<dyn DataHandleProvider>>,
    resumed: bool,
}

impl Suspension {
    fn restore_pending(&self) -> bool {
        self.files
            .iter()
            .any(|file| !matches!(restore_published_state_block(file), Ok(None)))
    }

    fn reopen(&mut self, pending: bool) -> Result<()> {
        if std::mem::replace(&mut self.resumed, true) {
            return Ok(());
        }
        let pending = pending || self.restore_pending();
        let state = if pending {
            Admission::ClosedPending
        } else {
            Admission::Open
        };
        set_admission(self.lock_paths.iter(), state);
        let mut failure = Ok(());
        for provider in self.started.iter().rev() {
            if pending {
                provider.restart_required();
            } else if let Err(error) = provider.resume() {
                failure = failure.and(Err(error));
            }
        }
        failure
    }

    pub fn resume(mut self) -> Result<()> {
        self.reopen(false)
    }
}

impl Drop for Suspension {
    fn drop(&mut self) {
        let _ = self.reopen(false);
    }
}

/// Suspends every local handle of these databases without taking their exclusive locks.
pub fn suspend_data_handles(files: &[PathBuf]) -> Result<Suspension> {
    let lock_paths: Vec<PathBuf> = data_lock_paths(files)?;
    let affected: Vec<Arc<dyn DataHandleProvider>> = {
        let providers = crate::functions::locked(&PROVIDERS);
        lock_paths
            .iter()
            .filter_map(|path| providers.get(path))
            .flatten()
            .map(|(_, provider)| provider.clone())
            .collect()
    };
    // Admission closes before the first provider is asked to suspend.
    set_admission(lock_paths.iter(), Admission::Closing);
    let mut suspension = Suspension {
        files: files.to_vec(),
        lock_paths,
        started: Vec::new(),
        resumed: false,
    };
    for provider in affected {
        match provider.suspend() {
            Ok(true) => suspension.started.push(provider),
            Ok(false) => {}
            Err(error) => {
                suspension.started.push(provider);
                return Err(error);
            }
        }
    }
    Ok(suspension)
}

/// Exclusive ownership of several databases, with their local handles suspended.
pub struct FileLocks {
    locks: Vec<ExclusiveLock>,
    suspension: Suspension,
}

impl FileLocks {
    pub fn release(mut self) -> Result<()> {
        self.locks.clear();
        self.suspension.resume()
    }
}

pub fn acquire_file_locks(files: &[PathBuf], options: LockOptions) -> Result<FileLocks> {
    let suspension = suspend_data_handles(files)?;
    let mut locks = Vec::new();
    for path in &data_lock_paths(files)? {
        locks.push(acquire_file_lock(path, options)?);
    }
    Ok(FileLocks { locks, suspension })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockProbe {
    Free,
    Held,
    Unknown,
}

/// Tries the exclusive lock of an existing lock database, without creating files.
fn probe_existing(path: &Path) -> LockProbe {
    let attempt = || -> Result<LockProbe> {
        // No descriptor of its own: on POSIX, closing any descriptor of a file drops every
        // lock the process holds on it.
        let before = stat_path(path)?;
        let database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        database.busy_timeout(Duration::ZERO)?;
        let after = stat_path(path)?;
        if (before.dev, before.ino) != (after.dev, after.ino)
            || text_pragma(&database, "PRAGMA journal_mode")? != "delete"
            || sibling(path, "-wal").exists()
        {
            return Ok(LockProbe::Unknown);
        }
        database.execute_batch("BEGIN EXCLUSIVE")?;
        Ok(LockProbe::Free)
    };
    attempt().unwrap_or_else(|error| {
        if contended(&error) {
            LockProbe::Held
        } else {
            LockProbe::Unknown
        }
    })
}

/// With `read_owner`, a live owner file answers before the lock database is touched.
pub fn probe_lock_state(path: &Path, read_owner: bool) -> Result<LockProbe> {
    let lock = lock_database_path(path)?;
    let owner_path = resolve(path)?;
    let _reservation = loop {
        let mut states = states();
        match states.get(&lock) {
            Some(State::Probing) => {
                drop(states);
                thread::sleep(PROBE_WAIT);
            }
            Some(_) => return Ok(LockProbe::Held),
            None => {
                states.insert(lock.clone(), State::Probing);
                break Reservation(&lock);
            }
        }
    };
    if read_owner && let Some(owner) = lock_owner(&owner_path) {
        match owner_alive(&owner) {
            Some(true) => return Ok(LockProbe::Held),
            None => return Ok(LockProbe::Unknown),
            Some(false) => {}
        }
    }
    Ok(probe_existing(&lock))
}

struct Reservation<'a>(&'a Path);

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        states().remove(self.0);
    }
}

pub fn lock_file_identity(path: &Path) -> Result<Option<FileIdentity>> {
    match realpath_sync(path) {
        Ok(real) => {
            let info = stat_path(&real)?;
            Ok(Some(FileIdentity {
                path: real,
                dev: info.dev,
                ino: info.ino,
            }))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug)]
pub struct PauseLock {
    pub identity: FileIdentity,
    pub owner: LockOwner,
    pub probe: LockProbe,
}

fn recorded_identity(value: &JsValue) -> Option<FileIdentity> {
    let number = |key: &str| match value.get(key)? {
        JsValue::Number(x) if *x >= 0.0 && x.fract() == 0.0 => Some(*x as u64),
        _ => None,
    };
    Some(FileIdentity {
        path: PathBuf::from(string(value, "path")?),
        dev: number("dev")?,
        ino: number("ino")?,
    })
}

/// Checks a recorded pause lock against the file at its path. The inner error names the
/// disagreement, any of which preserves the pause.
pub fn inspect_pause_lock(
    expected: &Path,
    lock_value: &JsValue,
    identity_value: &JsValue,
) -> Result<std::result::Result<PauseLock, &'static str>> {
    let Some(recorded) = recorded_identity(identity_value) else {
        return Ok(Err("lock_identity_invalid"));
    };
    let stated_path = match lock_value {
        JsValue::String(text) if !text.units().is_empty() => text.to_string_lossy(),
        _ => return Ok(Err("lock_path_missing")),
    };
    let Some(current) = lock_file_identity(expected)? else {
        return Ok(Err("lock_file_missing"));
    };
    if !current.matches_recorded(&recorded) {
        return Ok(Err("lock_identity_changed"));
    }
    let Some(stated) = lock_file_identity(Path::new(&stated_path))? else {
        return Ok(Err("lock_path_missing"));
    };
    if stated != current {
        return Ok(Err("lock_path_mismatch"));
    }
    let Some(owner) = lock_owner(&current.path) else {
        return Ok(Err("lock_owner_invalid"));
    };
    let probe = probe_lock_state(&current.path, true)?;
    if lock_file_identity(expected)?.as_ref() != Some(&current) {
        return Ok(Err("lock_identity_changed"));
    }
    Ok(Ok(PauseLock {
        identity: current,
        owner,
        probe,
    }))
}

const RECORDINGS_LOCK: &str = ".agenthub.recordings.lock";

/// Recognizes the files of the lock earlier builds kept inside a recordings directory.
pub fn is_reserved_recordings_lock_name(name: &str) -> bool {
    name.strip_prefix(RECORDINGS_LOCK).is_some_and(|rest| {
        ["", ".sqlite", "-wal", "-shm", "-journal"].contains(&rest)
            || rest
                .strip_prefix(".sqlite")
                .is_some_and(|tail| ["-wal", "-shm", "-journal"].contains(&tail))
    })
}

/// Coordination lock of a recordings directory, outside every data tree and shared by all the
/// paths that reach the same directory.
pub fn recordings_lock_path(directory: &Path, memory_directory: Option<&Path>) -> Result<PathBuf> {
    let absolute = resolve(directory)?;
    let (physical, dev, ino) = match realpath_sync(&absolute) {
        Ok(real) => {
            let info = stat_path(&real)?;
            (real, info.dev, info.ino)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => (absolute, 0, 0),
        Err(error) => return Err(error.into()),
    };
    #[allow(clippy::cast_precision_loss)]
    let number = |value: u64| hub_js::format_number(value as f64);
    let key = format!(
        "{}\0{}\0{}",
        physical.to_string_lossy(),
        number(dev),
        number(ino)
    );
    let identity = hex::encode(Sha256::digest(key.as_bytes()));
    let memory = match memory_directory {
        Some(directory) => directory.to_path_buf(),
        None => match std::env::var_os("AGENTHUB_MEMORY_DIR").filter(|v| !v.is_empty()) {
            Some(directory) => PathBuf::from(directory),
            None => physical.parent().unwrap_or(&physical).join("memory"),
        },
    };
    let name = format!(
        "recordings-{}.lock",
        identity.get(..32).unwrap_or(&identity)
    );
    Ok(memory.join("backups").join(".coordination").join(name))
}

/// Lock that capture and submission hold while a snapshot waits for them.
pub fn recording_activity_path(directory: &Path, memory_directory: &Path) -> Result<PathBuf> {
    Ok(sibling(
        &recordings_lock_path(directory, Some(memory_directory))?,
        ".activity",
    ))
}
