//! `SnapshotStore`: creation, listing, verification and retention of the backups of a profile.

use super::archive::{
    extract_entry_observed, verify_observed, write_archive_observed, write_entry_observed,
};
use super::capture::{
    self, Deadline, Targets, inspect_database, is_recording_id, list_files, private_directory,
    sanitize_database, verify_version_references,
};
use super::format::{
    Compression, Entry, EntryKind, FORMAT, Manifest, is_snapshot_id, read_header, sign,
};
use super::journal::{Journal, journal_file, read_journals, write_journal};
use super::progress::{CopyMeter, Progress, SnapshotProgress};
use super::space::require_backup_space;
use super::upgrade::{UpgradeOrigin, file_sha256_observed};
use crate::backup_key::backup_auth_key;
use crate::gate::{GateOptions, GatedDatabase};
use crate::locks::{
    LockOptions, acquire_file_lock, acquire_shared_locks, lock_file_identity, lock_owner,
    recording_activity_path, recordings_lock_path,
};
use crate::log::At;
use crate::paths::MEMORY_FILE;
use crate::platform::stat_path;
use crate::process::alive;
use crate::restore::restore_pending_reason;
use crate::vault::Vault;
use crate::{Database, Error, Result, durable};
use hub_js::{JsString, JsValue, locale_compare, parse, stringify};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_CAP: u64 = 12 * 1024 * 1024 * 1024;
const KEEP: usize = 3;
const CUT_TIMEOUT: Duration = Duration::from_secs(3);
const BACKUP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const CONFIRMED_UPDATE: &str = "confirmed-update.json";
const APP_VERSION: &str = "1.0.3";
const RESTORE_STATES: [&str; 4] = [
    "restore_prepared",
    "restoring",
    "restore_complete",
    "indeterminate",
];

fn rejected(code: &str) -> Error {
    Error::rejected(code)
}

/// Resumes what a barrier paused.
pub type Resume = Box<dyn FnOnce() + Send>;

/// Pauses the writers that do not go through SQLite. A failure aborts before any copy.
pub type Barrier<'a> = Box<dyn FnOnce() -> Result<Resume> + 'a>;

#[derive(Debug, Clone, Default)]
pub struct SnapshotOptions {
    pub hub_database: Option<PathBuf>,
    pub desktop_recordings: Option<PathBuf>,
    pub app_version: Option<String>,
    pub retention_bytes: Option<u64>,
    pub cut_timeout: Option<Duration>,
    pub backup_timeout: Option<Duration>,
    /// Set while the version upgrade takes its backup.
    pub upgrade: Option<UpgradeOrigin>,
    pub progress: Progress,
}

#[derive(Default)]
pub struct CreateOptions<'a> {
    pub barrier: Option<Barrier<'a>>,
    /// Holds the lock of the originals while the cut runs.
    pub originals: Option<&'a Database>,
    pub reason: Option<&'a str>,
}

#[derive(Debug, Clone, Default)]
pub struct Retention {
    pub kept: usize,
    pub removed: Vec<String>,
    pub bytes: u64,
    pub cap: u64,
    pub excess: u64,
    pub errors: Vec<String>,
    pub quarantined: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Receipt {
    pub id: String,
    pub generation: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub created_at: String,
    pub compression: Compression,
    /// The database records and counts of the manifest.
    pub databases: JsValue,
    pub counts: JsValue,
    pub retention: Retention,
}

#[derive(Debug, Clone)]
pub struct Listed {
    pub id: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub created_at: String,
    pub header_valid: bool,
    pub verified: bool,
}

pub(super) fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}

#[allow(clippy::cast_precision_loss)]
fn number(value: u64) -> JsValue {
    JsValue::Number(value as f64)
}

pub(super) fn object(fields: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        fields
            .into_iter()
            .map(|(key, value)| (JsString::from(key), value))
            .collect(),
    )
}

fn strings(values: impl IntoIterator<Item = impl AsRef<str>>) -> JsValue {
    JsValue::Array(values.into_iter().map(|v| text(v.as_ref())).collect())
}

pub(crate) fn put(value: &mut JsValue, key: &str, next: JsValue) {
    if let JsValue::Object(fields) = value {
        let key = JsString::from(key);
        match fields.iter_mut().find(|(name, _)| *name == key) {
            Some(field) => field.1 = next,
            None => fields.push((key, next)),
        }
    }
}

fn entry_value(entry: &Entry) -> JsValue {
    object(vec![
        ("name", text(&entry.name)),
        ("kind", text(entry.kind.name())),
        ("offset", number(entry.offset.unwrap_or_default())),
        ("length", number(entry.length)),
        ("sha256", text(&entry.sha256)),
        ("raw_sha256", text(&entry.raw_sha256)),
        ("raw_bytes", number(entry.raw_bytes)),
    ])
}

/// Identity of a temporary directory and the process that made it.
pub(super) struct Owner {
    pid: u32,
    dev: String,
    ino: String,
    birth: String,
}

