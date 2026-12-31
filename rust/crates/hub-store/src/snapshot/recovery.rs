//! Startup recovery: discards interrupted captures and completes or rolls back a staged restore
//! before any service opens a database.

use super::capture::{self, inspect_database};
use super::format::{self, is_authentic, is_snapshot_id};
use super::journal::{Journal, journal_file, read_journals, write_journal};
use super::plan::{
    Component, DATABASES, DIRECTORIES, Destination, Generation, Inventory, directory_generation,
    directory_matches, exists, file_generation, hash_file, holds_recordings, prefix,
};
use super::prepare::{assert_reserved_locks_free, retire_reserved_locks, verify_staged};
use super::reconcile::reconcile_restored_memory;
use super::sequences::{apply_sequence_floor, checkpoint};
use super::store::{SnapshotStore, object, put, remove_verification, text, verification_name};
use super::warnings::{Diagnostics, busy, field, identity, spread};
use crate::backup_key::backup_auth_keys;
use crate::locks::{
    Admission, LockOptions, LockProbe, acquire_file_lock, acquire_file_locks, acquire_shared_locks,
    admission_for_lock, data_lock_paths, inspect_pause_lock, is_reserved_recordings_lock_name,
    lock_owner, probe_lock_state, recordings_lock_path,
};
use crate::log::At;
use crate::process::alive;
use crate::restore::{
    clear_restore_markers, remove_restore_marker, restore_marker_path, restore_pending_reason,
    write_restore_markers,
};
use crate::secret::Secret;
use crate::{Error, Result, durable};
use hub_js::{JsValue, parse};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SAVING: &str = "directory";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    None,
    Discarded,
    Restored,
}

#[derive(Debug, Clone)]
pub struct Recovery {
    pub action: RecoveryAction,
    /// Visible warnings, as stored.
    pub warnings: Vec<JsValue>,
    /// `legacy_recordings_lock_busy` when an earlier recorder blocks the recovery.
    pub error: Option<String>,
}

fn rejected(code: impl Into<String>) -> Error {
    Error::Rejected {
        code: code.into(),
        status: 409,
    }
}

#[allow(clippy::cast_precision_loss)]
fn number(value: u64) -> JsValue {
    JsValue::Number(value as f64)
}

fn state_of(journal: &JsValue) -> String {
    field(journal, "state").unwrap_or_default()
}

fn generation_of(journal: &JsValue) -> String {
    field(journal, "generation").unwrap_or_default()
}

fn set_state(journal: &mut JsValue, state: &str, error: Option<&str>) {
    put(journal, "state", text(state));
    if let Some(error) = error {
        put(journal, "error", text(error));
    }
    put(journal, "updated_at", text(&capture::now()));
}

/// Sets one key of an object property, creating it.
fn put_in(journal: &mut JsValue, name: &str, key: &str, value: JsValue) {
    let mut next = journal
        .get(name)
        .cloned()
        .unwrap_or_else(|| object(Vec::new()));
    put(&mut next, key, value);
    put(journal, name, next);
}

struct Targets {
    databases: [PathBuf; 3],
    trees: [Option<PathBuf>; 3],
}

impl Targets {
    fn of(journal: &JsValue) -> Result<Self> {
        let targets = journal
            .get("targets")
            .ok_or_else(|| rejected("snapshot_restore_pending"))?;
        let path = |key: &str| field(targets, key).map(PathBuf::from);
        let database = |key: &str| path(key).ok_or_else(|| rejected("snapshot_restore_pending"));
        Ok(Self {
            databases: [
                database("memoryDb")?,
                database("hubDb")?,
                database("decisionsDb")?,
            ],
            trees: [
                path("originals"),
                path("recordings"),
                path("desktopRecordings"),
            ],
        })
    }

    fn databases(&self) -> impl Iterator<Item = (&'static str, &'static str, &Path)> {
        DATABASES
            .iter()
            .zip(&self.databases)
            .map(|((key, name), path)| (*key, *name, path.as_path()))
    }

    fn trees(&self) -> impl Iterator<Item = (&'static str, Option<&Path>)> {
        DIRECTORIES
            .into_iter()
            .zip(&self.trees)
            .map(|(key, path)| (key, path.as_deref()))
    }
}

fn destination(journal: &JsValue, key: &str) -> Option<Destination> {
    let found = journal.get("restore_plan")?.get("destinations")?.get(key)?;
    Some(Destination::from_value(found))
}

fn planned(journal: &JsValue) -> bool {
    journal.get("restore_plan").is_some()
}

fn final_hash(journal: &JsValue, key: &str) -> Option<String> {
    field(journal.get("restore_final_hashes")?, key)
}

fn final_directory(journal: &JsValue, key: &str) -> Option<(bool, Inventory)> {
    let found = journal.get("restore_final_directories")?.get(key)?;
    let inventory = Inventory::from_value(found.get("inventory")?)?;
    Some((
        found.get("existed") == Some(&JsValue::Bool(true)),
        inventory,
    ))
}

fn remove_tree_or_file(path: &Path) -> Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(info) if info.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    durable::crash_point();
    match removed {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("."))
}

fn sync_file(path: &Path) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(cfg!(windows));
    options.open(path)?.sync_all()?;
    Ok(())
}

/// Every file, then every directory bottom-up, before a tree is published.
fn sync_tree(directory: &Path) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            sync_file(&entry.path())?;
        } else {
            return Err(rejected("snapshot_restore_unexpected_entry"));
        }
    }
    durable::sync_directory(directory)
}

fn create_directories(path: &Path) -> Result<()> {
    capture::private_directory(path, true)
}

/// Copies the plain files of `source` under `destination`; `accept` receives each relative path.
fn copy_files(
    source: &Path,
    destination: &Path,
    relative: &str,
    accept: &dyn Fn(&str) -> bool,
) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = format!("{relative}{name}");
        let kind = entry.file_type()?;
        let target = destination.join(entry.file_name());
        if kind.is_dir() {
            create_directories(&target)?;
            copy_files(&entry.path(), &target, &format!("{path}/"), accept)?;
        } else if !kind.is_file() {
            return Err(rejected("snapshot_restore_unexpected_entry"));
        } else if accept(&path) {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Keeps the files the previous tree had and the snapshot does not bring.
fn copy_prior_extras(
    source: &Path,
    destination: &Path,
    relative: &str,
    accept: &dyn Fn(&str) -> bool,
) -> Result<()> {
    if !exists(source) {
        return Ok(());
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_reserved_recordings_lock_name(&name) {
            continue;
        }
        let path = format!("{relative}{name}");
        let kind = entry.file_type()?;
        let target = destination.join(entry.file_name());
        if kind.is_dir() {
            copy_prior_extras(&entry.path(), &target, &format!("{path}/"), accept)?;
        } else if !kind.is_file() {
            return Err(rejected("snapshot_restore_unexpected_entry"));
        } else if accept(&path) {
            create_directories(destination)?;
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn reconstruction_candidates(rollback: &Path, key: &str) -> Result<Vec<PathBuf>> {
    let mut names: Vec<String> = [
        key.to_owned(),
        format!(".{key}.tmp"),
        format!(".{key}.rebuild"),
        format!(".{key}.rebuilt"),
        format!(".{key}.old"),
    ]
    .to_vec();
    if exists(rollback) {
        for entry in fs::read_dir(rollback)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with(&format!(".{key}.rebuilt."))
                || name.starts_with(&format!(".{key}.old."))
            {
                names.push(name);
            }
        }
    }
    Ok(names
        .into_iter()
        .map(|name| rollback.join(name))
        .filter(|path| exists(path))
        .collect())
}

/// Every file of the saved tree can still be found in the target or a reconstruction.
fn union_contains(
    rollback: &Path,
    key: &str,
    target: &Path,
    destination: &Destination,
) -> Result<bool> {
    let Some(expected) = &destination.inventory else {
        return Ok(true);
    };
    let mut found = Vec::new();
    for path in
        std::iter::once(target.to_path_buf()).chain(reconstruction_candidates(rollback, key)?)
    {
        if !exists(&path) {
            continue;
        }
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(rejected("restore_saved_invalid"));
        }
        found.push(Inventory::read(&path)?);
    }
    let sources: Vec<&Inventory> = found.iter().collect();
    Ok(expected.covered_by(&sources))
}

/// Refuses a rebuild whose destination is, or is inside, a source, and the reverse.
fn assert_not_nested(source: &Path, destination: &Path) -> Result<()> {
    let real = |path: &Path| match hub_js::path::realpath_sync(path) {
        Ok(real) => Ok(Some(real)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::from(error)),
    };
    let ancestors = |path: &Path| -> Result<Vec<(u64, u64)>> {
        path.ancestors()
            .map(|ancestor| {
                let info = crate::platform::stat_path(ancestor)?;
                Ok((info.dev, info.ino))
            })
            .collect()
    };
    let Some(source) = real(source)? else {
        return Ok(());
    };
    let own = |chain: &[(u64, u64)]| chain.first().copied();
    let source_chain = ancestors(&source)?;
    let nested = match real(destination)? {
        Some(destination) => {
            let chain = ancestors(&destination)?;
            own(&chain).is_some_and(|id| source_chain.contains(&id))
                || own(&source_chain).is_some_and(|id| chain.contains(&id))
        }
        None => {
            let chain = ancestors(&hub_js::path::realpath_sync(parent(destination))?)?;
            own(&source_chain).is_some_and(|id| chain.contains(&id))
        }
    };
    if nested {
        return Err(rejected("restore_rebuild_nested"));
    }
    Ok(())
}

fn file_detail(path: &Path) -> (u64, String) {
    let plain = fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file);
    match (plain, hash_file(path)) {
        (Some(info), Ok(hash)) => (info.len(), hash),
        _ => (0, String::new()),
    }
}

fn size_of(warning: &JsValue) -> Option<u64> {
    match warning.get("bytes")? {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        JsValue::Number(x) if *x >= 0.0 => Some(*x as u64),
        _ => None,
    }
}

fn state_warnings(journal: &JsValue) -> Vec<JsValue> {
    match journal.get("restore_warnings") {
        Some(JsValue::Array(warnings)) => warnings.clone(),
        _ => Vec::new(),
    }
}

/// Updates the copy a journal keeps of a warning, adding it when `add`.
fn merge_state_warning(journal: &mut JsValue, warning: &JsValue, add: bool) {
    let mut warnings = state_warnings(journal);
    let id = identity(warning);
    match warnings.iter_mut().find(|item| identity(item) == id) {
        Some(found) => *found = spread(found, warning),
        None if add => warnings.push(warning.clone()),
        None => return,
    }
    put(journal, "restore_warnings", JsValue::Array(warnings));
}

fn with_status(warning: &JsValue, status: &str) -> JsValue {
    let mut next = warning.clone();
    put(&mut next, "status", text(status));
    put(&mut next, "updated_at", text(&capture::now()));
    next
}

fn with_quarantine(warning: &JsValue, path: &Path) -> JsValue {
    let mut next = warning.clone();
    let value = text(&path.to_string_lossy());
    put(&mut next, "quarantine_path", value.clone());
    put(&mut next, "path", value);
    next
}

struct Warning<'a> {
    generation: &'a str,
    database: &'a str,
    component: &'a str,
    source: &'a Path,
    target: &'a Path,
}

