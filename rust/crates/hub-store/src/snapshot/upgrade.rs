//! Backups of the version upgrade: reuse, publication from the work directory, discard of a
//! provisional one and the list that retirement removes. The receipt of the upgrade, owned by
//! the caller, persists `ProvisionalBackup`.

use super::capture::{self, list_files_observed};
use super::format::{EntryKind, Manifest, is_snapshot_id, read_header};
use super::journal::{journal_file, read_journals, write_journal};
use super::progress::{Progress, SnapshotProgress};
use super::space::require_backup_space;
use super::store::{SnapshotStore, put, text, with_snapshot_lock};
use crate::gate::{GateOptions, GatedDatabase};
use crate::platform::stat_path;
use crate::restore::restore_pending_reason;
use crate::{Error, Result, durable};
use hub_js::{JsValue, locale_compare};
use rusqlite::Connection;
use rusqlite::backup::{Backup, StepResult};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const REASON: &str = "upgrade-v1";

/// What a backup of the upgrade records in its manifest about the data it was taken from.
#[derive(Debug, Clone, Default)]
pub struct UpgradeOrigin {
    pub source: String,
    pub attempt: String,
    /// Set for a second migration: the backup is left in the work directory beside the memory
    /// database until it is published.
    pub parent: Option<String>,
}

/// A published backup that may still be undone; `identity` is that of its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionalBackup {
    pub id: String,
    pub generation: String,
    pub identity: String,
}

fn rejected(code: &str) -> Error {
    Error::rejected(code)
}

fn changed() -> Error {
    rejected("upgrade_backup_changed")
}

fn restore_pending(directory: &Path) -> Result<bool> {
    Ok(restore_pending_reason(directory)?.is_some())
}

fn string(value: Option<&JsValue>) -> Option<String> {
    match value? {
        JsValue::String(text) => Some(text.to_string_lossy()),
        _ => None,
    }
}

fn upgrade_field(manifest: &JsValue, key: &str) -> Option<String> {
    string(manifest.get("upgrade")?.get(key))
}

/// `SQLITE_VERSION_NUMBER` of a version such as `3.51.0`.
fn version_number(version: &str) -> Option<u32> {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    let (major, minor, patch) = (parts.next()??, parts.next()??, parts.next()??);
    major
        .checked_mul(1_000_000)?
        .checked_add(minor.checked_mul(1000)?)?
        .checked_add(patch)
}

/// `sourceHash` of `snapshot.ts`: the hash of a source file, reporting the bytes read.
pub(super) fn file_sha256_observed(path: &Path, progress: &Progress) -> Result<String> {
    image_sha256(path, None, progress)
}

/// The hash of a file; with `writer`, that of a database image whose header names that library
/// version (bytes 96 to 99, https://www.sqlite.org/fileformat2.html#the_database_header).
fn image_sha256(path: &Path, writer: Option<u32>, progress: &Progress) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    if let Some(writer) = writer {
        let mut header = [0; 100];
        file.read_exact(&mut header)?;
        if let Some(field) = header.get_mut(96..) {
            field.copy_from_slice(&writer.to_be_bytes());
        }
        hash.update(header);
    }
    let mut bytes = writer.map_or(0, |_| 100_u64);
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(buffer.get(..read).unwrap_or_default());
        bytes += read as u64;
        progress.emit(SnapshotProgress::SourceCheck(bytes));
    }
}

/// Nanoseconds since the epoch, negative before it, as `BigIntStats` reports times.
fn nanoseconds(time: SystemTime) -> String {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_nanos().to_string(),
        Err(before) => format!("-{}", before.duration().as_nanos()),
    }
}

/// `dev/ino/size/mtimeNs/birthtimeNs` of a plain file with a single link.
fn archive_identity(path: &Path) -> Result<String> {
    let info = fs::symlink_metadata(path)?;
    if !info.is_file() {
        return Err(changed());
    }
    let stat = stat_path(path)?;
    if stat.links != 1 {
        return Err(changed());
    }
    // A file system without creation times reports zero.
    let birth = match info.created() {
        Ok(time) => nanoseconds(time),
        Err(error) if error.kind() == ErrorKind::Unsupported => "0".to_owned(),
        Err(error) => return Err(error.into()),
    };
    Ok(format!(
        "{}/{}/{}/{}/{birth}",
        stat.dev,
        stat.ino,
        info.len(),
        nanoseconds(info.modified()?)
    ))
}