impl Owner {
    fn of(directory: &Path) -> Result<Self> {
        let info = fs::symlink_metadata(directory)?;
        if !info.is_dir() {
            return Err(rejected("snapshot_temp_changed"));
        }
        let identity = stat_path(directory)?;
        let birth = info
            .created()
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_nanos());
        Ok(Self {
            pid: std::process::id(),
            dev: identity.dev.to_string(),
            ino: identity.ino.to_string(),
            birth: birth.to_string(),
        })
    }

    fn fields(&self) -> Vec<(&'static str, JsValue)> {
        vec![
            ("pid", number(u64::from(self.pid))),
            ("dev", text(&self.dev)),
            ("ino", text(&self.ino)),
            ("birth", text(&self.birth)),
        ]
    }

    pub(super) fn read(value: &JsValue) -> Option<Self> {
        let string = |key: &str| match value.get(key)? {
            JsValue::String(text) => text.to_utf8(),
            _ => None,
        };
        let pid = match value.get("pid")? {
            JsValue::Number(x) if x.fract() == 0.0 && *x > 0.0 && *x <= f64::from(u32::MAX) => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let pid = *x as u32;
                pid
            }
            _ => return None,
        };
        Some(Self {
            pid,
            dev: string("dev")?,
            ino: string("ino")?,
            birth: string("birth")?,
        })
    }

    /// Whether `path` is still the directory this owner made and may be removed: by this process
    /// once finished, otherwise only when the owner is known to be gone.
    pub(super) fn may_remove(&self, path: &Path, finished: bool) -> bool {
        let released = if finished {
            self.pid == std::process::id()
        } else {
            alive(self.pid) == Some(false)
        };
        released
            && Owner::of(path).is_ok_and(|now| {
                [&now.dev, &now.ino, &now.birth]
                    .iter()
                    .all(|part| part.as_str() != "0")
                    && (now.dev, now.ino, now.birth)
                        == (self.dev.clone(), self.ino.clone(), self.birth.clone())
            })
    }
}

pub(super) fn verification_name(name: &str) -> bool {
    name.strip_prefix(".verify-").is_some_and(is_snapshot_id)
}

/// Removes a verification directory holding nothing but its owner file and database copy.
pub(super) fn remove_verification(path: &Path, finished: Option<&Owner>) -> bool {
    let attempt = || -> Option<()> {
        let name = path.file_name()?.to_str()?;
        if !verification_name(name) || !fs::symlink_metadata(path).ok()?.is_dir() {
            return None;
        }
        let recorded;
        let owner = match finished {
            Some(owner) => owner,
            None => {
                let marker = path.join(".owner.json");
                let info = stat_path(&marker).ok()?;
                let plain = fs::symlink_metadata(&marker).ok()?;
                if !plain.is_file() || info.links != 1 || plain.len() > 1024 {
                    return None;
                }
                let value = parse(&fs::read_to_string(&marker).ok()?).ok()?;
                if value.get("name") != Some(&text(name)) {
                    return None;
                }
                recorded = Owner::read(&value)?;
                &recorded
            }
        };
        if !owner.may_remove(path, finished.is_some()) {
            return None;
        }
        for entry in fs::read_dir(path).ok()? {
            let entry = entry.ok()?;
            let known = [".owner.json", "database"]
                .iter()
                .any(|known| entry.file_name() == *known);
            if !known
                || !entry.file_type().ok()?.is_file()
                || stat_path(&entry.path()).ok()?.links != 1
            {
                return None;
            }
        }
        fs::remove_dir_all(path).ok()?;
        durable::sync_directory(path.parent()?).ok()
    };
    attempt().is_some()
}

pub(super) struct PauseGuard {
    pub(super) finalized: Vec<String>,
    release: Option<Resume>,
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

struct Captured {
    manifest: JsValue,
    compression: Compression,
}

/// Serializes the operations on the backups of a data directory across processes.
pub(super) fn with_snapshot_lock<T>(
    directory: &Path,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let backups = directory.join("backups");
    private_directory(&backups, true)?;
    let _lock = acquire_file_lock(&backups.join(".snapshot.lock"), LockOptions::default())?;
    work()
}

#[derive(Debug)]
pub struct SnapshotStore {
    pub(super) directory: PathBuf,
    vault: PathBuf,
    pub(super) targets: Targets,
    options: SnapshotOptions,
}

impl SnapshotStore {
    /// `vault` is the directory of the secrets of the profile.
    pub fn new(directory: &Path, vault: &Path, options: SnapshotOptions) -> Self {
        let hub_db = options
            .hub_database
            .clone()
            .or_else(|| std::env::var_os("AGENTHUB_DATABASE_PATH").map(PathBuf::from))
            .unwrap_or_else(|| directory.parent().unwrap_or(directory).join("hub.db"));
        let targets = Targets {
            memory_db: directory.join(MEMORY_FILE),
            decisions_db: directory.join("decisions.sqlite"),
            hub_db,
            originals: directory.join("originals"),
            recordings: directory.join("recordings"),
            desktop_recordings: options.desktop_recordings.clone(),
        };
        Self {
            directory: directory.to_path_buf(),
            vault: vault.to_path_buf(),
            targets,
            options,
        }
    }

    pub fn targets(&self) -> &Targets {
        &self.targets
    }

    pub(super) fn progress(&self) -> &Progress {
        &self.options.progress
    }

