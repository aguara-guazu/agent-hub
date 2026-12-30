//! Verification and staging of a restore. The destinations are replaced at the next start.

use super::archive::{stage_entry_observed, verify_observed};
use super::capture::{self, inspect_database, list_files, verify_version_references};
use super::format::{
    EntryKind, MAX_ENTRY_BYTES, MAX_TOTAL_BYTES, Manifest, read_header, safe_entry_name,
};
use super::journal::{JournalError, journal_file, write_journal};
use super::store::SnapshotStore;
use crate::backup_key::backup_auth_keys;
use crate::locks::{
    LockOptions, LockProbe, acquire_file_locks, is_reserved_recordings_lock_name, probe_lock_state,
};
use crate::platform::{available_space, stat_file, stat_path};
use crate::restore::{restore_pending_reason, write_restore_markers};
use crate::{Error, Result, durable};
use hub_js::path::realpath_sync;
use hub_js::{JsString, JsValue};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

const LEGACY_LOCK: &str = ".agenthub.recordings.lock";

#[derive(Default)]
pub struct PrepareOptions<'a> {
    pub allow_unauthenticated: bool,
    /// Identifier of the backup the person chose; the file must hold it, authenticated.
    pub expected_id: Option<&'a str>,
    /// Runs under the exclusive data locks, before anything is written. An error refuses.
    pub precondition: Option<Box<dyn FnOnce() -> Result<()> + 'a>>,
}

/// A staged restore. The process has to restart to apply it.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub generation: String,
    pub staging: PathBuf,
}

fn rejected(code: &str) -> Error {
    Error::rejected(code)
}

/// Removes the staged copy of an archive from outside the profile, unless a journal names it.
struct Source {
    path: PathBuf,
    temporary: bool,
}

impl Drop for Source {
    fn drop(&mut self) {
        if self.temporary {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A restore published but not confirmed durable: only a restart can tell which side holds.
fn durability_unknown(error: &Error) -> Error {
    crate::log::report("restore durability unknown", error);
    Error::Rejected {
        code: "restart_required".to_owned(),
        status: 503,
    }
}

fn reserved_lock_directories(root: &Path) -> Vec<PathBuf> {
    fn walk(directory: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let entries: Vec<_> = entries.flatten().collect();
        if entries.iter().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(is_reserved_recordings_lock_name)
        }) {
            found.push(directory.to_path_buf());
        }
        for entry in entries {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                walk(&entry.path(), found);
            }
        }
    }
    let mut found = Vec::new();
    if fs::symlink_metadata(root).is_ok_and(|info| info.is_dir()) {
        walk(root, &mut found);
    }
    found
}

/// Refuses while a recorder of an earlier build holds its lock inside `root`.
pub(super) fn assert_reserved_locks_free(root: &Path) -> Result<()> {
    for directory in reserved_lock_directories(root) {
        let legacy = directory.join(LEGACY_LOCK);
        let mut sidecar = legacy.clone().into_os_string();
        sidecar.push(".sqlite");
        if Path::new(&sidecar).exists() && probe_lock_state(&legacy, false)? != LockProbe::Free {
            return Err(rejected("legacy_recordings_lock_busy"));
        }
    }
    Ok(())
}

pub(super) fn retire_reserved_locks(root: &Path) -> Result<()> {
    let mut directories = reserved_lock_directories(root);
    directories.sort_by_key(|directory| std::cmp::Reverse(directory.as_os_str().len()));
    for directory in directories {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if !entry
                .file_name()
                .to_str()
                .is_some_and(is_reserved_recordings_lock_name)
            {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        durable::sync_directory(&directory)?;
    }
    Ok(())
}

fn is_database_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy().to_ascii_lowercase();
        [".sqlite", ".db", ".lock", "-wal", "-shm", "-journal"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
    })
}

fn file_sha256(file: &mut File) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(buffer.get(..read).unwrap_or_default());
    }
}

fn staged_path(staging: &Path, name: &str) -> Result<PathBuf> {
    let mut path = staging.to_path_buf();
    path.extend(safe_entry_name(name)?);
    Ok(path)
}