fn present(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn plain_single_file(path: &Path, info: &fs::Metadata) -> Result<()> {
    if info.is_file() && stat_path(path)?.links == 1 {
        Ok(())
    } else {
        Err(changed())
    }
}

fn remove_durable(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    path.parent().map_or(Ok(()), durable::sync_directory)
}

fn archive(directory: &Path, id: &str) -> PathBuf {
    directory.join("backups").join(format!("{id}.ahb"))
}

/// Removes only the capture a receipt identifies. The journal goes after the archive, so that an
/// interruption between them leaves the same receipt able to finish.
pub fn discard_provisional_backup(
    directory: &Path,
    backup: &ProvisionalBackup,
    parent: &str,
) -> Result<()> {
    with_snapshot_lock(directory, || {
        if restore_pending(directory)?
            || !is_snapshot_id(&backup.id)
            || !is_snapshot_id(&backup.generation)
        {
            return Err(changed());
        }
        let path = archive(directory, &backup.id);
        let journal_path = journal_file(directory, &backup.generation);
        let entry = read_journals(directory)?
            .into_iter()
            .find(|journal| journal.path == journal_path);
        if let Some(entry) = &entry {
            let owner = entry
                .value
                .get("manifest")
                .and_then(|manifest| upgrade_field(manifest, "parent"));
            if entry.backup_id != backup.id
                || entry.text("reason").as_deref() != Some(REASON)
                || entry.generation != backup.generation
                || owner.as_deref() != Some(parent)
                || !matches!(entry.state.as_str(), "preparing" | "published" | "failed")
            {
                return Err(changed());
            }
        }
        if path.exists() {
            if entry.is_none() || archive_identity(&path)? != backup.identity {
                return Err(changed());
            }
            remove_durable(&path)?;
        }
        if entry.is_some() {
            remove_durable(&journal_path)?;
        }
        Ok(())
    })
}

/// Publication of the backup held in `work`, for an action that decides when it happens.
pub struct Publication<'a> {
    directory: &'a Path,
    from: PathBuf,
    to: PathBuf,
    /// Journal to leave published, when the archive is still in `work`.
    staged: Option<JsValue>,
    pub provisional: Option<ProvisionalBackup>,
}

impl Publication<'_> {
    /// Leaves the catalog and its journal durable. Call it before touching the live data.
    pub fn publish(&self) -> Result<()> {
        let (Some(staged), Some(provisional)) = (&self.staged, &self.provisional) else {
            return self.to.parent().map_or(Ok(()), durable::sync_directory);
        };
        let mut preparing = staged.clone();
        put(&mut preparing, "state", text("preparing"));
        write_journal(self.directory, &preparing)?;
        if archive_identity(&self.from)? != provisional.identity || self.to.exists() {
            return Err(changed());
        }
        durable::rename(&self.from, &self.to)?;
        for path in [&self.to, &self.from] {
            path.parent().map_or(Ok(()), durable::sync_directory)?;
        }
        Ok(write_journal(self.directory, staged)?)
    }
}