    pub(super) fn space_entry(&self) {
        self.progress().emit(SnapshotProgress::SpaceEntry);
    }

    pub(super) fn backups(&self) -> PathBuf {
        self.directory.join("backups")
    }

    pub(super) fn vault(&self) -> Vault {
        Vault::new(&self.vault)
    }

    pub(super) fn locked<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        with_snapshot_lock(&self.directory, work)
    }

    /// Takes the memory database of the next backups from `file`, the private copy the upgrade
    /// works on.
    pub fn set_memory_database(&mut self, file: PathBuf) {
        self.targets.memory_db = file;
    }

    /// Changes what the next backups record about the upgrade.
    pub fn set_upgrade(&mut self, upgrade: Option<UpgradeOrigin>) {
        self.options.upgrade = upgrade;
    }

    pub fn create(&self, options: CreateOptions<'_>) -> Result<Receipt> {
        let created = self.locked(|| {
            let _data = acquire_shared_locks(&self.targets.databases(), LockOptions::default())?;
            self.create_locked(options)
        });
        created.map_err(|error| match error {
            Error::Io(cause) if cause.kind() == ErrorKind::StorageFull => {
                Error::Space { missing_mib: None }
            }
            cause if cause.sqlite_code() == Some(13) => Error::Space { missing_mib: None },
            cause => cause,
        })
    }

    fn create_locked(&self, options: CreateOptions<'_>) -> Result<Receipt> {
        if restore_pending_reason(&self.directory)?.is_some() {
            return Err(rejected("snapshot_restore_pending"));
        }
        let upgrade = self.options.upgrade.as_ref();
        // A second migration may fail without leaving a public backup: its backup stays beside
        // the memory database it was taken from, under the locks of the real profile.
        let root = upgrade
            .filter(|upgrade| upgrade.parent.is_some())
            .and_then(|_| self.targets.memory_db.parent())
            .map_or_else(|| self.directory.clone(), Path::to_path_buf);
        let backups = root.join("backups");
        private_directory(&backups, true)?;
        let upgrading = options.reason == Some("upgrade-v1");
        let mut roots = vec![
            self.targets.originals.clone(),
            self.targets.recordings.clone(),
        ];
        roots.extend(self.targets.desktop_recordings.clone());
        let databases = self.targets.databases();
        require_backup_space(&backups, &databases, &roots, 0, &|| self.space_entry())?;
        let id = uuid::Uuid::new_v4().to_string();
        let generation = uuid::Uuid::new_v4().to_string();
        let created_at = capture::now();
        let target = backups.join(format!("{id}.ahb"));
        let path_text = target.to_string_lossy().into_owned();
        let mut journal = object(vec![
            ("generation", text(&generation)),
            ("backup_id", text(&id)),
            ("state", text("preparing")),
            ("snapshot", text(&path_text)),
        ]);
        if let Some(reason) = options.reason {
            put(&mut journal, "reason", text(reason));
        }
        put(&mut journal, "updated_at", text(&created_at));
        write_journal(&root, &journal)?;
        let temp = backups.join(format!(".tmp-{generation}"));
        private_directory(&temp, false)?;
        let mut owner = None;
        let outcome = (|| {
            let made = Owner::of(&temp)?;
            put(&mut journal, "capture_owner", object(made.fields()));
            owner = Some(made);
            write_journal(&root, &journal)?;
            let captured = self.capture(&temp, &id, &generation, &created_at, options)?;
            let partial = temp.join(format!("{id}.ahb.tmp"));
            let payload = temp.join("payload.bin");
            write_archive_observed(&payload, &partial, &captured.manifest, self.progress())?;
            if upgrading {
                self.progress().emit(SnapshotProgress::VerifyArchive);
                self.verify_good(&partial)?;
                // The verified generation and its signed origin are recorded before the rename.
                put(&mut journal, "manifest", captured.manifest.clone());
                write_journal(&root, &journal)?;
            } else {
                verify_observed(&self.vault(), &partial, true, self.progress())?;
            }
            durable::rename(&partial, &target)?;
            durable::sync_directory(&backups)?;
            put(&mut journal, "state", text("published"));
            put(&mut journal, "manifest", captured.manifest.clone());
            put(&mut journal, "updated_at", text(&capture::now()));
            write_journal(&root, &journal)?;
            Ok::<_, Error>(captured)
        })();
        let published_upgrade = journal
            .get("manifest")
            .is_some_and(|manifest| manifest.get("upgrade").is_some())
            && target.exists();
        // A published archive keeps its journal, for the next start to recover it.
        if let Err(error) = &outcome
            && !published_upgrade
        {
            put(&mut journal, "state", text("failed"));
            put(&mut journal, "error", text(&error.to_string()));
            put(&mut journal, "updated_at", text(&capture::now()));
            // The original failure is the one reported.
            let _ = write_journal(&root, &journal);
        }
        let retention = outcome.as_ref().ok().map(|_| {
            let rotated = if upgrading {
                self.measure(&backups)
            } else {
                self.rotate_locked()
            };
            rotated.unwrap_or_else(|error| Retention {
                kept: 1,
                cap: self.cap(),
                errors: vec![error.to_string()],
                ..Retention::default()
            })
        });
        if owner.is_some_and(|owner| owner.may_remove(&temp, true)) {
            let _ = fs::remove_dir_all(&temp);
        }
        let captured = outcome?;
        let field = |key: &str| captured.manifest.get(key).cloned().unwrap_or(JsValue::Null);
        Ok(Receipt {
            id,
            generation,
            bytes: fs::metadata(&target)?.len(),
            path: target,
            created_at,
            compression: captured.compression,
            databases: field("databases"),
            counts: field("counts"),
            retention: retention.unwrap_or_default(),
        })
    }