/// Every staged entry is a plain file with the stated content, and nothing else is there.
pub(super) fn verify_staged(staging: &Path, manifest: &Manifest) -> Result<()> {
    let mismatch = || rejected("snapshot_restore_hash_mismatch");
    let mut total: u64 = 0;
    let mut expected = HashSet::new();
    for entry in &manifest.entries {
        let path = staged_path(staging, &entry.name)?;
        if !path.exists() {
            return Err(mismatch());
        }
        // Staged entries are private copies: this process holds no lock on them.
        let mut file = File::open(&path)?;
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(mismatch());
        }
        let (held, found) = (stat_file(&file)?, stat_path(&path)?);
        if (held.dev, held.ino) != (found.dev, found.ino) {
            return Err(mismatch());
        }
        total = total.saturating_add(entry.raw_bytes);
        if total > MAX_TOTAL_BYTES {
            return Err(rejected("snapshot_too_large"));
        }
        if file_sha256(&mut file)? != entry.raw_sha256 {
            return Err(mismatch());
        }
        expected.insert(path);
    }
    let mut directories: HashSet<PathBuf> = manifest
        .directories
        .iter()
        .map(|name| staged_path(staging, name))
        .collect::<Result<_>>()?;
    for path in &expected {
        directories.extend(
            path.ancestors()
                .skip(1)
                .take_while(|parent| *parent != staging)
                .map(Path::to_path_buf),
        );
    }
    let mut found = 0;
    let mut pending = vec![staging.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let (path, kind) = (entry.path(), entry.file_type()?);
            if kind.is_symlink() {
                return Err(mismatch());
            }
            if kind.is_dir() {
                if !directories.contains(&path) {
                    return Err(rejected("snapshot_restore_unexpected_entry"));
                }
                pending.push(path);
            } else if kind.is_file() {
                if !expected.contains(&path) {
                    return Err(rejected("snapshot_restore_unexpected_entry"));
                }
                found += 1;
            }
        }
    }
    if found != expected.len() {
        return Err(mismatch());
    }
    for database in &manifest.databases {
        let info = inspect_database(&staged_path(staging, &database.entry)?)?;
        let counts = database.record.get("counts").unwrap_or(&JsValue::Null);
        if info.quick_check != "ok" || info.foreign_key_check != 0 || !info.matches_counts(counts) {
            return Err(rejected("snapshot_restore_integrity_failed"));
        }
    }
    // Every version of the restored memory keeps its original.
    let memory = manifest
        .databases
        .iter()
        .find(|database| database.name == "memory.sqlite")
        .ok_or_else(|| rejected("snapshot_manifest_invalid"))?;
    let originals: Vec<&str> = manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::Original)
        .map(|entry| entry.name.as_str())
        .collect();
    verify_version_references(&staged_path(staging, &memory.entry)?, &originals)?;
    for name in originals {
        if !staged_path(staging, name)?.exists() {
            return Err(rejected("snapshot_restore_originals_missing"));
        }
    }
    Ok(())
}

impl SnapshotStore {
    /// Verifies, extracts and authenticates a backup into staging, and leaves the journal and the
    /// markers that make the next start apply it.
    pub fn prepare_restore(
        &self,
        snapshot: &Path,
        options: PrepareOptions<'_>,
    ) -> Result<Prepared> {
        self.locked(|| {
            // Source reading and archive hashes happen before any data handle is suspended.
            let mut source = self.stage_source(snapshot)?;
            let (manifest, authenticated) = self.authenticate(&source.path, &options)?;
            let locks = acquire_file_locks(&self.targets.databases(), LockOptions::default())?;
            let outcome = self.stage_restore(&mut source, &manifest, authenticated, options);
            let released = locks.release();
            let prepared = outcome?;
            released?;
            Ok(prepared)
        })
    }

    fn stage_source(&self, snapshot: &Path) -> Result<Source> {
        let target = hub_js::path::resolve(snapshot)?;
        // Never opened here: closing a descriptor of a database or lock this process holds
        // would drop its locks. Links are followed before the name is judged. Windows does not even
        // open a folder, which would look like a lack of permission.
        let real = realpath_sync(&target)?;
        if is_database_name(&real) || real.is_dir() {
            return Err(rejected("snapshot_format_invalid"));
        }
        let root = hub_js::path::resolve(&self.backups())?;
        if target.starts_with(&root) {
            return Ok(Source {
                path: target,
                temporary: false,
            });
        }
        let mut input = File::open(&target)?;
        if !input.metadata()?.is_file() {
            return Err(rejected("snapshot_format_invalid"));
        }
        let local = self
            .backups()
            .join(format!(".restore-source-{}", uuid::Uuid::new_v4()));
        let mut out = durable::create_new(&local)?;
        let source = Source {
            path: local,
            temporary: true,
        };
        std::io::copy(&mut input, &mut out)?;
        out.sync_all()?;
        Ok(source)
    }

    fn authenticate(&self, path: &Path, options: &PrepareOptions<'_>) -> Result<(Manifest, bool)> {
        let vault = self.vault();
        let changed = || rejected("snapshot_identity_changed");
        match verify_observed(&vault, path, true, self.progress()) {
            Ok(manifest) => match options.expected_id {
                Some(id) if manifest.id != id => Err(changed()),
                _ => Ok((manifest, true)),
            },
            Err(error) => {
                if error.to_string() != "snapshot_auth_invalid"
                    || options.expected_id.is_some()
                    || !backup_auth_keys(&vault, None)?.is_empty()
                {
                    return Err(error);
                }
                let manifest = verify_observed(&vault, path, false, self.progress())?;
                if !options.allow_unauthenticated {
                    return Err(rejected("snapshot_auth_confirmation_required"));
                }
                Ok((manifest, false))
            }
        }
    }