impl Warning<'_> {
    /// The intent of moving a sidecar to quarantine.
    fn intent(&self, detail: &(u64, String)) -> JsValue {
        let path = |value: &Path| text(&value.to_string_lossy());
        object(vec![
            ("code", text("restore_sidecar_quarantined")),
            ("generation", text(self.generation)),
            ("database", text(self.database)),
            ("component", text(self.component)),
            ("component_name", text(self.component)),
            ("source", path(self.source)),
            ("quarantine_path", path(self.target)),
            ("path", path(self.target)),
            ("bytes", number(detail.0)),
            ("sha256", text(&detail.1)),
            ("status", text("intent")),
            ("updated_at", text(&capture::now())),
        ])
    }
}

fn find_quarantined(directory: &Path, hash: &str, bytes: Option<u64>) -> Option<PathBuf> {
    for entry in fs::read_dir(directory).ok()?.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            if let Some(found) = find_quarantined(&path, hash, bytes) {
                return Some(found);
            }
        } else if kind.is_file() {
            let detail = file_detail(&path);
            if detail.1 == hash && bytes.is_none_or(|bytes| detail.0 == bytes) {
                return Some(path);
            }
        }
    }
    None
}

/// The pid and nonce of a temporary file of a journal, the diagnostics or a marker.
fn temp_owner<'a>(name: &'a str, is_base: &dyn Fn(&str) -> bool) -> Option<(u32, &'a str)> {
    let (rest, nonce) = name.strip_suffix(".tmp")?.rsplit_once('.')?;
    let (base, pid) = rest.rsplit_once('.')?;
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-';
    let digits = !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit());
    let valid = !nonce.is_empty() && nonce.bytes().all(hex);
    (digits && valid && is_base(base)).then(|| (pid.parse().unwrap_or(0), nonce))
}

fn journal_temp(base: &str) -> bool {
    base.strip_suffix(".json")
        .and_then(|stem| stem.strip_prefix("journal"))
        .is_some_and(|rest| {
            rest.is_empty()
                || rest.strip_prefix('-').is_some_and(|generation| {
                    !generation.is_empty()
                        && generation
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
                })
        })
}

fn diagnostics_temp(base: &str) -> bool {
    base == "restore-diagnostics.json"
}

/// A temporary file left by a process that no longer runs.
fn abandoned(name: &str, is_base: &dyn Fn(&str) -> bool) -> bool {
    temp_owner(name, is_base).is_some_and(|(pid, nonce)| {
        pid > 0
            && pid != std::process::id()
            && !durable::is_current_restore_temp_nonce(nonce)
            && alive(pid) == Some(false)
    })
}

fn names(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn has_abandoned(directory: &Path, is_base: &dyn Fn(&str) -> bool) -> bool {
    names(directory).iter().any(|name| abandoned(name, is_base))
}

fn remove_abandoned(directory: &Path, is_base: &dyn Fn(&str) -> bool) {
    for name in names(directory) {
        if abandoned(&name, is_base) {
            // A racing temporary is left alone.
            let _ = fs::remove_file(directory.join(&name))
                .map_err(Error::from)
                .and_then(|()| durable::sync_directory(directory));
        }
    }
}

fn marker_name(file: &Path) -> Result<String> {
    Ok(restore_marker_path(file)?
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default())
}

/// One file per physical data lock.
fn unique_lock_targets(files: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    for file in files {
        let lock = data_lock_paths(std::slice::from_ref(&file))?
            .into_iter()
            .next()
            .unwrap_or_else(|| file.clone());
        if seen.insert(lock) {
            kept.push(file);
        }
    }
    Ok(kept)
}

struct Engine<'a> {
    store: &'a SnapshotStore,
    diagnostics: Diagnostics,
    /// Set once the restore can only be decided by a person.
    indeterminate: Cell<bool>,
    /// The tree whose earlier recorder lock stopped the last check.
    busy_tree: RefCell<Option<PathBuf>>,
}

impl<'a> Engine<'a> {
    fn new(store: &'a SnapshotStore) -> Self {
        Self {
            store,
            diagnostics: Diagnostics::new(&store.directory),
            indeterminate: Cell::new(false),
            busy_tree: RefCell::new(None),
        }
    }

    fn directory(&self) -> &Path {
        &self.store.directory
    }

    fn backups(&self) -> PathBuf {
        self.store.backups()
    }

    fn save(&self, journal: &JsValue) -> Result<()> {
        Ok(write_journal(self.directory(), journal)?)
    }

    /// Records that only a person can decide, and returns the refusal.
    fn indeterminate(&self, journal: &JsValue, reason: impl Into<String>) -> Error {
        let reason = reason.into();
        let mut next = journal.clone();
        set_state(&mut next, "indeterminate", Some(&reason));
        if let Err(error) = self.save(&next) {
            return error;
        }
        self.indeterminate.set(true);
        Error::Recovery {
            code: Some(first_segment(&reason, "restore_indeterminate")),
            message: reason,
        }
    }

    fn free(&self, path: &Path) -> Result<()> {
        assert_reserved_locks_free(path).inspect_err(|_| {
            *self.busy_tree.borrow_mut() = Some(path.to_path_buf());
        })
    }

    /// No tree holding the lock of an earlier recorder is moved or removed while it is live.
    fn prepare_tree(&self, path: &Path) -> Result<()> {
        if fs::symlink_metadata(path).is_ok_and(|info| info.is_dir()) {
            self.free(path)?;
            retire_reserved_locks(path)?;
        }
        Ok(())
    }

    /// Renames one component after making its content durable; `false` when it is missing.
    fn move_durable(&self, source: &Path, destination: &Path) -> Result<bool> {
        if !exists(source) {
            return Ok(false);
        }
        let info = fs::symlink_metadata(source)?;
        if info.is_dir() {
            self.free(source)?;
            if exists(destination) {
                self.free(destination)?;
                retire_reserved_locks(destination)?;
            }
            retire_reserved_locks(source)?;
            sync_tree(source)?;
        } else if info.is_file() {
            sync_file(source)?;
        }
        create_directories(parent(destination))?;
        durable::rename(source, destination)?;
        durable::sync_directory(parent(source))?;
        durable::sync_directory(parent(destination))?;
        Ok(true)
    }

    fn remove_durable(&self, path: &Path) -> Result<()> {
        self.prepare_tree(path)?;
        remove_tree_or_file(path)?;
        durable::sync_directory(parent(path))
    }