    /// What the upgrade reports instead of rotating: it keeps every earlier archive.
    fn measure(&self, backups: &Path) -> Result<Retention> {
        let (mut kept, mut bytes) = (0, 0);
        for entry in fs::read_dir(backups)? {
            let entry = entry?;
            if !entry.file_name().to_string_lossy().ends_with(".ahb") {
                continue;
            }
            let info = fs::symlink_metadata(entry.path())?;
            if info.is_file() {
                kept += 1;
                bytes += info.len();
            }
        }
        Ok(Retention {
            kept,
            bytes,
            cap: self.cap(),
            excess: bytes.saturating_sub(self.cap()),
            ..Retention::default()
        })
    }

    /// Asks the desktop recorder to finish its writes, or takes the finished recordings when no
    /// recording is running.
    pub(super) fn pause_desktop_recordings(&self, generation: &str) -> Result<PauseGuard> {
        let Some(directory) = self.targets.desktop_recordings.clone() else {
            return Ok(PauseGuard {
                finalized: Vec::new(),
                release: None,
            });
        };
        private_directory(&directory, true)?;
        let activity = recording_activity_path(&directory, &self.directory)?;
        let short = LockOptions {
            timeout: Duration::from_millis(50),
            ..LockOptions::default()
        };
        match acquire_file_lock(&activity, short) {
            Ok(idle) => {
                let mut finalized = Vec::new();
                for entry in fs::read_dir(&directory)? {
                    let entry = entry?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !entry.file_type()?.is_dir() || !is_recording_id(&name) {
                        continue;
                    }
                    let meta = entry.path().join("meta.json");
                    if !fs::symlink_metadata(&meta).is_ok_and(|info| info.is_file()) {
                        continue;
                    }
                    let data = fs::read_to_string(&meta).ok().and_then(|t| parse(&t).ok());
                    let ended = data.as_ref().and_then(|data| data.get("ended_at"));
                    if ended.is_some_and(|value| match value {
                        JsValue::Null | JsValue::Bool(false) => false,
                        JsValue::Number(x) => *x != 0.0,
                        JsValue::String(text) => !text.units().is_empty(),
                        _ => true,
                    }) {
                        finalized.push(name);
                    }
                }
                finalized.sort();
                return Ok(PauseGuard {
                    finalized,
                    release: Some(Box::new(move || drop(idle))),
                });
            }
            Err(error) if error.to_string() == "snapshot_lock_timeout" => {}
            Err(error) => return Err(error),
        }
        self.request_pause(&directory, generation)
    }