/// Runs `action` under the snapshot lock with the backup `id` of `work` ready to publish.
pub fn with_replacement_backup<T>(
    directory: &Path,
    work: &Path,
    id: &str,
    action: impl FnOnce(&Publication<'_>) -> Result<T>,
) -> Result<T> {
    with_snapshot_lock(directory, || {
        if restore_pending(directory)? {
            return Err(rejected("snapshot_restore_pending"));
        }
        let from = archive(work, id);
        let to = archive(directory, id);
        let mut publication = Publication {
            directory,
            from,
            to,
            staged: None,
            provisional: None,
        };
        if !publication.from.exists() {
            if !publication.to.exists() {
                return Err(changed());
            }
            return action(&publication);
        }
        let entry = read_journals(work)?
            .into_iter()
            .find(|journal| {
                journal.backup_id == id
                    && journal.state == "published"
                    && journal.text("reason").as_deref() == Some(REASON)
            })
            .ok_or_else(changed)?;
        let manifest = entry.value.get("manifest").ok_or_else(changed)?;
        if publication.to.exists()
            || upgrade_field(manifest, "parent").is_none_or(|parent| parent.is_empty())
            || string(manifest.get("id")).as_deref() != Some(id)
            || string(manifest.get("generation")).as_deref() != Some(entry.generation.as_str())
        {
            return Err(changed());
        }
        let mut staged = entry.value.clone();
        put(
            &mut staged,
            "snapshot",
            text(&publication.to.to_string_lossy()),
        );
        publication.provisional = Some(ProvisionalBackup {
            id: id.to_owned(),
            generation: entry.generation.clone(),
            identity: archive_identity(&publication.from)?,
        });
        publication.staged = Some(staged);
        action(&publication)
    })
}

/// Runs `action` with the relative names of the upgrade backups that retirement may remove.
pub fn with_upgrade_backups<T>(
    directory: &Path,
    excluded: &HashSet<String>,
    action: impl FnOnce(Vec<String>) -> Result<T>,
) -> Result<T> {
    with_snapshot_lock(directory, || {
        let blocked = || rejected("upgrade_retirement_blocked");
        let backups = directory.join("backups");
        if !fs::symlink_metadata(&backups)?.is_dir() {
            return Err(blocked());
        }
        if restore_pending(directory)? {
            return Err(blocked());
        }
        let mut names = Vec::new();
        for journal in read_journals(directory)? {
            if excluded.contains(&journal.backup_id)
                || journal.text("reason").as_deref() != Some(REASON)
                || !matches!(journal.state.as_str(), "published" | "preparing")
            {
                continue;
            }
            let name = format!("{}.ahb", journal.backup_id);
            let path = backups.join(&name);
            let Some(info) = present(&path)? else {
                continue;
            };
            plain_single_file(&path, &info)?;
            let manifest = read_header(&mut File::open(&path)?)?;
            if manifest.id != journal.backup_id || manifest.generation != journal.generation {
                return Err(changed());
            }
            names.push(
                Path::new("backups")
                    .join(name)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        action(names)
    })
}

impl SnapshotStore {
    /// The published backup of an earlier attempt that still matches the data, if any.
    /// `fingerprint` of the memory database is computed once and only when a backup could match.
    pub fn reusable_upgrade(
        &self,
        work: &Path,
        mut fingerprint: impl FnMut() -> Result<String>,
        preferred_id: Option<&str>,
        parent: Option<&str>,
    ) -> Result<Option<Manifest>> {
        self.locked(|| {
            let mut candidates = read_journals(&self.directory)?;
            candidates.sort_by(|a, b| {
                let preferred = |id: &str| preferred_id == Some(id);
                preferred(&b.backup_id)
                    .cmp(&preferred(&a.backup_id))
                    .then_with(|| {
                        let at = |journal: &super::Journal| journal.text("updated_at");
                        locale_compare(&at(b).unwrap_or_default(), &at(a).unwrap_or_default())
                    })
            });
            let mut source: Option<String> = None;
            for journal in candidates {
                if journal.text("reason").as_deref() != Some(REASON)
                    || !matches!(journal.state.as_str(), "published" | "preparing")
                {
                    continue;
                }
                let Some(recorded) = journal.value.get("manifest") else {
                    continue;
                };
                if recorded.get("upgrade").is_none()
                    || parent.is_some_and(|parent| {
                        upgrade_field(recorded, "parent").as_deref() != Some(parent)
                    })
                {
                    continue;
                }
                let source = match &source {
                    Some(source) => source,
                    None => source.insert(fingerprint()?),
                };
                if upgrade_field(recorded, "source").as_ref() != Some(source) {
                    continue;
                }
                let path = archive(&self.directory, &journal.backup_id);
                let Some(info) = present(&path)? else {
                    continue;
                };
                plain_single_file(&path, &info)?;
                let manifest = self.verify_good_checked(&path, true)?;
                if manifest.id != journal.backup_id
                    || manifest.generation != journal.generation
                    || upgrade_field(&manifest.value, "source").as_ref() != Some(source)
                {
                    return Err(changed());
                }
                if !self.same_auxiliary_databases(&manifest, work)?
                    || !self.same_source_files(&manifest)?
                {
                    continue;
                }
                if journal.state == "preparing" {
                    durable::sync_directory(&self.backups())?;
                    let mut published = journal.value.clone();
                    put(&mut published, "state", text("published"));
                    put(&mut published, "updated_at", text(&capture::now()));
                    write_journal(&self.directory, &published)?;
                }
                return Ok(Some(manifest));
            }
            Ok(None)
        })
    }

    /// Compares a new image of each auxiliary database with the one the backup was made from,
    /// before sanitizing, which may change bytes of an identical source.
    fn same_auxiliary_databases(&self, manifest: &Manifest, work: &Path) -> Result<bool> {
        let Some(expected) = manifest
            .value
            .get("upgrade")
            .and_then(|upgrade| upgrade.get("auxiliary"))
        else {
            return Ok(false);
        };
        let absent = match manifest.value.get("absent_databases") {
            Some(JsValue::Array(names)) => names.iter().filter_map(|n| string(Some(n))).collect(),
            _ => Vec::new(),
        };
        // Another build stamps its own version on the same pages.
        let writer = string(manifest.value.get("sqlite_version"))
            .and_then(|version| version_number(&version));
        for (name, path) in [
            ("hub.db", &self.targets.hub_db),
            ("decisions.sqlite", &self.targets.decisions_db),
        ] {
            if !path.exists() {
                if !absent.iter().any(|item| item == name) {
                    return Ok(false);
                }
                continue;
            }
            let entry = format!("databases/{name}");
            let hash = string(expected.get(name)).filter(|hash| !hash.is_empty());
            let Some(hash) = hash.filter(|_| manifest.entries.iter().any(|e| e.name == entry))
            else {
                return Ok(false);
            };
            let temp = work.join(format!("compare-{name}"));
            let compared = self.image_hash(path, &temp, writer);
            match fs::remove_file(&temp) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
            if compared? != hash {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn image_hash(&self, database: &Path, temp: &Path, writer: Option<u32>) -> Result<String> {
        {
            let options = GateOptions {
                read_only: true,
                ..GateOptions::default()
            };
            let gated = GatedDatabase::open(database, options)?;
            let source = gated.connection()?;
            source.execute_batch("BEGIN")?;
            let pragma = |sql: &str| source.query_row(sql, [], |row| row.get::<_, i64>(0));
            let pages = pragma("PRAGMA page_size")?.unsigned_abs();
            let count = pragma("PRAGMA page_count")?.unsigned_abs();
            require_backup_space(
                &self.directory,
                &[],
                &[],
                u128::from(pages) * u128::from(count),
                &|| {},
            )?;
            let mut destination = Connection::open(temp)?;
            let backup = Backup::new(source, &mut destination)?;
            loop {
                let step = backup.step(100)?;
                let state = backup.progress();
                let done = state.pagecount.saturating_sub(state.remaining);
                let bytes = u64::from(done.unsigned_abs()) * pages;
                self.progress().emit(SnapshotProgress::SourceCheck(bytes));
                match step {
                    StepResult::Done => break,
                    StepResult::More => {}
                    _ => thread::sleep(Duration::from_millis(25)),
                }
            }
        }
        image_sha256(temp, writer, self.progress())
    }

    /// Every file outside the databases is the one the backup holds, with none added or missing.
    fn same_source_files(&self, manifest: &Manifest) -> Result<bool> {
        let mut expected: HashMap<&str, (u64, &str)> = manifest
            .entries
            .iter()
            .filter(|entry| entry.kind != EntryKind::Database)
            .map(|e| (e.name.as_str(), (e.raw_bytes, e.raw_sha256.as_str())))
            .collect();
        for (prefix, root) in [
            ("originals", Some(&self.targets.originals)),
            ("recordings", Some(&self.targets.recordings)),
            (
                "desktop-recordings",
                self.targets.desktop_recordings.as_ref(),
            ),
        ] {
            let recorded = manifest.directories.iter().any(|name| name == prefix);
            let Some(root) = root.filter(|root| root.exists()) else {
                if recorded {
                    return Ok(false);
                }
                continue;
            };
            if !recorded || !fs::symlink_metadata(root)?.is_dir() {
                return Ok(false);
            }
            let pause = (prefix == "desktop-recordings")
                .then(|| self.pause_desktop_recordings(&uuid::Uuid::new_v4().to_string()))
                .transpose()?;
            let folders = match &pause {
                Some(pause) => {
                    let mut excluded = Vec::new();
                    for item in fs::read_dir(root)? {
                        let item = item?;
                        let name = item.file_name().to_string_lossy().into_owned();
                        if item.file_type()?.is_dir()
                            && capture::is_recording_id(&name)
                            && !pause.finalized.contains(&name)
                        {
                            excluded.push(name);
                        }
                    }
                    excluded.sort();
                    let found = JsValue::Array(excluded.iter().map(|n| text(n)).collect());
                    let listed = manifest.value.get("excluded_recordings").cloned();
                    if found != listed.unwrap_or_else(|| JsValue::Array(Vec::new())) {
                        return Ok(false);
                    }
                    pause.finalized.iter().map(|id| root.join(id)).collect()
                }
                None => vec![root.clone()],
            };
            for folder in folders {
                for file in list_files_observed(&folder, &|| self.space_entry())? {
                    let relative = file
                        .strip_prefix(root)
                        .map_err(|_| rejected("snapshot_path_escape"))?;
                    let parts: Vec<_> = relative
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy())
                        .collect();
                    let name = format!("{prefix}/{}", parts.join("/"));
                    let Some((bytes, hash)) = expected.remove(name.as_str()) else {
                        return Ok(false);
                    };
                    if fs::symlink_metadata(&file)?.len() != bytes
                        || file_sha256_observed(&file, self.progress())? != hash
                    {
                        return Ok(false);
                    }
                    self.space_entry();
                }
            }
        }
        Ok(expected.is_empty())
    }
}