    fn quarantine_target(&self, path: &Path) -> PathBuf {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis());
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.backups()
            .join("quarantine")
            .join(format!("{millis}-{}-{name}", uuid::Uuid::new_v4()))
    }

    fn quarantine(&self, path: &Path, target: &Path) -> Result<()> {
        let quarantine = self.backups().join("quarantine");
        self.prepare_tree(path)?;
        create_directories(&quarantine)?;
        durable::rename(path, target)?;
        durable::sync_directory(parent(path))?;
        durable::sync_directory(&quarantine)
    }

    fn set_aside(&self, path: &Path) -> Result<()> {
        self.quarantine(path, &self.quarantine_target(path))
    }

    fn set_phase(
        &self,
        journal: &mut JsValue,
        key: &str,
        component: &str,
        phase: &str,
    ) -> Result<()> {
        put_in(
            journal,
            "restore_phases",
            &format!("{key}:{component}"),
            text(phase),
        );
        put(journal, "updated_at", text(&capture::now()));
        self.save(journal)
    }

    fn set_intent(
        &self,
        journal: &mut JsValue,
        key: &str,
        component: &str,
        hash: &str,
    ) -> Result<()> {
        put_in(
            journal,
            "restore_intents",
            &format!("{key}:{component}"),
            object(vec![("action", text("restore")), ("sha256", text(hash))]),
        );
        put(journal, "updated_at", text(&capture::now()));
        self.save(journal)
    }

    /// Writes the warning to the diagnostics file and the journal keeps what became durable.
    fn record(&self, journal: &mut JsValue, warning: &JsValue) -> Result<JsValue> {
        let durable = self.diagnostics.upsert(warning)?;
        merge_state_warning(journal, &durable, true);
        Ok(durable)
    }

    fn quarantine_sidecar(
        &self,
        journal: &mut JsValue,
        key: &str,
        component: Component,
        path: &Path,
    ) -> Result<()> {
        if !exists(path) {
            return Ok(());
        }
        let target = self.quarantine_target(path);
        let generation = generation_of(journal);
        let mut warning = Warning {
            generation: &generation,
            database: key,
            component: component.name(),
            source: path,
            target: &target,
        }
        .intent(&file_detail(path));
        put(&mut warning, "id", text(&uuid::Uuid::new_v4().to_string()));
        // The intent is durable in the diagnostics file before the sidecar moves.
        let mut durable = self.record(journal, &warning)?;
        put(journal, "updated_at", text(&capture::now()));
        self.save(journal)?;
        self.quarantine(path, &target)?;
        let detail = file_detail(&target);
        put(&mut durable, "bytes", number(detail.0));
        put(&mut durable, "sha256", text(&detail.1));
        self.record(journal, &with_status(&durable, "completed"))?;
        put(journal, "updated_at", text(&capture::now()));
        self.save(journal)?;
        let fields = [
            ("database", text(key)),
            ("sidecar_component", text(component.name())),
            ("component_name", text(component.name())),
            ("quarantine_path", text(&target.to_string_lossy())),
            ("bytes", number(detail.0)),
            ("sha256", text(&detail.1)),
        ];
        crate::log::backup_event(self.directory(), "restore_sidecar_quarantined", &fields);
        Ok(())
    }

    /// A second sidecar at the source of an intent that had already moved.
    fn quarantine_again(
        &self,
        journal: &mut JsValue,
        warning: &JsValue,
        source: &Path,
    ) -> Result<()> {
        let tracked = state_warnings(journal)
            .iter()
            .any(|item| identity(item) == identity(warning));
        let extra = file_detail(source);
        let generation = field(warning, "generation");
        let existing = self.diagnostics.published()?.into_iter().find(|item| {
            field(item, "code").as_deref() == Some("restore_sidecar_quarantined")
                && field(item, "generation") == generation
                && field(item, "source").as_deref() == Some(&*source.to_string_lossy())
                && field(item, "sha256").as_deref() == Some(extra.1.as_str())
                && matches!(
                    field(item, "status").as_deref(),
                    Some("intent" | "completed")
                )
        });
        if let Some(existing) = existing {
            let target = field(&existing, "quarantine_path")
                .filter(|path| !path.is_empty())
                .map_or_else(|| self.quarantine_target(source), PathBuf::from);
            if exists(&target) && file_detail(&target).1 == extra.1 {
                self.remove_durable(source)?;
            } else {
                if exists(&target) {
                    self.remove_durable(&target)?;
                }
                self.quarantine(source, &target)?;
            }
            let mut reused = with_quarantine(&existing, &target);
            put(&mut reused, "bytes", number(extra.0));
            put(&mut reused, "sha256", text(&extra.1));
            let durable = self
                .diagnostics
                .upsert(&with_status(&reused, "completed"))?;
            if tracked {
                merge_state_warning(journal, &durable, true);
            }
            return Ok(());
        }
        let target = self.quarantine_target(source);
        let generation = generation.unwrap_or_else(|| generation_of(journal));
        let database = field(warning, "database").unwrap_or_default();
        let component = field(warning, "component").unwrap_or_else(|| "wal".to_owned());
        let intent = Warning {
            generation: &generation,
            database: &database,
            component: &component,
            source,
            target: &target,
        }
        .intent(&extra);
        let durable = self.diagnostics.upsert(&intent)?;
        if tracked {
            merge_state_warning(journal, &durable, true);
        }
        // The intent is durable before the new sidecar moves.
        self.quarantine(source, &target)?;
        let completed = self
            .diagnostics
            .upsert(&with_status(&durable, "completed"))?;
        if tracked {
            merge_state_warning(journal, &completed, true);
        }
        Ok(())
    }

    /// Completes the quarantine intents that were durable before a crash.
    fn complete_warnings(&self, journal: &mut JsValue) -> Result<bool> {
        // Journal warnings are durable before recovery moves files or retires the journal.
        for warning in state_warnings(journal) {
            self.diagnostics.import(&warning)?;
        }
        let mut changed = false;
        for stored in self.diagnostics.published()? {
            if field(&stored, "code").as_deref() != Some("restore_sidecar_quarantined")
                || field(&stored, "status").as_deref() != Some("intent")
            {
                continue;
            }
            let path = |key: &str| {
                field(&stored, key)
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
            };
            let source = path("source").filter(|path| exists(path));
            let target = path("quarantine_path");
            let hash = field(&stored, "sha256").unwrap_or_default();
            let same =
                |detail: (u64, String)| Some(detail.0) == size_of(&stored) && detail.1 == hash;
            let warning = if let Some(target) = target.as_deref().filter(|path| exists(path)) {
                let status = if same(file_detail(target)) {
                    "completed"
                } else {
                    "invalid"
                };
                let warning = with_status(&stored, status);
                if let Some(source) = source.as_deref() {
                    self.quarantine_again(journal, &warning, source)?;
                }
                warning
            } else if let Some(source) = source.as_deref() {
                if same(file_detail(source)) {
                    // The intent comes from the published file, so the move is safe to repeat.
                    let target = target.unwrap_or_else(|| self.quarantine_target(source));
                    self.quarantine(source, &target)?;
                    with_status(&stored, "completed")
                } else {
                    with_status(&stored, "invalid")
                }
            } else {
                // A missing source is only missing when no quarantined copy has its content.
                let found = (!hash.is_empty())
                    .then(|| {
                        find_quarantined(
                            &self.backups().join("quarantine"),
                            &hash,
                            size_of(&stored),
                        )
                    })
                    .flatten();
                match found {
                    Some(found) => with_quarantine(&with_status(&stored, "completed"), &found),
                    None => with_status(&stored, "missing"),
                }
            };
            let durable = self.diagnostics.upsert(&warning)?;
            merge_state_warning(journal, &durable, false);
            changed = true;
        }
        Ok(changed)
    }

    /// Removes what the restore of `journal` set apart, and the copy it staged of an archive that
    /// came from outside the profile.
    fn cleanup_artifacts(&self, journal: &JsValue) -> Result<()> {
        let backups = self.backups();
        let generation = generation_of(journal);
        let mut paths = [".restore", ".rollback", ".final"]
            .map(|prefix| backups.join(format!("{prefix}-{generation}")))
            .to_vec();
        if let Some(snapshot) = field(journal, "snapshot").map(PathBuf::from) {
            let staged = snapshot
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".restore-source-"));
            if staged
                && hub_js::path::resolve(parent(&snapshot))? == hub_js::path::resolve(&backups)?
            {
                paths.push(snapshot);
            }
        }
        for path in paths {
            if exists(&path) {
                self.remove_durable(&path)?;
            }
        }
        Ok(())
    }

    /// Retires a journal whose restore finished.
    fn finalize(&self, journal: &mut JsValue) -> Result<()> {
        for warning in state_warnings(journal) {
            self.diagnostics.import(&warning)?;
        }
        let generation = generation_of(journal);
        let unfinished = self.diagnostics.published()?.iter().any(|warning| {
            field(warning, "status").as_deref() == Some("intent")
                && field(warning, "generation").is_none_or(|found| found == generation)
        });
        if unfinished {
            return Err(rejected("snapshot_restore_cleanup_pending:warnings"));
        }
        self.cleanup_artifacts(journal)?;
        match state_of(journal).as_str() {
            "restore_complete" => {
                set_state(journal, "closed", None);
                self.save(journal)?;
            }
            "closed" => {}
            _ => return Err(rejected("snapshot_restore_terminal_invalid")),
        }
        remove_tree_or_file(&journal_file(self.directory(), &generation))?;
        durable::sync_directory(&self.backups())?;
        if journal.get("targets").is_some() {
            clear_restore_markers(&Targets::of(journal)?.databases, &generation)?;
        }
        Ok(())
    }

    fn retire_legacy_recordings_lock(&self, directory: &Path) -> Result<()> {
        let found: Vec<String> = names(directory)
            .into_iter()
            .filter(|name| is_reserved_recordings_lock_name(name))
            .collect();
        // Only a free probe permits removal: an earlier recorder may still be running.
        if found.is_empty()
            || probe_lock_state(&directory.join(".agenthub.recordings.lock"), true)?
                != LockProbe::Free
        {
            return Ok(());
        }
        for name in names(directory) {
            if is_reserved_recordings_lock_name(&name) {
                remove_tree_or_file(&directory.join(name))?;
            }
        }
        durable::sync_directory(directory)
    }

    /// Removes the pause of one abandoned capture when everything about it agrees.
    fn sweep_pause(
        &self,
        directory: &Path,
        root: &Path,
        name: &str,
        generation: &str,
    ) -> Result<()> {
        let marker = directory.join(name);
        if !fs::symlink_metadata(&marker)?.is_file()
            || hub_js::path::realpath_sync(&marker)? != root.join(name)
        {
            return Ok(());
        }
        let Ok(data) = parse(&String::from_utf8_lossy(&fs::read(&marker)?)) else {
            return Ok(());
        };
        if field(&data, "generation").as_deref() != Some(generation) {
            return Ok(());
        }
        let backups = self.backups();
        let expected = backups.join(format!(".capture-{generation}.lock"));
        let missing = JsValue::Null;
        let inspection = inspect_pause_lock(
            &expected,
            data.get("lock").unwrap_or(&missing),
            data.get("lock_identity").unwrap_or(&missing),
        )?;
        let pause = match inspection {
            Ok(pause) => pause,
            Err(discrepancy) => {
                let fields = [
                    ("generation", text(generation)),
                    ("discrepancy", text(discrepancy)),
                ];
                crate::log::backup_event(self.directory(), "pause_identity_mismatch", &fields);
                return Ok(());
            }
        };
        let token = data.get("owner").and_then(|owner| field(owner, "token"));
        if token.as_deref() != Some(pause.owner.token.as_str())
            || !pause
                .identity
                .path
                .starts_with(hub_js::path::realpath_sync(&backups)?)
            || pause.probe != LockProbe::Free
        {
            return Ok(());
        }
        remove_tree_or_file(&marker)?;
        remove_tree_or_file(&directory.join(format!(".backup-paused-{generation}")))
    }

    fn sweep_orphan_pauses(&self) -> Result<()> {
        let Some(directory) = self.store.targets.desktop_recordings.as_deref() else {
            return Ok(());
        };
        if !exists(directory) {
            return Ok(());
        }
        let lock = recordings_lock_path(directory, Some(self.directory()))?;
        let _held = acquire_file_lock(&lock, LockOptions::default())?;
        let root = hub_js::path::realpath_sync(directory)?;
        self.retire_legacy_recordings_lock(directory)?;
        for name in names(directory) {
            if let Some(generation) = name.strip_prefix(".backup-pause-") {
                // Unreadable or ambiguous pause state is preserved.
                if let Err(error) = self.sweep_pause(directory, &root, &name, generation) {
                    crate::log::report("pause_sweep", &error);
                }
            }
        }
        Ok(())
    }

    /// Quarantines the restore directories no journal accounts for.
    fn sweep_orphan_artifacts(&self, journals: &[Journal]) -> Result<bool> {
        let backups = self.backups();
        if !exists(&backups) {
            return Ok(false);
        }
        let restoring: HashSet<&str> = journals
            .iter()
            .filter(|journal| {
                matches!(
                    journal.state.as_str(),
                    "restore_prepared" | "restoring" | "final_prepared" | "indeterminate"
                )
            })
            .map(|journal| journal.generation.as_str())
            .collect();
        let known: HashSet<&str> = journals.iter().map(|j| j.generation.as_str()).collect();
        let sources: HashSet<PathBuf> = journals
            .iter()
            .filter_map(|journal| field(&journal.value, "snapshot").map(PathBuf::from))
            .collect();
        let mut moved = false;
        for name in names(&backups) {
            let path = backups.join(&name);
            if verification_name(&name) {
                moved |= remove_verification(&path, None);
                continue;
            }
            let after = |prefix: &str| name.strip_prefix(prefix).filter(|rest| !rest.is_empty());
            let orphan = if name.starts_with(".restore-source-") {
                !sources.contains(&path)
            } else if let Some(generation) = after(".restore-")
                .or_else(|| after(".rollback-"))
                .or_else(|| after(".final-"))
            {
                !restoring.contains(generation)
            } else {
                after(".tmp-").is_some_and(|generation| !known.contains(generation))
            };
            if orphan {
                self.set_aside(&path)?;
                moved = true;
            }
        }
        Ok(moved)
    }

    /// Commits the pages of the WAL into each live database before any file moves.
    fn consolidate(targets: &Targets) -> Result<()> {
        for (_, _, path) in targets.databases() {
            if !exists(path) {
                continue;
            }
            let database = Connection::open(path)?;
            database.busy_timeout(Duration::from_secs(30))?;
            database.execute_batch("PRAGMA locking_mode=EXCLUSIVE")?;
            checkpoint(&database)?;
        }
        Ok(())
    }

    fn build_plan(&self, journal: &JsValue) -> Result<JsValue> {
        let invalid = || rejected("restore_journal_invalid");
        let staging = PathBuf::from(field(journal, "staging").ok_or_else(invalid)?);
        let targets = Targets::of(journal)?;
        let absent_from_snapshot = |name: &str| {
            let listed = journal
                .get("manifest")
                .and_then(|manifest| manifest.get("databases"));
            matches!(listed, Some(JsValue::Array(databases))
                if !databases.iter().any(|d| field(d, "name").as_deref() == Some(name)))
        };
        let stamp = |path: &Path| -> Result<Option<super::plan::Stamp>> {
            if !exists(path) {
                return Ok(None);
            }
            let info = fs::symlink_metadata(path)?;
            if !info.is_file() {
                return Err(rejected("restore_destination_invalid"));
            }
            Ok(Some(super::plan::Stamp {
                size: info.len(),
                sha256: hash_file(path)?,
            }))
        };
        let mut destinations = Vec::new();
        let mut recordings = Vec::new();
        for (key, name, target) in targets.databases() {
            let database = stamp(target)?;
            let staged_database = stamp(&staging.join("databases").join(name))?;
            let destination = Destination {
                existed: database.is_some(),
                staged: staged_database.is_some(),
                remove: staged_database.is_none() && absent_from_snapshot(name),
                components: Some(database.iter().map(|_| "database".to_owned()).collect()),
                database,
                staged_database,
                ..Destination::default()
            };
            destinations.push((key, destination.database_value()));
        }
        for (key, target) in targets.trees() {
            let staged = staging.join(prefix(key));
            let present = target.filter(|path| exists(path));
            for tree in present
                .into_iter()
                .chain(exists(&staged).then_some(staged.as_path()))
            {
                if !fs::symlink_metadata(tree)?.is_dir() {
                    return Err(rejected("restore_destination_invalid"));
                }
            }
            let destination = Destination {
                existed: present.is_some(),
                staged: exists(&staged),
                inventory: present.map(Inventory::read).transpose()?,
                staged_inventory: exists(&staged)
                    .then(|| Inventory::read(&staged))
                    .transpose()?,
                ..Destination::default()
            };
            if holds_recordings(key) {
                let mut entries: Vec<String> = names(&staged)
                    .into_iter()
                    .filter(|name| !is_reserved_recordings_lock_name(name))
                    .collect();
                entries.sort_by(|a, b| hub_js::sort_compare(a, b));
                let entries = entries.iter().map(|name| text(name)).collect();
                recordings.push((key, JsValue::Array(entries)));
            }
            destinations.push((key, destination.directory_value()));
        }
        Ok(object(vec![
            ("destinations", object(destinations)),
            ("recording_entries", object(recordings)),
        ]))
    }

    fn quarantine_unexpected_sidecars(&self, journal: &mut JsValue) -> Result<()> {
        if journal.get("targets").is_none() || !planned(journal) {
            return Ok(());
        }
        let targets = Targets::of(journal)?;
        let rollback = self.rollback(journal);
        for (key, _, target) in targets.databases() {
            let Some(destination) = destination(journal, key) else {
                continue;
            };
            let saved = [
                rollback.join(format!(".{key}.tmp")).join("database"),
                rollback.join(key).join("database"),
                target.to_path_buf(),
            ]
            .iter()
            .any(|path| {
                file_generation(path, &destination, Component::Database) == Generation::Saved
            });
            for component in [Component::Wal, Component::Shm] {
                let path = component.path(target);
                if !exists(&path) {
                    continue;
                }
                let expected = component == Component::Wal
                    && saved
                    && file_generation(&path, &destination, component) == Generation::Saved;
                if !expected {
                    self.quarantine_sidecar(journal, key, component, &path)?;
                }
            }
        }
        Ok(())
    }

    fn rollback(&self, journal: &JsValue) -> PathBuf {
        self.backups()
            .join(format!(".rollback-{}", generation_of(journal)))
    }

    fn saved_matches(
        &self,
        rollback: &Path,
        key: &str,
        destination: &Destination,
        component: Component,
    ) -> bool {
        let saved = rollback.join(key).join(component.name());
        let Ok(info) = fs::symlink_metadata(&saved) else {
            return false;
        };
        info.is_file()
            && destination.stamp(component).is_none_or(|stamp| {
                info.len() == stamp.size && hash_file(&saved).is_ok_and(|hash| hash == stamp.sha256)
            })
    }

    fn save_database_group(
        &self,
        journal: &mut JsValue,
        rollback: &Path,
        key: &str,
        target: &Path,
        destination: &Destination,
    ) -> Result<()> {
        let existing: Vec<Component> = Component::ALL
            .into_iter()
            .filter(|component| destination.had(*component))
            .collect();
        if existing.is_empty() {
            return Ok(());
        }
        let group = rollback.join(key);
        let temp = rollback.join(format!(".{key}.tmp"));
        if exists(&group) || exists(&temp) {
            return Err(rejected("restore_rollback_pending"));
        }
        for component in &existing {
            self.set_phase(journal, key, component.name(), "saving")?;
        }
        create_directories(&temp)?;
        for component in &existing {
            if !self.move_durable(&component.path(target), &temp.join(component.name()))? {
                return Err(rejected("restore_component_missing"));
            }
        }
        durable::sync_directory(&temp)?;
        if !self.move_durable(&temp, &group)? {
            return Err(rejected("restore_component_missing"));
        }
        durable::sync_directory(rollback)?;
        if existing
            .iter()
            .any(|component| !self.saved_matches(rollback, key, destination, *component))
        {
            return Err(rejected("restore_saved_verification_failed"));
        }
        for component in &existing {
            self.set_phase(journal, key, component.name(), "saved")?;
        }
        Ok(())
    }

    fn save_directory(
        &self,
        journal: &mut JsValue,
        rollback: &Path,
        key: &str,
        target: &Path,
        destination: &Destination,
    ) -> Result<()> {
        if !destination.existed {
            return Ok(());
        }
        let saved = rollback.join(key);
        self.set_phase(journal, key, SAVING, "saving")?;
        if !self.move_durable(target, &saved)? {
            return Err(rejected("restore_component_missing"));
        }
        let matches = destination.inventory.as_ref().map_or_else(
            || fs::symlink_metadata(&saved).is_ok_and(|info| info.is_dir()),
            |expected| directory_matches(&saved, expected),
        );
        if !matches {
            return Err(rejected("restore_saved_verification_failed"));
        }
        self.set_phase(journal, key, SAVING, "saved")
    }

    /// Finishes a half saved database group; `true` marks a destination that was never moved.
    fn prepare_saved_group(
        &self,
        journal: &JsValue,
        rollback: &Path,
        key: &str,
        target: &Path,
        destination: &Destination,
    ) -> Result<bool> {
        let expected: Vec<Component> = Component::ALL
            .into_iter()
            .filter(|component| destination.had(*component))
            .collect();
        let group = rollback.join(key);
        let temp = rollback.join(format!(".{key}.tmp"));
        let generation =
            |component: Component| file_generation(&component.path(target), destination, component);
        if expected.is_empty() {
            return Ok(Component::ALL
                .into_iter()
                .all(|component| generation(component) == Generation::Missing));
        }
        if exists(&group) {
            return Ok(false);
        }
        if exists(&temp) {
            for component in expected {
                let saved = temp.join(component.name());
                if exists(&saved) {
                    continue;
                }
                let source = component.path(target);
                if generation(component) != Generation::Saved
                    || !self.move_durable(&source, &saved)?
                {
                    let reason = format!("restore_saved_missing:{key}:{}", component.name());
                    return Err(self.indeterminate(journal, reason));
                }
            }
            durable::sync_directory(&temp)?;
            if !self.move_durable(&temp, &group)? {
                return Err(self.indeterminate(journal, format!("restore_saved_missing:{key}")));
            }
            durable::sync_directory(rollback)?;
            return Ok(false);
        }
        let original = expected
            .iter()
            .all(|component| generation(*component) == Generation::Saved)
            && [Component::Database, Component::Wal]
                .into_iter()
                .filter(|component| !destination.had(*component))
                .all(|component| generation(component) == Generation::Missing);
        if !original {
            return Err(self.indeterminate(journal, format!("restore_saved_missing:{key}")));
        }
        Ok(true)
    }

    fn restore_component(
        &self,
        journal: &mut JsValue,
        rollback: &Path,
        key: &str,
        target: &Path,
        destination: &Destination,
        component: Component,
    ) -> Result<()> {
        let path = component.path(target);
        let label = component.name();
        if component == Component::Shm {
            self.quarantine_sidecar(journal, key, component, &path)?;
            return self.set_phase(journal, key, label, "absent");
        }
        let existed = destination.had(component);
        let mut generation = file_generation(&path, destination, component);
        // Once the base verifies as saved, an unexpected WAL is evidence to quarantine.
        if component == Component::Wal
            && file_generation(target, destination, Component::Database) == Generation::Saved
            && matches!(generation, Generation::Staged | Generation::Unknown)
        {
            self.quarantine_sidecar(journal, key, component, &path)?;
            generation = Generation::Missing;
        }
        let refusal = |kind: &str| format!("{kind}:{key}:{label}");
        if !existed {
            return match generation {
                Generation::Staged => {
                    self.set_phase(journal, key, label, "restoring")?;
                    self.remove_durable(&path)?;
                    if file_generation(&path, destination, component) != Generation::Missing {
                        let reason = refusal("restore_destination_invalid");
                        return Err(self.indeterminate(journal, reason));
                    }
                    self.set_phase(journal, key, label, "restored")
                }
                Generation::Missing => self.set_phase(journal, key, label, "absent"),
                _ => Err(self.indeterminate(journal, refusal("restore_destination_unknown"))),
            };
        }
        if generation == Generation::Saved {
            return self.set_phase(journal, key, label, "restored");
        }
        if generation == Generation::Unknown {
            return Err(self.indeterminate(journal, refusal("restore_destination_unknown")));
        }
        let source = [
            rollback.join(key).join(label),
            rollback.join(format!(".{key}.tmp")).join(label),
            path.clone(),
        ]
        .into_iter()
        .find(|path| file_generation(path, destination, component) == Generation::Saved);
        let Some(source) = source else {
            return Err(self.indeterminate(journal, refusal("restore_saved_missing")));
        };
        let hash = destination
            .stamp(component)
            .map(|stamp| stamp.sha256.clone())
            .unwrap_or_default();
        self.set_intent(journal, key, label, &hash)?;
        self.set_phase(journal, key, label, "restoring")?;
        if exists(&path) {
            self.remove_durable(&path)?;
        }
        if !self.move_durable(&source, &path)? {
            return Err(self.indeterminate(journal, refusal("restore_saved_missing")));
        }
        if file_generation(&path, destination, component) != Generation::Saved {
            return Err(self.indeterminate(journal, refusal("restore_destination_invalid")));
        }
        self.set_phase(journal, key, label, "restored")
    }

    fn rebuild(&self, sources: &[PathBuf], destination: &Path, expected: &Inventory) -> Result<()> {
        let sources: Vec<&PathBuf> = sources.iter().filter(|path| exists(path)).collect();
        for source in &sources {
            assert_not_nested(source, destination)?;
        }
        self.prepare_tree(destination)?;
        remove_tree_or_file(destination)?;
        create_directories(destination)?;
        for file in &expected.files {
            let parts = format::safe_entry_name(&file.path)?;
            if parts
                .last()
                .is_some_and(|name| is_reserved_recordings_lock_name(name))
            {
                continue;
            }
            let found = sources.iter().find_map(|root| {
                let mut candidate = (*root).clone();
                candidate.extend(&parts);
                let info = fs::symlink_metadata(&candidate).ok()?;
                (info.is_file()
                    && info.len() == file.size
                    && hash_file(&candidate).is_ok_and(|hash| hash == file.sha256))
                .then_some(candidate)
            });
            let found = found.ok_or_else(|| rejected("restore_saved_missing"))?;
            let mut target = destination.to_path_buf();
            target.extend(&parts);
            create_directories(parent(&target))?;
            fs::copy(found, target)?;
        }
        if !directory_matches(destination, expected) {
            return Err(rejected("restore_saved_invalid"));
        }
        sync_tree(destination)?;
        durable::sync_directory(parent(destination))
    }

    /// `rebuild` of the saved tree into a new private directory.
    fn rebuild_saved(
        &self,
        journal: &JsValue,
        rollback: &Path,
        key: &str,
        target: &Path,
        expected: &Inventory,
    ) -> Result<PathBuf> {
        let rebuilt = rollback.join(format!(".{key}.rebuilt.{}", uuid::Uuid::new_v4()));
        let mut sources = vec![target.to_path_buf()];
        sources.extend(reconstruction_candidates(rollback, key)?);
        match self.rebuild(&sources, &rebuilt, expected) {
            Ok(()) => Ok(rebuilt),
            Err(error) if error.to_string() == "restore_saved_missing" => {
                Err(self.indeterminate(journal, format!("restore_saved_missing:{key}")))
            }
            Err(error) => Err(error),
        }
    }

    fn cleanup_reconstruction(&self, rollback: &Path, key: &str, remove_saved: bool) -> Result<()> {
        if !exists(rollback) {
            return Ok(());
        }
        let mut paths: Vec<PathBuf> = names(rollback)
            .into_iter()
            .filter(|name| {
                [".tmp", ".rebuild", ".rebuilt", ".old"]
                    .iter()
                    .any(|suffix| *name == format!(".{key}{suffix}"))
                    || name.starts_with(&format!(".{key}.rebuilt."))
                    || name.starts_with(&format!(".{key}.old."))
            })
            .map(|name| rollback.join(name))
            .collect();
        if remove_saved {
            paths.push(rollback.join(key));
        }
        for path in &paths {
            self.free(path)?;
        }
        for path in &paths {
            retire_reserved_locks(path)?;
        }
        for path in &paths {
            remove_tree_or_file(path)?;
        }
        durable::sync_directory(rollback)
    }

    fn restore_directory(
        &self,
        journal: &mut JsValue,
        rollback: &Path,
        key: &str,
        target: &Path,
        destination: &Destination,
    ) -> Result<()> {
        let refusal = |kind: &str| format!("{kind}:{key}");
        if !destination.existed {
            return match directory_generation(target, destination, key) {
                Generation::Staged => {
                    self.set_phase(journal, key, SAVING, "restoring")?;
                    self.remove_durable(target)?;
                    if directory_generation(target, destination, key) != Generation::Missing {
                        let reason = refusal("restore_destination_invalid");
                        return Err(self.indeterminate(journal, reason));
                    }
                    self.set_phase(journal, key, SAVING, "restored")
                }
                Generation::Missing => self.set_phase(journal, key, SAVING, "absent"),
                _ => Err(self.indeterminate(journal, refusal("restore_destination_unknown"))),
            };
        }
        if directory_generation(target, destination, key) == Generation::Saved {
            self.cleanup_reconstruction(rollback, key, true)?;
            return self.set_phase(journal, key, SAVING, "restored");
        }
        let Some(expected) = &destination.inventory else {
            return Err(self.indeterminate(journal, refusal("restore_saved_invalid")));
        };
        if !union_contains(rollback, key, target, destination)? {
            return Err(self.indeterminate(journal, refusal("restore_saved_invalid")));
        }
        // A completed private reconstruction is published by rename, never copied over.
        let direct = reconstruction_candidates(rollback, key)?
            .into_iter()
            .find(|path| directory_matches(path, expected));
        let ready = match direct {
            Some(path) => path,
            None => self.rebuild_saved(journal, rollback, key, target, expected)?,
        };
        self.set_intent(journal, key, SAVING, &expected.sha256)?;
        self.set_phase(journal, key, SAVING, "restoring")?;
        self.free(&ready)?;
        self.free(target)?;
        if exists(target) {
            self.remove_durable(target)?;
        }
        if !self.move_durable(&ready, target)? {
            return Err(self.indeterminate(journal, refusal("restore_saved_missing")));
        }
        if !directory_matches(target, expected) {
            return Err(self.indeterminate(journal, refusal("restore_destination_invalid")));
        }
        self.cleanup_reconstruction(rollback, key, true)?;
        self.set_phase(journal, key, SAVING, "restored")
    }

    fn verify_rolled_back(&self, journal: &mut JsValue) -> Result<()> {
        let targets = Targets::of(journal)?;
        for (key, _, target) in targets.databases() {
            let Some(destination) = destination(journal, key) else {
                continue;
            };
            for component in Component::ALL {
                let path = component.path(target);
                if component == Component::Shm {
                    self.quarantine_sidecar(journal, key, component, &path)?;
                    continue;
                }
                let expected = if destination.had(component) {
                    Generation::Saved
                } else {
                    Generation::Missing
                };
                if file_generation(&path, &destination, component) != expected {
                    let reason = format!("restore_destination_invalid:{key}:{}", component.name());
                    return Err(self.indeterminate(journal, reason));
                }
            }
        }
        for (key, target) in targets.trees() {
            let (Some(destination), Some(target)) = (destination(journal, key), target) else {
                continue;
            };
            let intact = if destination.existed {
                destination
                    .inventory
                    .as_ref()
                    .is_some_and(|expected| directory_matches(target, expected))
            } else {
                directory_generation(target, &destination, key) == Generation::Missing
            };
            if !intact {
                let reason = format!("restore_destination_invalid:{key}");
                return Err(self.indeterminate(journal, reason));
            }
        }
        Ok(())
    }

    /// Puts back what was there before a restore that did not finish.
    fn roll_back(&self, journal: &mut JsValue) -> Result<()> {
        if journal.get("targets").is_none() || !planned(journal) {
            return Ok(());
        }
        let targets = Targets::of(journal)?;
        let rollback = self.rollback(journal);
        if !exists(&rollback) {
            let touched = targets.databases().any(|(key, _, target)| {
                destination(journal, key).is_some_and(|destination| {
                    [Component::Database, Component::Wal]
                        .into_iter()
                        .any(|component| {
                            match file_generation(&component.path(target), &destination, component)
                            {
                                Generation::Staged | Generation::Unknown => true,
                                Generation::Missing => destination.had(component),
                                Generation::Saved => false,
                            }
                        })
                })
            }) || targets.trees().any(|(key, target)| {
                let (Some(destination), Some(target)) = (destination(journal, key), target) else {
                    return false;
                };
                match directory_generation(target, &destination, key) {
                    Generation::Staged | Generation::Unknown => true,
                    Generation::Missing => destination.existed,
                    Generation::Saved => false,
                }
            });
            if touched {
                return Err(self.indeterminate(journal, "restore_rollback_missing"));
            }
            return Ok(());
        }
        self.quarantine_unexpected_sidecars(journal)?;
        let mut untouched = HashSet::new();
        for (key, _, target) in targets.databases() {
            if let Some(destination) = destination(journal, key)
                && self.prepare_saved_group(journal, &rollback, key, target, &destination)?
            {
                untouched.insert(key);
            }
        }
        for (key, target) in targets.trees() {
            let (Some(destination), Some(target)) = (destination(journal, key), target) else {
                continue;
            };
            if !destination.existed || exists(&rollback.join(key)) || !exists(target) {
                continue;
            }
            let intact = if holds_recordings(key) {
                destination.inventory.as_ref().is_none_or(|expected| {
                    Inventory::read(target).is_ok_and(|actual| expected.covered_by(&[&actual]))
                })
            } else {
                directory_generation(target, &destination, key) == Generation::Saved
            };
            if !intact {
                let reason = format!("restore_saved_missing:{key}");
                return Err(self.indeterminate(journal, reason));
            }
            untouched.insert(key);
        }
        // Every saved set is complete before any destination is replaced.
        for (key, _, target) in targets.databases() {
            let Some(destination) = destination(journal, key) else {
                continue;
            };
            if untouched.contains(key) {
                continue;
            }
            for component in Component::ALL.into_iter().filter(|c| destination.had(*c)) {
                let saved = [
                    component.path(target),
                    rollback.join(format!(".{key}.tmp")).join(component.name()),
                    rollback.join(key).join(component.name()),
                ]
                .iter()
                .any(|path| file_generation(path, &destination, component) == Generation::Saved);
                if !saved {
                    let reason = format!("restore_saved_missing:{key}:{}", component.name());
                    return Err(self.indeterminate(journal, reason));
                }
            }
        }
        for (key, target) in targets.trees() {
            let (Some(destination), Some(target)) = (destination(journal, key), target) else {
                continue;
            };
            if !untouched.contains(key)
                && destination.existed
                && !union_contains(&rollback, key, target, &destination)?
            {
                let reason = format!("restore_saved_invalid:{key}");
                return Err(self.indeterminate(journal, reason));
            }
        }
        for (key, _, target) in targets.databases() {
            if let Some(destination) = destination(journal, key) {
                for component in Component::ALL {
                    self.restore_component(
                        journal,
                        &rollback,
                        key,
                        target,
                        &destination,
                        component,
                    )?;
                }
            }
        }
        for (key, target) in targets.trees() {
            if let (Some(destination), Some(target)) = (destination(journal, key), target) {
                self.restore_directory(journal, &rollback, key, target, &destination)?;
            }
        }
        // A sidecar that appeared while restoring is quarantined; only a wrong base blocks.
        self.quarantine_unexpected_sidecars(journal)?;
        self.verify_rolled_back(journal)
    }

    /// Checks the live databases against the images of one side and quarantines their sidecars.
    fn validate_destinations(&self, journal: &mut JsValue, after: bool) -> Result<()> {
        if journal.get("targets").is_none() || !planned(journal) {
            return Ok(());
        }
        let targets = Targets::of(journal)?;
        for (key, _, target) in targets.databases() {
            let Some(destination) = destination(journal, key) else {
                continue;
            };
            let expected = if after {
                match final_hash(journal, key) {
                    Some(hash) => Some(hash),
                    None => continue,
                }
            } else if destination.staged {
                destination
                    .database
                    .as_ref()
                    .map(|stamp| stamp.sha256.clone())
            } else {
                continue;
            };
            if let Some(expected) = expected
                && !(exists(target) && hash_file(target)? == expected)
            {
                let reason = format!("restore_destination_invalid:{key}:database");
                return Err(self.indeterminate(journal, reason));
            }
            for component in [Component::Wal, Component::Shm] {
                let path = component.path(target);
                if !exists(&path) {
                    continue;
                }
                let saved = !after
                    && destination.had(component)
                    && file_generation(&path, &destination, component) == Generation::Saved;
                if !saved {
                    self.quarantine_sidecar(journal, key, component, &path)?;
                }
            }
        }
        Ok(())
    }

    /// Transforms the staged databases and trees privately and records their final hashes.
    fn prepare_private(&self, journal: &mut JsValue) -> Result<()> {
        let invalid = || rejected("restore_journal_invalid");
        let staging = PathBuf::from(field(journal, "staging").ok_or_else(invalid)?);
        let exported_at = journal
            .get("manifest")
            .and_then(|manifest| field(manifest, "created_at"))
            .ok_or_else(invalid)?;
        if !planned(journal) {
            return Err(invalid());
        }
        let targets = Targets::of(journal)?;
        let generation = generation_of(journal);
        let root = self.backups().join(format!(".final-{generation}"));
        self.prepare_tree(&root)?;
        remove_tree_or_file(&root)?;
        let databases = root.join("databases");
        create_directories(&databases)?;
        for (key, name, _) in targets.databases() {
            let Some(destination) = destination(journal, key).filter(|d| d.staged) else {
                continue;
            };
            let staged = staging.join("databases").join(name);
            if !exists(&staged) {
                return Err(invalid());
            }
            if let Some(expected) = &destination.staged_database
                && hash_file(&staged)? != expected.sha256
            {
                return Err(rejected("restore_staged_hash_mismatch"));
            }
            let prepared = databases.join(name);
            fs::copy(staged, &prepared)?;
            sync_file(&prepared)?;
        }
        let memory = databases.join("memory.sqlite");
        if exists(&memory) {
            apply_sequence_floor(&memory, crate::sequences::floor(&self.store.vault())?)?;
            reconcile_restored_memory(&memory, &exported_at)?;
        }
        let mut hashes = Vec::new();
        for (key, name, _) in targets.databases() {
            if !destination(journal, key).is_some_and(|d| d.staged) {
                continue;
            }
            let prepared = databases.join(name);
            for component in [Component::Wal, Component::Shm] {
                remove_tree_or_file(&component.path(&prepared))?;
            }
            if !exists(&prepared) {
                return Err(rejected("restore_verify_failed"));
            }
            sync_file(&prepared)?;
            hashes.push((key, text(&hash_file(&prepared)?)));
        }
        let mut directories = Vec::new();
        for (key, target) in targets.trees() {
            let (Some(destination), Some(target)) =
                (destination(journal, key).filter(|d| d.staged), target)
            else {
                continue;
            };
            let staged = staging.join(prefix(key));
            if !exists(&staged) {
                return Err(invalid());
            }
            let brought = match &destination.staged_inventory {
                Some(inventory) => inventory.clone(),
                None => Inventory::read(&staged)?,
            };
            let expected = if destination.existed && destination.inventory.is_none() {
                None
            } else {
                Some(final_inventory(&destination))
            };
            let prepared = root.join("trees").join(prefix(key));
            self.prepare_tree(&prepared)?;
            remove_tree_or_file(&prepared)?;
            create_directories(&prepared)?;
            copy_files(&staged, &prepared, "", &|_| true)?;
            if destination.existed {
                let accept = |path: &str| {
                    !brought.files.iter().any(|file| file.path == path)
                        && destination
                            .inventory
                            .as_ref()
                            .is_none_or(|saved| saved.files.iter().any(|f| f.path == path))
                };
                let rollback = self.rollback(journal);
                for source in [
                    target.to_path_buf(),
                    rollback.join(key),
                    rollback.join(format!(".{key}.tmp")),
                ] {
                    copy_prior_extras(&source, &prepared, "", &accept)?;
                }
            }
            self.free(&prepared)?;
            retire_reserved_locks(&prepared)?;
            let actual = Inventory::read(&prepared)?;
            if expected.as_ref().is_some_and(|e| !actual.same(e)) {
                return Err(rejected(format!("restore_saved_missing:{key}")));
            }
            directories.push((
                key,
                object(vec![
                    ("existed", JsValue::Bool(true)),
                    ("inventory", expected.unwrap_or(actual).value()),
                ]),
            ));
            sync_tree(&prepared)?;
        }
        put(journal, "final_staging", text(&root.to_string_lossy()));
        put(journal, "restore_final_hashes", object(hashes));
        put(journal, "restore_final_directories", object(directories));
        put(journal, "updated_at", text(&capture::now()));
        durable::sync_directory(&databases)?;
        durable::sync_directory(&root)?;
        durable::sync_directory(&self.backups())
    }

    fn ensure_saved_directory(
        &self,
        journal: &mut JsValue,
        rollback: &Path,
        key: &str,
        target: &Path,
        destination: &Destination,
    ) -> Result<()> {
        if !destination.existed {
            return Ok(());
        }
        let saved = rollback.join(key);
        let refusal = |kind: &str| format!("{kind}:{key}");
        let Some(expected) = &destination.inventory else {
            return Err(self.indeterminate(journal, refusal("restore_saved_invalid")));
        };
        if exists(&saved) && directory_matches(&saved, expected) {
            return self.cleanup_reconstruction(rollback, key, false);
        }
        let direct = reconstruction_candidates(rollback, key)?
            .into_iter()
            .find(|path| *path != saved && directory_matches(path, expected));
        let ready = match direct {
            Some(path) => path,
            None => {
                if !union_contains(rollback, key, target, destination)? {
                    return Err(self.indeterminate(journal, refusal("restore_saved_invalid")));
                }
                if !exists(&saved) && exists(target) && directory_matches(target, expected) {
                    self.save_directory(journal, rollback, key, target, destination)?;
                    return self.cleanup_reconstruction(rollback, key, false);
                }
                self.rebuild_saved(journal, rollback, key, target, expected)?
            }
        };
        let old = rollback.join(format!(".{key}.old.{}", uuid::Uuid::new_v4()));
        self.free(&saved)?;
        self.free(&ready)?;
        if exists(&saved) && !self.move_durable(&saved, &old)? {
            return Err(self.indeterminate(journal, refusal("restore_saved_missing")));
        }
        if !self.move_durable(&ready, &saved)? {
            self.move_durable(&old, &saved)?;
            return Err(self.indeterminate(journal, refusal("restore_saved_missing")));
        }
        if !directory_matches(&saved, expected) {
            remove_tree_or_file(&saved)?;
            self.move_durable(&old, &saved)?;
            return Err(self.indeterminate(journal, refusal("restore_saved_invalid")));
        }
        remove_tree_or_file(&old)?;
        self.cleanup_reconstruction(rollback, key, false)
    }

    fn ensure_saved_group(
        &self,
        journal: &mut JsValue,
        rollback: &Path,
        key: &str,
        target: &Path,
        destination: &Destination,
    ) -> Result<()> {
        let group = rollback.join(key);
        let temp = rollback.join(format!(".{key}.tmp"));
        let expected: Vec<Component> = Component::ALL
            .into_iter()
            .filter(|component| destination.had(*component))
            .collect();
        let refusal =
            |kind: &str, component: Component| format!("{kind}:{key}:{}", component.name());
        if exists(&group) {
            for component in expected {
                if !self.saved_matches(rollback, key, destination, component) {
                    let reason = refusal("restore_saved_invalid", component);
                    return Err(self.indeterminate(journal, reason));
                }
            }
            return Ok(());
        }
        if exists(&temp) {
            for component in expected {
                let saved = temp.join(component.name());
                if file_generation(&saved, destination, component) == Generation::Saved {
                    continue;
                }
                let source = component.path(target);
                if file_generation(&source, destination, component) != Generation::Saved
                    || !self.move_durable(&source, &saved)?
                {
                    let reason = refusal("restore_saved_missing", component);
                    return Err(self.indeterminate(journal, reason));
                }
            }
            durable::sync_directory(&temp)?;
            if !self.move_durable(&temp, &group)? {
                return Err(self.indeterminate(journal, format!("restore_saved_missing:{key}")));
            }
            return Ok(());
        }
        if expected.is_empty() {
            return Ok(());
        }
        if !exists(target) {
            let reason = refusal("restore_saved_missing", Component::Database);
            return Err(self.indeterminate(journal, reason));
        }
        for component in expected {
            if file_generation(&component.path(target), destination, component) != Generation::Saved
            {
                let reason = refusal("restore_destination_unknown", component);
                return Err(self.indeterminate(journal, reason));
            }
        }
        self.save_database_group(journal, rollback, key, target, destination)
    }

    /// Publishes the private images. Destinations already at their final content are left alone.
    fn publish(&self, journal: &mut JsValue) -> Result<()> {
        let invalid = || rejected("restore_journal_invalid");
        let staged_root = PathBuf::from(field(journal, "final_staging").ok_or_else(invalid)?);
        if !planned(journal) || journal.get("manifest").is_none() {
            return Err(invalid());
        }
        let targets = Targets::of(journal)?;
        let rollback = self.rollback(journal);
        // Every private image is verified before a public name is touched.
        for (key, name, target) in targets.databases() {
            if !destination(journal, key).is_some_and(|d| d.staged) {
                continue;
            }
            let expected =
                final_hash(journal, key).ok_or_else(|| rejected("restore_final_hashes_missing"))?;
            if exists(target) && hash_file(target)? == expected {
                continue;
            }
            let prepared = staged_root.join("databases").join(name);
            if !(exists(&prepared) && hash_file(&prepared)? == expected) {
                return Err(self.indeterminate(journal, format!("restore_final_missing:{key}")));
            }
        }
        self.quarantine_unexpected_sidecars(journal)?;
        for (key, name, target) in targets.databases() {
            let Some(destination) = destination(journal, key) else {
                continue;
            };
            let refusal = |kind: &str| format!("{kind}:{key}:database");
            if destination.remove {
                if Component::ALL.iter().any(|c| exists(&c.path(target))) {
                    if !destination.existed {
                        let reason = refusal("restore_destination_unknown");
                        return Err(self.indeterminate(journal, reason));
                    }
                    self.ensure_saved_group(journal, &rollback, key, target, &destination)?;
                    if exists(target) {
                        self.remove_durable(target)?;
                    }
                }
                self.set_phase(journal, key, "database", "absent")?;
                continue;
            }
            if !destination.staged {
                continue;
            }
            let expected = final_hash(journal, key).unwrap_or_default();
            if exists(target) && hash_file(target)? == expected {
                continue;
            }
            self.ensure_saved_group(journal, &rollback, key, target, &destination)?;
            if exists(target) {
                return Err(self.indeterminate(journal, refusal("restore_destination_unknown")));
            }
            let prepared = staged_root.join("databases").join(name);
            if !self.move_durable(&prepared, target)? {
                return Err(self.indeterminate(journal, format!("restore_final_missing:{key}")));
            }
            if hash_file(target)? != expected {
                return Err(self.indeterminate(journal, refusal("restore_destination_invalid")));
            }
            self.set_phase(journal, key, "database", "installed")?;
        }
        for (key, target) in targets.trees() {
            let (Some(destination), Some(target)) =
                (destination(journal, key).filter(|d| d.staged), target)
            else {
                continue;
            };
            let (existed, expected) = final_directory(journal, key)
                .ok_or_else(|| rejected("restore_final_directories_missing"))?;
            let done = if existed {
                exists(target) && Inventory::read(target)?.same(&expected)
            } else {
                !exists(target)
            };
            if done {
                continue;
            }
            let prepared = staged_root.join("trees").join(prefix(key));
            self.free(&prepared)?;
            self.free(target)?;
            if destination.existed {
                self.ensure_saved_directory(journal, &rollback, key, target, &destination)?;
            }
            if exists(target) {
                let reason = format!("restore_destination_unknown:{key}");
                return Err(self.indeterminate(journal, reason));
            }
            if existed {
                let missing = format!("restore_final_missing:{key}");
                if !directory_matches(&prepared, &expected) {
                    return Err(self.indeterminate(journal, missing));
                }
                create_directories(parent(target))?;
                if !self.move_durable(&prepared, target)? {
                    return Err(self.indeterminate(journal, missing));
                }
                if !directory_matches(target, &expected) {
                    let reason = format!("restore_destination_invalid:{key}");
                    return Err(self.indeterminate(journal, reason));
                }
            }
            self.set_phase(journal, key, SAVING, "installed")?;
        }
        self.validate_destinations(journal, true)?;
        self.verify_published(journal, &targets)
    }

    fn verify_published(&self, journal: &mut JsValue, targets: &Targets) -> Result<()> {
        for (key, _, target) in targets.databases() {
            if !destination(journal, key).is_some_and(|d| d.remove) {
                continue;
            }
            for component in [Component::Wal, Component::Shm] {
                self.quarantine_sidecar(journal, key, component, &component.path(target))?;
            }
            if exists(target) {
                return Err(rejected(format!(
                    "restore_destination_invalid:{key}:database"
                )));
            }
        }
        for (key, target) in targets.trees() {
            let (Some(target), Some((existed, expected))) = (target, final_directory(journal, key))
            else {
                continue;
            };
            let intact = if existed {
                directory_matches(target, &expected)
            } else {
                !exists(target)
            };
            if !intact {
                return Err(rejected(format!("restore_destination_invalid:{key}")));
            }
        }
        let listed = journal
            .get("manifest")
            .and_then(|manifest| manifest.get("databases"));
        let Some(JsValue::Array(listed)) = listed else {
            return Ok(());
        };
        for database in listed {
            let target = match field(database, "name").as_deref() {
                Some("memory.sqlite") => &targets.databases[0],
                Some("hub.db") => &targets.databases[1],
                _ => &targets.databases[2],
            };
            let info = inspect_database(target)?;
            if info.quick_check != "ok" || info.foreign_key_check != 0 {
                return Err(rejected("restore_verify_failed"));
            }
        }
        Ok(())
    }

    /// Closes the journal once the final images are public and verified.
    fn complete(&self, journal: &JsValue) -> Result<()> {
        if state_of(journal) != "final_prepared" {
            return Err(rejected("restore_journal_invalid"));
        }
        let mut complete = journal.clone();
        set_state(&mut complete, "restore_complete", None);
        self.save(&complete)?;
        self.finalize(&mut complete)
    }

    fn planned_capture(&self, journal: &JsValue) -> Result<Option<PathBuf>> {
        let Some(snapshot) = field(journal, "snapshot") else {
            return Ok(None);
        };
        let backup = field(journal, "backup_id").unwrap_or_default();
        let expected = self.backups().join(format!("{backup}.ahb"));
        if !is_snapshot_id(&backup)
            || hub_js::path::resolve(Path::new(&snapshot))? != hub_js::path::resolve(&expected)?
        {
            return Err(rejected("snapshot_restore_pending"));
        }
        Ok(Some(expected))
    }

    fn validate_restore(&self, journal: &JsValue) -> Result<()> {
        let pending = || rejected("snapshot_restore_pending");
        let targets = Targets::of(journal)?;
        let staging = field(journal, "staging").ok_or_else(pending)?;
        let configured = &self.store.targets;
        let same = targets.databases.iter().eq(configured.databases().iter())
            && targets.trees[0].as_ref() == Some(&configured.originals)
            && targets.trees[1].as_ref() == Some(&configured.recordings)
            && targets.trees[2] == configured.desktop_recordings;
        let backups = hub_js::path::resolve(&self.backups())?;
        let generation = generation_of(journal);
        let at = |path: &str, name: String| -> Result<bool> {
            Ok(hub_js::path::resolve(Path::new(path))? == backups.join(name))
        };
        let outside = |path: &str| -> Result<bool> {
            Ok(!hub_js::path::resolve(Path::new(path))?.starts_with(&backups))
        };
        if !same || !at(&staging, format!(".restore-{generation}"))? {
            return Err(pending());
        }
        if let Some(snapshot) = field(journal, "snapshot")
            && outside(&snapshot)?
        {
            return Err(pending());
        }
        if let Some(root) = field(journal, "final_staging")
            && !at(&root, format!(".final-{generation}"))?
        {
            return Err(pending());
        }
        Ok(())
    }

    fn authenticate(&self, manifest: &JsValue) -> Result<()> {
        let key_id = manifest.get("auth").and_then(|auth| field(auth, "key_id"));
        let authentic = backup_auth_keys(&self.store.vault(), key_id.as_deref())?
            .iter()
            .filter(|item| key_id.as_ref().is_none_or(|id| *id == item.generation))
            .any(|item| is_authentic(manifest, &item.key));
        if !authentic {
            return Err(rejected("snapshot_auth_invalid"));
        }
        Ok(())
    }

    /// Applies a staged restore. `active` follows the journal as it advances.
    fn apply(&self, pending: &JsValue, active: &mut JsValue) -> Result<()> {
        let manifest = pending
            .get("manifest")
            .ok_or_else(|| rejected("snapshot_restore_pending"))?;
        if pending.get("authenticated") != Some(&JsValue::Bool(false)) {
            self.authenticate(manifest)?;
        }
        let staging = PathBuf::from(field(pending, "staging").unwrap_or_default());
        verify_staged(&staging, &format::validate(manifest.clone(), 0)?)?;
        let targets = Targets::of(pending)?;
        Self::consolidate(&targets)?;
        let mut next = pending.clone();
        let plan = self.build_plan(&next)?;
        put(&mut next, "restore_plan", plan);
        self.validate_destinations(&mut next, false)?;
        set_state(&mut next, "restoring", None);
        *active = next;
        let generation = generation_of(active);
        write_restore_markers(
            &targets.databases,
            &journal_file(self.directory(), &generation).to_string_lossy(),
            &generation,
        )?;
        self.save(active)?;
        let snapshot = active.get("snapshot").cloned().unwrap_or(JsValue::Null);
        self.store.vault().save(
            "p2p-reconcile-pending",
            &Secret::new(object(vec![
                ("at", text(&capture::now())),
                ("snapshot", snapshot),
            ])),
        )?;
        self.prepare_private(active)?;
        let mut prepared = active.clone();
        set_state(&mut prepared, "final_prepared", None);
        self.save(&prepared)?;
        *active = prepared;
        self.publish(active)?;
        self.complete(active)
    }

    fn recovered(&self, action: RecoveryAction) -> Result<Recovery> {
        Ok(Recovery {
            action,
            warnings: self.diagnostics.pending()?,
            error: None,
        })
    }

    fn recover_journals(&self, recovery_files: &[PathBuf]) -> Result<Recovery> {
        self.cleanup_temps(recovery_files)?;
        if let Some(reason) = restore_pending_reason(self.directory())?
            && matches!(
                reason.as_str(),
                "restore_orphan_rollback"
                    | "restore_pending"
                    | "restore_final_pending"
                    | "journal_invalid"
            )
        {
            return Err(rejected(format!("snapshot_restore_pending:{reason}")));
        }
        self.sweep_orphan_pauses()?;
        let mut journals = read_journals(self.directory())?;
        self.preflight(&journals)?;
        for journal in &mut journals {
            if self.complete_warnings(&mut journal.value)? {
                self.save(&journal.value)?;
            }
        }
        // The diagnostics file can outlive its journal and still carry intents.
        self.complete_warnings(&mut object(vec![("generation", text(""))]))?;
        for journal in &journals {
            if matches!(
                journal.state.as_str(),
                "restore_prepared" | "restoring" | "final_prepared" | "indeterminate"
            ) && journal.value.get("targets").is_some()
            {
                write_restore_markers(
                    &Targets::of(&journal.value)?.databases,
                    &journal.path.to_string_lossy(),
                    &journal.generation,
                )?;
            }
        }
        if let Some(blocked) = journals.iter().find(|j| j.state == "indeterminate") {
            let reason = field(&blocked.value, "error").unwrap_or_else(|| "unknown".to_owned());
            return Err(Error::Recovery {
                code: Some(first_segment(&reason, "snapshot_restore_indeterminate")),
                message: format!("snapshot_restore_indeterminate:{reason}"),
            });
        }
        let restores: Vec<&Journal> = journals
            .iter()
            .filter(|j| {
                matches!(
                    j.state.as_str(),
                    "restore_prepared" | "restoring" | "final_prepared"
                )
            })
            .collect();
        if restores.len() > 1 {
            return Err(rejected("snapshot_restore_pending"));
        }
        let mut changed = self.settle_captures(&journals)?;
        changed |= self.sweep_orphan_artifacts(&journals)?;
        let Some(pending) = restores.first() else {
            for file in self.store.targets.databases() {
                changed |= remove_restore_marker(&file)?;
            }
            return self.recovered(if changed {
                RecoveryAction::Discarded
            } else {
                RecoveryAction::None
            });
        };
        self.resume_restore(&pending.value)
    }

    fn resume_restore(&self, pending: &JsValue) -> Result<Recovery> {
        let refused = || rejected("snapshot_restore_pending");
        if pending.get("manifest").is_none() {
            return Err(refused());
        }
        self.validate_restore(pending)?;
        let targets = Targets::of(pending)?;
        let generation = generation_of(pending);
        let state = state_of(pending);
        let staging = PathBuf::from(field(pending, "staging").unwrap_or_default());
        let mut active = pending.clone();
        if state == "restore_prepared" && !exists(&staging) {
            // The staged payload did not survive: keep the live generation.
            set_state(&mut active, "rolled_back", Some("restore_staging_missing"));
            self.save(&active)?;
            clear_restore_markers(&targets.databases, &generation)?;
            return self.recovered(RecoveryAction::Discarded);
        }
        if state == "restoring" {
            if !planned(pending) {
                return Err(refused());
            }
            if let Err(error) = self.roll_back(&mut active) {
                return Err(self.rollback_failure("interrupted", &error));
            }
            set_state(&mut active, "rolled_back", Some("restore_interrupted"));
            self.save(&active)?;
            clear_restore_markers(&targets.databases, &generation)?;
            return Err(rejected("snapshot_recovery_failed:interrupted"));
        }
        let finishing = state == "final_prepared";
        let outcome = if finishing {
            if pending.get("restore_final_hashes").is_none()
                || pending.get("final_staging").is_none()
            {
                return Err(rejected(
                    "snapshot_recovery_pending:snapshot_restore_pending",
                ));
            }
            self.publish(&mut active)
                .and_then(|()| self.complete(&active))
        } else {
            self.apply(pending, &mut active)
        };
        let Err(error) = outcome else {
            return self.recovered(RecoveryAction::Restored);
        };
        let message = error.to_string();
        if message == busy().to_string() {
            return Err(error);
        }
        if self.indeterminate.get() {
            let message = format!("snapshot_restore_indeterminate:{message}");
            return Err(Error::recovery(&error, message));
        }
        // Once `final_prepared` is durable a failure is retried forward at the next start:
        // rolling back could discard a partially published set.
        if finishing || state_of(&active) == "final_prepared" {
            let message = format!("snapshot_recovery_pending:{message}");
            return Err(Error::recovery(&error, message));
        }
        if let Err(rollback) = self.roll_back(&mut active) {
            return Err(self.rollback_failure(&message, &rollback));
        }
        set_state(&mut active, "rolled_back", Some(&message));
        self.save(&active)?;
        clear_restore_markers(&targets.databases, &generation)?;
        let message = format!("snapshot_recovery_failed:{message}");
        Err(Error::recovery(&error, message))
    }

    fn rollback_failure(&self, cause: &str, rollback: &Error) -> Error {
        if self.indeterminate.get() {
            let message = format!("snapshot_restore_indeterminate:{rollback}");
            return Error::recovery(rollback, message);
        }
        let message = format!("snapshot_recovery_failed:{cause};rollback:{rollback}");
        Error::recovery(rollback, message)
    }

    /// Discards or closes the journals that are not a pending restore.
    fn settle_captures(&self, journals: &[Journal]) -> Result<bool> {
        let backups = self.backups();
        let mut changed = false;
        for journal in journals {
            let generation = &journal.generation;
            let temp = backups.join(format!(".tmp-{generation}"));
            let state = journal.state.as_str();
            let mut value = journal.value.clone();
            if matches!(state, "preparing" | "failed" | "published") && self.owns(&temp, &value) {
                self.remove_durable(&temp)?;
                changed = true;
            }
            match state {
                "preparing" => {
                    let planned = self.planned_capture(&value)?.filter(|path| exists(path));
                    if exists(&temp) {
                        self.set_aside(&temp)?;
                        changed = true;
                    }
                    // A retry authenticates and inspects the archive again before using it.
                    let upgrade = value.get("manifest").is_some_and(|manifest| {
                        manifest.get("upgrade").is_some()
                            && field(manifest, "id") == Some(journal.backup_id.clone())
                            && field(manifest, "generation") == Some(generation.clone())
                    });
                    if upgrade
                        && field(&value, "reason").as_deref() == Some("upgrade-v1")
                        && planned.is_some()
                    {
                        set_state(&mut value, "published", None);
                        self.save(&value)?;
                        changed = true;
                        continue;
                    }
                    if let Some(planned) = planned {
                        self.set_aside(&planned)?;
                        changed = true;
                    }
                    set_state(&mut value, "failed", Some("capture_interrupted"));
                    self.save(&value)?;
                }
                "published" => {
                    if exists(&temp) {
                        self.set_aside(&temp)?;
                        changed = true;
                    }
                }
                // A terminal journal never trusts the public path again.
                "restore_complete" | "closed" => {
                    self.finalize(&mut value).map_err(|error| {
                        if error.to_string() == busy().to_string() {
                            error
                        } else {
                            let message = format!("snapshot_restore_cleanup_pending:{error}");
                            Error::recovery(&error, message)
                        }
                    })?;
                    changed = true;
                }
                "failed" | "rolled_back" => {
                    for prefix in [".restore", ".rollback"] {
                        let path = backups.join(format!("{prefix}-{generation}"));
                        if exists(&path) {
                            self.set_aside(&path)?;
                            changed = true;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(changed)
    }

    /// The temporary directory is the one the journal made, and its maker is gone.
    fn owns(&self, temp: &Path, journal: &JsValue) -> bool {
        journal
            .get("capture_owner")
            .and_then(super::store::Owner::read)
            .is_some_and(|owner| owner.may_remove(temp, false))
    }

    /// A live lock of an earlier recorder is found before any recovery step moves data.
    fn preflight(&self, journals: &[Journal]) -> Result<()> {
        let mut paths = Vec::new();
        for journal in journals {
            if journal.value.get("targets").is_some() {
                paths.extend(Targets::of(&journal.value)?.trees.into_iter().flatten());
            }
            for prefix in [".restore", ".rollback", ".final"] {
                paths.push(
                    self.backups()
                        .join(format!("{prefix}-{}", journal.generation)),
                );
            }
        }
        paths.iter().try_for_each(|path| self.free(path))
    }

    fn cleanup_temps(&self, lock_files: &[PathBuf]) -> Result<()> {
        remove_abandoned(&self.backups(), &journal_temp);
        for file in lock_files {
            let marker = marker_name(file)?;
            let directory = restore_marker_path(file)?;
            remove_abandoned(parent(&directory), &|base| base == marker);
        }
        Ok(())
    }

    fn marker_left(&self, lock_files: &[PathBuf]) -> Result<bool> {
        for file in lock_files {
            let marker = restore_marker_path(file)?;
            let name = marker_name(file)?;
            if exists(&marker) || has_abandoned(parent(&marker), &|base| base == name) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn desktop_leftovers(&self) -> bool {
        self.store
            .targets
            .desktop_recordings
            .as_deref()
            .is_some_and(|directory| {
                names(directory).iter().any(|name| {
                    name.starts_with(".backup-pause-") || is_reserved_recordings_lock_name(name)
                })
            })
    }

    /// Whether anything needs the exclusive locks. Visible warnings alone do not.
    fn needed(&self, recovery_files: &[PathBuf]) -> Result<bool> {
        let backups = self.backups();
        let found = names(&backups);
        for journal in read_journals(self.directory())? {
            let has =
                |prefix: &str| exists(&backups.join(format!("{prefix}-{}", journal.generation)));
            let needed = match journal.state.as_str() {
                "published" => has(".tmp"),
                "failed" | "rolled_back" => has(".restore") || has(".rollback"),
                _ => true,
            };
            if needed {
                return Ok(true);
            }
        }
        Ok(found.iter().any(|name| is_leftover(name))
            || has_abandoned(&backups, &journal_temp)
            || self.marker_left(recovery_files)?
            || self.desktop_leftovers()
            || self.diagnostics.has_intents()?)
    }

    fn pending(&self) -> Result<bool> {
        let backups = self.backups();
        let found = match fs::read_dir(&backups) {
            Ok(_) => names(&backups),
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error).at(&backups),
        };
        let databases = self.store.targets.databases();
        if found.iter().any(|name| {
            name == "journal.json"
                || name.starts_with("journal-") && name.ends_with(".json")
                || name == "restore-diagnostics.json"
                || is_leftover(name)
        }) || has_abandoned(&backups, &journal_temp)
            || has_abandoned(&backups, &diagnostics_temp)
        {
            return Ok(true);
        }
        for path in data_lock_paths(&databases)? {
            if admission_for_lock(&path)? == Admission::ClosedPending {
                return Ok(true);
            }
        }
        Ok(self.marker_left(&databases)? || self.desktop_leftovers())
    }

    /// The data lock files of the configuration and of every journal.
    fn recovery_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = self.store.targets.databases().to_vec();
        for journal in read_journals(self.directory())? {
            if journal.value.get("targets").is_some() {
                files.extend(Targets::of(&journal.value)?.databases);
            }
        }
        unique_lock_targets(files)
    }

    /// Runs the recovery under the exclusive data locks.
    fn recover_exclusive(&self, files: &[PathBuf]) -> Result<Recovery> {
        let owners: Vec<String> = data_lock_paths(files)?
            .iter()
            .filter_map(|path| lock_owner(path))
            .map(|owner| owner.pid.to_string())
            .collect();
        let detail = if owners.is_empty() {
            String::new()
        } else {
            format!(";owners={}", owners.join(","))
        };
        let locks = acquire_file_locks(files, LockOptions::default())
            .map_err(|error| Error::recovery(&error, format!("restore_pending:{error}{detail}")))?;
        let outcome = match self.recover_journals(files) {
            Err(error) if error.to_string() == "legacy_recordings_lock_busy" => self.recover_busy(),
            outcome => outcome,
        };
        let released = locks.release();
        let outcome = outcome.and_then(|recovery| released.map(|()| recovery));
        outcome.map_err(|error| {
            let message = error.to_string();
            if detail.is_empty() || message == busy().to_string() {
                error
            } else {
                Error::recovery(&error, format!("{message}{detail}"))
            }
        })
    }

    /// Records that a recorder of an earlier build blocks the recovery, without failing the start.
    fn recover_busy(&self) -> Result<Recovery> {
        let path = self.busy_tree.borrow().clone().unwrap_or_default();
        let entry = read_journals(self.directory())?.into_iter().find(|j| {
            matches!(
                j.state.as_str(),
                "restore_prepared"
                    | "restoring"
                    | "final_prepared"
                    | "restore_complete"
                    | "closed"
                    | "indeterminate"
            )
        });
        let generation = entry.as_ref().map_or("unknown", |j| j.generation.as_str());
        let path = path.to_string_lossy();
        let id = hex::encode(Sha256::digest(
            format!("legacy_recordings_lock_busy\0{generation}\0{path}").as_bytes(),
        ));
        let mut fields = vec![
            ("id", text(&id)),
            ("code", text("legacy_recordings_lock_busy")),
        ];
        if let Some(entry) = &entry {
            fields.push(("generation", text(&entry.generation)));
        }
        fields.extend([
            ("path", text(&path)),
            ("message", text("legacy_recordings_lock_busy")),
            ("status", text("blocked")),
            ("updated_at", text(&capture::now())),
        ]);
        let warning = object(fields);
        match entry {
            Some(entry) => {
                let mut next = entry.value;
                put(&mut next, "error", text("legacy_recordings_lock_busy"));
                put(&mut next, "updated_at", text(&capture::now()));
                self.record(&mut next, &warning)?;
                self.save(&next)?;
            }
            None => {
                self.diagnostics.upsert(&warning)?;
            }
        }
        let mut recovery = self.recovered(RecoveryAction::None)?;
        recovery.error = Some("legacy_recordings_lock_busy".to_owned());
        Ok(recovery)
    }
}

/// A file or directory an interrupted capture, verification or restore leaves behind.
fn is_leftover(name: &str) -> bool {
    verification_name(name)
        || [".tmp-", ".restore-", ".rollback-", ".final-"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// What a finished restore leaves in a directory: the previous files and the ones it brings.
fn final_inventory(destination: &Destination) -> Inventory {
    let brought = destination
        .staged_inventory
        .as_ref()
        .map_or(&[][..], |inventory| &inventory.files);
    let paths: HashSet<&str> = brought.iter().map(|file| file.path.as_str()).collect();
    let prior = destination
        .inventory
        .as_ref()
        .filter(|_| destination.existed)
        .map_or(&[][..], |inventory| &inventory.files);
    Inventory::of(
        prior
            .iter()
            .filter(|file| !paths.contains(file.path.as_str()))
            .chain(brought)
            .cloned()
            .collect(),
    )
}

/// `reason.split(":", 1)[0] || fallback`.
fn first_segment(reason: &str, fallback: &str) -> String {
    let first = reason.split(':').next().unwrap_or_default();
    if first.is_empty() { fallback } else { first }.to_owned()
}

impl SnapshotStore {
    /// Whether a start has to recover before opening the databases.
    pub fn recovery_pending(&self) -> Result<bool> {
        Engine::new(self).pending()
    }

    /// Discards interrupted captures and completes or rolls back a staged restore. Runs before
    /// any service opens a database.
    pub fn recover_at_startup(&self) -> Result<Recovery> {
        let engine = Engine::new(self);
        if !engine.pending()? {
            return Ok(Recovery {
                action: RecoveryAction::None,
                warnings: Vec::new(),
                error: None,
            });
        }
        engine.diagnostics.start_recovery();
        let backups = self.backups();
        // The diagnostics temporaries never force the data exclusive path.
        if has_abandoned(&backups, &diagnostics_temp) {
            let cleaned = engine.diagnostics.locked(|| {
                remove_abandoned(&backups, &diagnostics_temp);
                Ok(())
            });
            if let Err(error) = cleaned
                && error.to_string() != busy().to_string()
            {
                return Err(error);
            }
        }
        self.locked(|| {
            let databases = self.targets.databases();
            let mut closed = false;
            for path in data_lock_paths(&databases)? {
                closed |= admission_for_lock(&path)? == Admission::ClosedPending;
            }
            // A journal can name destinations outside the configuration.
            let files = engine.recovery_files()?;
            if !closed {
                let shared = acquire_shared_locks(&databases, LockOptions::default())?;
                let needed = engine.needed(&files);
                drop(shared);
                if !needed? {
                    return engine.recovered(RecoveryAction::None);
                }
            }
            engine.recover_exclusive(&files)
        })
    }

    /// The warnings of past restores a person has not acknowledged.
    pub fn restore_warnings(&self) -> Result<Vec<JsValue>> {
        Diagnostics::new(&self.directory).pending()
    }

    pub fn mark_restore_warnings_logged(&self, ids: &[String]) -> Result<()> {
        match Diagnostics::new(&self.directory).stamp(ids, "logged_at") {
            Err(error) if error.to_string() != busy().to_string() => Err(error),
            _ => Ok(()),
        }
    }

    /// Returns the ids acknowledged now and the ones that already were.
    pub fn acknowledge_restore_warnings(
        &self,
        ids: &[String],
    ) -> Result<(Vec<String>, Vec<String>)> {
        Diagnostics::new(&self.directory).stamp(ids, "acknowledged_at")
    }
}