    fn request_pause(&self, directory: &Path, generation: &str) -> Result<PauseGuard> {
        let capture_lock = self.backups().join(format!(".capture-{generation}.lock"));
        let held = acquire_file_lock(&capture_lock, LockOptions::default())?;
        let marker = directory.join(format!(".backup-pause-{generation}"));
        let ack = directory.join(format!(".backup-paused-{generation}"));
        let owner = lock_owner(&capture_lock);
        let identity = lock_file_identity(&capture_lock)?;
        let (Some(owner), Some(identity)) = (owner, identity) else {
            return Err(rejected("desktop_recordings_pause_owner_missing"));
        };
        let recordings = recordings_lock_path(directory, Some(&self.directory))?;
        {
            let _recordings = acquire_file_lock(&recordings, LockOptions::default())?;
            let locked = text(&identity.path.to_string_lossy());
            #[allow(clippy::cast_precision_loss)]
            let (dev, ino) = (identity.dev as f64, identity.ino as f64);
            let record = object(vec![
                ("pid", number(u64::from(std::process::id()))),
                ("generation", text(generation)),
                ("at", text(&capture::now())),
                ("lock", locked.clone()),
                (
                    "lock_identity",
                    object(vec![
                        ("path", locked),
                        ("dev", JsValue::Number(dev)),
                        ("ino", JsValue::Number(ino)),
                    ]),
                ),
                (
                    "owner",
                    object(vec![
                        ("pid", number(u64::from(owner.pid))),
                        ("started", text(&owner.started)),
                        ("token", text(&owner.token)),
                    ]),
                ),
            ]);
            durable::create_new(&marker)?.write_all(stringify(&record).as_bytes())?;
        }
        let remove = {
            let (marker, ack) = (marker.clone(), ack.clone());
            move || {
                if let Ok(_recordings) = acquire_file_lock(&recordings, LockOptions::default()) {
                    let _ = fs::remove_file(&marker);
                    let _ = fs::remove_file(&ack);
                }
            }
        };
        let deadline = Instant::now() + CUT_TIMEOUT;
        while Instant::now() < deadline {
            if ack.exists() {
                let data = fs::read_to_string(&ack).ok().and_then(|t| parse(&t).ok());
                let finalized = data
                    .as_ref()
                    .filter(|data| data.get("generation") == Some(&text(generation)))
                    .and_then(|data| match data.get("finalized") {
                        Some(JsValue::Array(ids)) => ids
                            .iter()
                            .map(|id| match id {
                                JsValue::String(id) => {
                                    id.to_utf8().filter(|id| is_recording_id(id))
                                }
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>(),
                        _ => None,
                    });
                let Some(listed) = finalized else {
                    remove();
                    return Err(rejected("desktop_recordings_pause_invalid"));
                };
                let mut finalized: Vec<String> = Vec::new();
                for id in listed {
                    if !finalized.contains(&id) {
                        finalized.push(id);
                    }
                }
                return Ok(PauseGuard {
                    finalized,
                    release: Some(Box::new(move || {
                        remove();
                        drop(held);
                    })),
                });
            }
            thread::sleep(Duration::from_millis(25));
        }
        remove();
        Err(rejected("desktop_recordings_pause_unconfirmed"))
    }

    fn capture(
        &self,
        temp: &Path,
        id: &str,
        generation: &str,
        created_at: &str,
        options: CreateOptions<'_>,
    ) -> Result<Captured> {
        let compression = Compression::Zstd;
        let mut payload = durable::create_new(&temp.join("payload.bin"))?;
        let pause = self.pause_desktop_recordings(generation)?;
        let resume = PauseGuard {
            finalized: Vec::new(),
            release: options.barrier.map(|barrier| barrier()).transpose()?,
        };
        let whole = Deadline::new(
            self.options.backup_timeout.unwrap_or(BACKUP_TIMEOUT),
            "snapshot_backup_timeout",
        );
        let cut_deadline = Deadline::new(
            self.options.cut_timeout.unwrap_or(CUT_TIMEOUT),
            "snapshot_cut_timeout",
        );
        let meter = CopyMeter::new(self.progress());
        let take = || {
            let cut = capture::cut(&self.targets, temp, &pause.finalized, cut_deadline, &meter);
            cut.map_err(|error| {
                // A writer that outlasts the busy timeout has outlasted the cut.
                if error.is_busy() {
                    rejected("snapshot_cut_timeout")
                } else {
                    error
                }
            })
        };
        let mut cut = match options.originals {
            Some(database) => database.with_originals(take)?,
            None => take()?,
        };
        drop(resume);
        drop(pause);
        let copies = cut.backup(temp, whole, &meter)?;
        meter.finish();
        let mut entries: Vec<Entry> = Vec::new();
        let mut archived = 0;
        let mut read = |bytes| {
            archived += bytes;
            self.progress()
                .emit(SnapshotProgress::ArchiveProgress(archived));
        };
        let mut databases = Vec::new();
        let mut offset = 0;
        let mut memory = None;
        let mut auxiliary: Vec<(&str, JsValue)> = Vec::new();
        for copy in &copies {
            whole.check()?;
            // Hashed before sanitizing, which may change bytes of an identical source.
            if self.options.upgrade.is_some() && copy.name != "memory.sqlite" {
                let hash = file_sha256_observed(&copy.path, self.progress())?;
                auxiliary.push((copy.name, text(&hash)));
            }
            sanitize_database(&copy.path)?;
            if copy.name == "memory.sqlite" {
                let inspected = SnapshotProgress::InspectCopy(&copy.path);
                self.progress().emit(inspected);
            }
            let info = inspect_database(&copy.path)?;
            let name = format!("databases/{}", copy.name);
            let kind = EntryKind::Database;
            let entry =
                write_entry_observed(&mut payload, &name, kind, offset, &copy.path, &mut read)?;
            offset += entry.length;
            let mut record = vec![
                ("name", text(copy.name)),
                ("entry", text(&entry.name)),
                ("sha256", text(&entry.sha256)),
                ("bytes", number(entry.length)),
                ("raw_sha256", text(&entry.raw_sha256)),
            ];
            record.extend(info.fields(&copy.journal_mode));
            databases.push(object(record));
            entries.push(entry);
            if copy.name == "memory.sqlite" {
                memory = Some((copy.path.clone(), info));
            }
        }
        for clone in &cut.clones {
            let kind = if clone.original {
                EntryKind::Original
            } else {
                EntryKind::Recording
            };
            for file in list_files(&clone.root)? {
                whole.check()?;
                let relative = file
                    .strip_prefix(&clone.root)
                    .map_err(|_| rejected("snapshot_path_escape"))?;
                let parts: Vec<_> = relative
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy())
                    .collect();
                let name = format!("{}/{}", clone.prefix, parts.join("/"));
                let entry =
                    write_entry_observed(&mut payload, &name, kind, offset, &file, &mut read)?;
                offset += entry.length;
                entries.push(entry);
            }
        }
        payload.sync_all()?;
        let Some((memory_path, memory)) = memory else {
            return Err(rejected("snapshot_manifest_invalid"));
        };
        let originals: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Original)
            .map(|entry| entry.name.as_str())
            .collect();
        let raw_total = entries.iter().map(|entry| entry.raw_bytes).sum();
        let app_version = self.options.app_version.as_deref().unwrap_or(APP_VERSION);
        let mut manifest = object(vec![
            ("format", text(FORMAT)),
            ("version", number(1)),
            ("id", text(id)),
            ("generation", text(generation)),
            ("created_at", text(created_at)),
            ("app_version", text(app_version)),
            ("sqlite_version", text(&memory.sqlite_version)),
            ("compression", text(compression.name())),
            ("directories", strings(cut.clones.iter().map(|c| c.prefix))),
            (
                "entries",
                JsValue::Array(entries.iter().map(entry_value).collect()),
            ),
            ("databases", JsValue::Array(databases)),
            ("counts", memory.counts_value()),
            ("total_bytes", number(offset)),
            ("total_uncompressed", number(raw_total)),
        ]);
        if !cut.absent_databases.is_empty() {
            let absent = strings(&cut.absent_databases);
            put(&mut manifest, "absent_databases", absent);
        }
        if !cut.excluded_recordings.is_empty() {
            let excluded = strings(&cut.excluded_recordings);
            put(&mut manifest, "excluded_recordings", excluded);
        }
        if let Some(upgrade) = &self.options.upgrade {
            let mut record = vec![
                ("source", text(&upgrade.source)),
                ("attempt", text(&upgrade.attempt)),
            ];
            if let Some(parent) = &upgrade.parent {
                record.push(("parent", text(parent)));
            }
            record.push(("auxiliary", object(auxiliary)));
            put(&mut manifest, "upgrade", object(record));
        }
        let key = backup_auth_key(&self.vault(), true)?
            .ok_or_else(|| rejected("snapshot_auth_key_unavailable"))?;
        let source = if key.generation.starts_with("local_") {
            "vault"
        } else if key.generation == "env" {
            "env"
        } else {
            "keychain"
        };
        let signing = object(vec![
            ("source", text(source)),
            ("id", text(&key.generation)),
        ]);
        put(&mut manifest, "signing_key", signing);
        let auth = object(vec![
            ("algorithm", text("hmac-sha256")),
            ("value", text(&sign(&manifest, &key.key)?)),
            ("key_id", text(&key.generation)),
        ]);
        put(&mut manifest, "auth", auth);
        verify_version_references(&memory_path, &originals)?;
        Ok(Captured {
            manifest,
            compression,
        })
    }