    fn stage_restore(
        &self,
        source: &mut Source,
        manifest: &Manifest,
        authenticated: bool,
        options: PrepareOptions<'_>,
    ) -> Result<Prepared> {
        if let Some(precondition) = options.precondition {
            precondition()?;
        }
        if restore_pending_reason(&self.directory)?.is_some() {
            return Err(rejected("snapshot_restore_pending"));
        }
        let trees: Vec<&Path> = [&self.targets.originals, &self.targets.recordings]
            .into_iter()
            .chain(self.targets.desktop_recordings.as_ref())
            .map(PathBuf::as_path)
            .collect();
        for tree in &trees {
            assert_reserved_locks_free(tree)?;
        }
        for tree in &trees {
            retire_reserved_locks(tree)?;
        }
        let staging = self
            .backups()
            .join(format!(".restore-{}", manifest.generation));
        if staging.exists() {
            return Err(rejected("snapshot_restore_pending"));
        }
        let published = self
            .stage_entries(&source.path, manifest, &staging)
            .map_err(|error| JournalError {
                error,
                published: false,
            })
            .and_then(|()| {
                let journal = self.restore_journal(&source.path, &staging, manifest, authenticated);
                write_journal(&self.directory, &journal)
            });
        // A journal of this generation exists beforehand when the backup was made here: only
        // the write itself tells whether the restore was published.
        if let Err(failure) = published {
            if failure.published {
                source.temporary = false;
                return Err(durability_unknown(&failure.error));
            }
            let _ = fs::remove_dir_all(&staging);
            return Err(failure.error);
        }
        source.temporary = false;
        // The marker is durable before startup can transform any destination.
        write_restore_markers(
            &self.targets.databases(),
            &journal_file(&self.directory, &manifest.generation).to_string_lossy(),
            &manifest.generation,
        )
        .map_err(|error| durability_unknown(&error))?;
        Ok(Prepared {
            generation: manifest.generation.clone(),
            staging,
        })
    }

    fn stage_entries(&self, source: &Path, manifest: &Manifest, staging: &Path) -> Result<()> {
        capture::private_directory(staging, true)?;
        let declared = manifest
            .value
            .get("total_uncompressed")
            .and_then(|value| match value {
                JsValue::Number(x) if *x >= 0.0 => Some(*x),
                _ => None,
            })
            .ok_or_else(|| rejected("snapshot_manifest_invalid"))?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let declared = declared as u128;
        if declared > u128::from(MAX_TOTAL_BYTES)
            || available_space(staging)? < declared + u128::from(self.current_size()?)
        {
            return Err(rejected("snapshot_insufficient_space"));
        }
        self.assert_destination_space(manifest)?;
        for directory in &manifest.directories {
            capture::private_directory(&staged_path(staging, directory)?, true)?;
        }
        let mut archive = File::open(source)?;
        // The offsets of the entries belong to the header of this same file.
        if read_header(&mut archive)?.value != manifest.value {
            return Err(rejected("snapshot_path_changed"));
        }
        let mut total: u64 = 0;
        for entry in &manifest.entries {
            if entry.raw_bytes > MAX_ENTRY_BYTES {
                return Err(rejected("snapshot_entry_too_large"));
            }
            total = total.saturating_add(entry.raw_bytes);
            if total > MAX_TOTAL_BYTES {
                return Err(rejected("snapshot_too_large"));
            }
            stage_entry_observed(&mut archive, manifest, entry, staging, self.progress())?;
        }
        verify_staged(staging, manifest)
    }