    /// Signature and hashes with the keys of this installation, reporting the bytes read.
    pub(crate) fn verify(&self, path: &Path) -> Result<Manifest> {
        verify_observed(&self.vault(), path, true, self.progress())
    }

    /// Signature and hashes, then an extraction and integrity check of every database.
    pub fn verify_good(&self, path: &Path) -> Result<Manifest> {
        self.verify_good_checked(path, false)
    }

    /// `verify_good` that, with `check_space`, also requires room for each extracted database and
    /// reports its inspection.
    pub(super) fn verify_good_checked(&self, path: &Path, check_space: bool) -> Result<Manifest> {
        let manifest = verify_observed(&self.vault(), path, true, self.progress())?;
        let originals: Vec<&str> = manifest
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Original)
            .map(|entry| entry.name.as_str())
            .collect();
        let mut archive = File::open(path)?;
        for database in &manifest.databases {
            let entry = manifest
                .entries
                .iter()
                .find(|entry| entry.name == database.entry)
                .ok_or_else(|| rejected("snapshot_manifest_invalid"))?;
            let name = format!(".verify-{}", uuid::Uuid::new_v4());
            let work = self.backups().join(&name);
            private_directory(&work, false)?;
            let owner = Owner::of(&work)?;
            let checked = (|| {
                let mut record = vec![("name", text(&name))];
                record.extend(owner.fields());
                let mut marker = durable::create_new(&work.join(".owner.json"))?;
                marker.write_all(stringify(&object(record)).as_bytes())?;
                marker.sync_all()?;
                durable::sync_directory(&work)?;
                let copy = work.join("database");
                if check_space {
                    let reserve = u128::from(entry.raw_bytes);
                    require_backup_space(&self.directory, &[], &[], reserve, &|| {})?;
                }
                extract_entry_observed(&mut archive, &manifest, entry, &copy, self.progress())?;
                if check_space {
                    self.progress().emit(SnapshotProgress::InspectCopy(&copy));
                }
                let info = inspect_database(&copy)?;
                let expected = database.record.get("counts").unwrap_or(&JsValue::Null);
                if info.quick_check != "ok"
                    || info.foreign_key_check != 0
                    || !info.matches_counts(expected)
                {
                    return Err(rejected("snapshot_restore_integrity_failed"));
                }
                if database.name == "memory.sqlite" {
                    verify_version_references(&copy, &originals)?;
                }
                Ok(())
            })();
            remove_verification(&work, Some(&owner));
            checked?;
        }
        Ok(manifest)
    }

    pub fn list(&self) -> Result<Vec<Listed>> {
        self.list_verified()
    }

    fn list_verified(&self) -> Result<Vec<Listed>> {
        let backups = self.backups();
        let entries = match fs::read_dir(&backups) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).at(&backups),
        };
        let mut names = Vec::new();
        for entry in entries {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".ahb") {
                names.push((name.clone(), stem.to_owned()));
            }
        }
        names.sort();
        let mut listed = Vec::new();
        for (name, stem) in names {
            let mut item = Listed {
                id: stem,
                path: self.backups().join(name),
                bytes: 0,
                created_at: String::new(),
                header_valid: false,
                verified: false,
            };
            // A backup that fails any check stays listed as not verified.
            let _ = (|| -> Result<()> {
                let info = fs::symlink_metadata(&item.path)?;
                if !info.is_file() {
                    return Err(rejected("snapshot_format_invalid"));
                }
                item.bytes = info.len();
                let manifest = read_header(&mut File::open(&item.path)?)?;
                item.header_valid = true;
                item.id = manifest.id;
                item.created_at = manifest.created_at;
                self.verify_good(&item.path)?;
                item.verified = true;
                Ok(())
            })();
            listed.push(item);
        }
        listed.sort_by(|a, b| locale_compare(&b.created_at, &a.created_at));
        Ok(listed)
    }

    /// Records that the update taken after this backup was confirmed.
    pub fn confirm_update(&self, id: &str) -> Result<()> {
        self.locked(|| {
            let unknown = || rejected("update_backup_unknown");
            let journal = read_journals(&self.directory)?
                .into_iter()
                .find(|journal| {
                    journal.state == "published"
                        && journal.text("reason").as_deref() == Some("update")
                        && journal.backup_id == id
                })
                .filter(|_| is_snapshot_id(id))
                .ok_or_else(unknown)?;
            let path = self.backups().join(format!("{id}.ahb"));
            if !fs::symlink_metadata(&path)?.is_file() {
                return Err(rejected("update_backup_missing"));
            }
            let manifest = read_header(&mut File::open(&path)?)?;
            if manifest.id != id || manifest.generation != journal.generation {
                return Err(rejected("update_backup_changed"));
            }
            let record = object(vec![
                ("version", number(1)),
                ("id", text(id)),
                ("generation", text(&manifest.generation)),
            ]);
            durable::publish(
                &self.backups().join(CONFIRMED_UPDATE),
                stringify(&record).as_bytes(),
            )
        })
    }

    pub fn rotate(&self) -> Result<Retention> {
        self.locked(|| {
            let _data = acquire_shared_locks(&self.targets.databases(), LockOptions::default())?;
            self.rotate_locked()
        })
    }

    fn cap(&self) -> u64 {
        self.options.retention_bytes.unwrap_or(DEFAULT_CAP)
    }

    /// The archives retention must not remove, whatever their age.
    fn protected(&self, journals: &[Journal], verified: &[Listed]) -> Result<HashSet<PathBuf>> {
        let backups = self.backups();
        let archive = |id: &str| backups.join(format!("{id}.ahb"));
        let mut updates: Vec<&Journal> = journals
            .iter()
            .filter(|journal| {
                journal.state == "published"
                    && journal.text("reason").as_deref() == Some("update")
                    && journal.text("snapshot").is_some_and(|s| !s.is_empty())
            })
            .collect();
        updates.sort_by(|a, b| {
            let at = |j: &Journal| j.text("updated_at").unwrap_or_default();
            locale_compare(&at(b), &at(a))
        });
        let mut protected = HashSet::new();
        protected.extend(
            updates
                .first()
                .and_then(|j| j.text("snapshot"))
                .map(PathBuf::from),
        );
        // Backups of the version upgrade share one expiry; only its retirement removes them.
        for journal in journals {
            let upgrade = journal.text("reason").as_deref() == Some("upgrade-v1");
            let checked_upgrade = verified.iter().any(|item| {
                item.id == journal.backup_id
                    && item.path == archive(&journal.backup_id)
                    && read_upgrade(&item.path)
            });
            if upgrade || checked_upgrade {
                protected.insert(archive(&journal.backup_id));
            }
        }
        let confirmed = (|| {
            let path = backups.join(CONFIRMED_UPDATE);
            if !fs::symlink_metadata(&path).ok()?.is_file() {
                return None;
            }
            let record = parse(&fs::read_to_string(&path).ok()?).ok()?;
            let found = updates.iter().find(|journal| {
                record.get("id") == Some(&text(&journal.backup_id))
                    && record.get("generation") == Some(&text(&journal.generation))
            })?;
            let valid = record.get("version") == Some(&number(1))
                && fs::symlink_metadata(archive(&found.backup_id))
                    .ok()?
                    .is_file();
            valid.then(|| found.backup_id.clone())
        })();
        // Without durable evidence every update backup stays.
        for journal in &updates {
            if confirmed.as_ref().is_none_or(|id| *id == journal.backup_id) {
                protected.insert(archive(&journal.backup_id));
            }
        }
        protected.extend(self.applied_update()?.map(|id| archive(&id)));
        Ok(protected)
    }

    /// Backup of the last update the Hub recorded as applied.
    fn applied_update(&self) -> Result<Option<String>> {
        if !self.targets.memory_db.exists() {
            return Ok(None);
        }
        let options = GateOptions {
            read_only: true,
            ..GateOptions::default()
        };
        let gated = GatedDatabase::open(&self.targets.memory_db, options)?;
        let db = gated.connection()?;
        let present = db
            .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='hub_stops'")?
            .exists([])?;
        if !present {
            return Ok(None);
        }
        let mut statement = db.prepare(
            "SELECT backup_id FROM hub_stops WHERE reason='update' AND state='applied' \
             AND backup_id IS NOT NULL ORDER BY updated_at DESC LIMIT 1",
        )?;
        let mut rows = statement.query([])?;
        Ok(match rows.next()? {
            Some(row) => row
                .get::<_, String>(0)
                .ok()
                .filter(|id| id.len() == 36)
                .filter(|id| {
                    id.bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
                }),
            None => None,
        })
    }

    fn rotate_locked(&self) -> Result<Retention> {
        let cap = self.cap();
        let listed = self.list_verified()?;
        let journals = read_journals(&self.directory)?;
        let verified: Vec<Listed> = listed.iter().filter(|i| i.verified).cloned().collect();
        let mut keep: HashSet<PathBuf> =
            verified.iter().take(KEEP).map(|i| i.path.clone()).collect();
        keep.extend(self.protected(&journals, &verified)?);
        let restoring = |journal: &&Journal| RESTORE_STATES.contains(&journal.state.as_str());
        keep.extend(
            journals
                .iter()
                .filter(restoring)
                .filter_map(|j| j.text("snapshot"))
                .map(PathBuf::from),
        );
        let published: HashSet<&str> = journals
            .iter()
            .filter(|journal| journal.state == "published")
            .map(|journal| journal.backup_id.as_str())
            .collect();
        let mut removed = Vec::new();
        let mut errors = Vec::new();
        for item in &listed {
            if !published.contains(item.id.as_str())
                || item.path != self.backups().join(format!("{}.ahb", item.id))
            {
                keep.insert(item.path.clone());
            }
            if keep.contains(&item.path) {
                continue;
            }
            if !item.verified {
                errors.push(format!("No se pudo verificar {}; se conserva", item.id));
                continue;
            }
            match fs::remove_file(&item.path) {
                Ok(()) => removed.push(item.id.clone()),
                Err(error) if error.kind() == ErrorKind::NotFound => removed.push(item.id.clone()),
                Err(error) => errors.push(format!("{}: {error}", item.id)),
            }
        }
        let bytes = verified
            .iter()
            .filter(|item| keep.contains(&item.path))
            .map(|item| item.bytes)
            .sum::<u64>();
        let mut protected_names = HashSet::new();
        for journal in journals.iter().filter(restoring) {
            for prefix in [".restore-", ".rollback-", ".tmp-"] {
                protected_names.insert(format!("{prefix}{}", journal.generation));
            }
            if let Some(snapshot) = journal.text("snapshot")
                && let Some(name) = Path::new(&snapshot).file_name()
            {
                protected_names.insert(name.to_string_lossy().into_owned());
            }
        }
        Ok(Retention {
            kept: keep.len(),
            removed,
            bytes,
            cap,
            excess: bytes.saturating_sub(cap),
            errors,
            quarantined: self.quarantine_temps(&protected_names)?,
        })
    }

    /// Moves abandoned temporaries aside. Nothing in quarantine is purged.
    fn quarantine_temps(&self, protected: &HashSet<String>) -> Result<Vec<PathBuf>> {
        let backups = self.backups();
        let mut moved = Vec::new();
        if !backups.exists() {
            return Ok(moved);
        }
        let quarantine = backups.join("quarantine");
        let prefixes = [".tmp-", ".verify-", ".restore-", ".rollback-"];
        for entry in fs::read_dir(&backups)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            let temporary = name.ends_with(".tmp") || prefixes.iter().any(|p| name.starts_with(p));
            if !temporary || protected.contains(&name) || name.ends_with(".json.tmp") {
                continue;
            }
            let path = backups.join(&name);
            if verification_name(&name) {
                remove_verification(&path, None);
                continue;
            }
            let Ok(info) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !(info.is_file() || info.is_dir()) || !owned_and_old(&info) {
                continue;
            }
            private_directory(&quarantine, true)?;
            let millis = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis());
            let target = quarantine.join(format!("{millis}-{name}"));
            durable::rename(&path, &target)?;
            moved.push(target);
        }
        Ok(moved)
    }

    /// Journals of the profile, in file name order.
    pub fn journals(&self) -> Result<Vec<Journal>> {
        read_journals(&self.directory)
    }

    pub fn journal_path(&self, generation: &str) -> PathBuf {
        journal_file(&self.directory, generation)
    }
}

fn read_upgrade(path: &Path) -> bool {
    let single = stat_path(path).is_ok_and(|info| info.links == 1);
    single
        && File::open(path)
            .ok()
            .and_then(|mut file| read_header(&mut file).ok())
            .is_some_and(|m| m.value.get("upgrade").is_some_and(|u| *u != JsValue::Null))
}

/// Last modified over a day ago and, where the system has users, owned by this one.
fn owned_and_old(info: &fs::Metadata) -> bool {
    #[cfg(unix)]
    if !crate::platform::owned_by_caller(info) {
        return false;
    }
    info.modified()
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age >= Duration::from_secs(24 * 3600))
}