    fn restore_journal(
        &self,
        source: &Path,
        staging: &Path,
        manifest: &Manifest,
        authenticated: bool,
    ) -> JsValue {
        let text = |value: &str| JsValue::String(value.into());
        let path = |value: &Path| text(&value.to_string_lossy());
        let object = |fields: Vec<(&str, JsValue)>| {
            JsValue::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| (JsString::from(key), value))
                    .collect(),
            )
        };
        let mut targets = vec![
            ("memoryDb", path(&self.targets.memory_db)),
            ("hubDb", path(&self.targets.hub_db)),
            ("decisionsDb", path(&self.targets.decisions_db)),
            ("originals", path(&self.targets.originals)),
            ("recordings", path(&self.targets.recordings)),
        ];
        if let Some(desktop) = &self.targets.desktop_recordings {
            targets.push(("desktopRecordings", path(desktop)));
        }
        object(vec![
            ("generation", text(&manifest.generation)),
            ("backup_id", text(&manifest.id)),
            ("state", text("restore_prepared")),
            ("snapshot", path(source)),
            ("staging", path(staging)),
            ("targets", object(targets)),
            ("manifest", manifest.value.clone()),
            ("authenticated", JsValue::Bool(authenticated)),
            ("updated_at", text(&capture::now())),
        ])
    }

    fn current_size(&self) -> Result<u64> {
        let mut total = 0;
        let databases = self.targets.databases();
        let trees = [&self.targets.originals, &self.targets.recordings]
            .into_iter()
            .chain(self.targets.desktop_recordings.as_ref());
        for path in databases.iter().chain(trees) {
            let info = match fs::symlink_metadata(path) {
                Ok(info) => info,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if info.is_file() {
                total += info.len();
                for suffix in ["-wal", "-shm"] {
                    let mut name = path.clone().into_os_string();
                    name.push(suffix);
                    total += fs::metadata(name).map_or(0, |sidecar| sidecar.len());
                }
            } else {
                for file in list_files(path)? {
                    total += fs::metadata(file)?.len();
                }
            }
        }
        Ok(total)
    }

    /// Room on the volume of each destination, adding the ones that share it.
    fn assert_destination_space(&self, manifest: &Manifest) -> Result<()> {
        let mut required: HashMap<u64, (PathBuf, u128)> = HashMap::new();
        let mut add = |target: &Path, bytes: u128| -> Result<()> {
            if bytes == 0 {
                return Ok(());
            }
            let probe = if target.exists() {
                target
            } else {
                target.parent().unwrap_or(Path::new("."))
            };
            let device = stat_path(probe)?.dev;
            required
                .entry(device)
                .or_insert_with(|| (probe.to_path_buf(), 0))
                .1 += bytes;
            Ok(())
        };
        for database in &manifest.databases {
            let target = match database.name.as_str() {
                "memory.sqlite" => &self.targets.memory_db,
                "hub.db" => &self.targets.hub_db,
                _ => &self.targets.decisions_db,
            };
            let bytes = manifest
                .entries
                .iter()
                .find(|entry| entry.name == database.entry)
                .map_or(0, |entry| u128::from(entry.raw_bytes));
            add(target, bytes)?;
        }
        for directory in &manifest.directories {
            let target = match directory.as_str() {
                "originals" => Some(&self.targets.originals),
                "recordings" => Some(&self.targets.recordings),
                "desktop-recordings" => self.targets.desktop_recordings.as_ref(),
                _ => None,
            };
            let prefix = format!("{directory}/");
            let bytes = manifest
                .entries
                .iter()
                .filter(|entry| entry.name.starts_with(&prefix))
                .map(|entry| u128::from(entry.raw_bytes))
                .sum();
            if let Some(target) = target {
                add(target, bytes)?;
            }
        }
        for (probe, bytes) in required.values() {
            if available_space(probe)? < *bytes {
                return Err(rejected("snapshot_insufficient_space"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::snapshot::journal::FAIL_SYNC;
    use crate::snapshot::{CreateOptions, RecoveryAction, SnapshotOptions};
    use crate::{Database, DatabaseOptions};

    #[test]
    fn a_journal_published_but_not_synced_asks_for_the_restart_that_applies_it() {
        // SAFETY: no other unit test of this crate reads or writes this variable.
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var(
                "AGENTHUB_BACKUP_AUTH_KEY",
                "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc",
            );
        }
        let base = std::env::temp_dir().join(format!("hub-sync-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(base.join("memory/originals")).unwrap();
        let root = fs::canonicalize(base).unwrap();
        let kept = root.join("memory/originals/kept.txt");
        fs::write(&kept, "at backup").unwrap();
        Database::open(
            &root.join("memory/memory-v1.sqlite"),
            DatabaseOptions::default(),
        )
        .unwrap()
        .close();
        let store = SnapshotStore::new(
            &root.join("memory"),
            &root.join("vault"),
            SnapshotOptions {
                hub_database: Some(root.join("hub.db")),
                ..SnapshotOptions::default()
            },
        );
        let receipt = store.create(CreateOptions::default()).unwrap();
        fs::write(&kept, "changed").unwrap();
        let options = PrepareOptions {
            precondition: Some(Box::new(|| {
                FAIL_SYNC.set(true);
                Ok(())
            })),
            ..PrepareOptions::default()
        };
        let error = store.prepare_restore(&receipt.path, options).unwrap_err();
        assert_eq!(error.to_string(), "restart_required");
        assert!(!FAIL_SYNC.get());
        let done = store.recover_at_startup().unwrap();
        assert_eq!(done.action, RecoveryAction::Restored);
        assert_eq!(fs::read_to_string(&kept).unwrap(), "at backup");
        fs::remove_dir_all(root).unwrap();
    }
}
