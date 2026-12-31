//! Temporary files of the backups of 0.15, that an interruption left whole and nobody removes.

use std::fs;
use std::path::Path;
use std::time::Duration;

use super::files::{is_there, look, stage_identity};
use super::{previous_file, require_offline};
use crate::locks::{LockOptions, acquire_file_locks};
use crate::log::At;
use crate::paths::MEMORY_FILE;
use crate::snapshot::is_snapshot_id;
use crate::{Result, durable};

/// `<uuid v4>.json.tmp`, that became `.json` once flushed.
fn is_temporary(name: &str) -> bool {
    let id = name.strip_suffix(".json.tmp").unwrap_or_default();
    let at = |index: usize| id.as_bytes().get(index).copied();
    is_snapshot_id(id) && at(14) == Some(b'4') && at(19).is_some_and(|byte| b"89ab".contains(&byte))
}

/// Removes them and tells the bytes it freed. To be called before anything of the hub starts:
/// `is_alone` tells whether this is still the only one that may run, and it is asked again before
/// each file.
pub fn clean_legacy_backup_temporaries(
    directory: &Path,
    hub: &Path,
    is_alone: &dyn Fn() -> bool,
) -> Result<u64> {
    let (source, target) = (previous_file(directory), directory.join(MEMORY_FILE));
    let backups = directory.join("backups");
    let is_regular = look(&source)?.is_some_and(|entry| entry.is_file());
    let Some(parent) = stage_identity(&backups)?.filter(|_| is_regular && is_alone()) else {
        return Ok(0);
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(&backups).at(&backups)? {
        let name = entry?.file_name();
        names.extend(
            name.to_str()
                .filter(|name| is_temporary(name))
                .map(str::to_owned),
        );
    }
    if names.is_empty() {
        return Ok(0);
    }
    let files = [source, target.clone(), hub.to_path_buf()];
    let options = LockOptions::with_timeout(Duration::from_millis(250));
    let held = acquire_file_locks(&files, options)?;
    if !is_alone() {
        return Ok(0);
    }
    for file in &files {
        if *file == target && !is_there(file)? {
            continue;
        }
        if !look(file)?.is_some_and(|entry| entry.is_single_file()) {
            return Ok(0);
        }
        require_offline(directory, file)?;
    }
    let mut freed = 0;
    for name in names {
        if stage_identity(&backups)?.as_ref() != Some(&parent) || !is_alone() {
            break;
        }
        let path = backups.join(name);
        // One that is open, was replaced or cannot be proved stays.
        let remove = || -> Result<Option<u64>> {
            let Some(before) = look(&path)?.filter(|entry| entry.is_single_file()) else {
                return Ok(None);
            };
            require_offline(directory, &path)?;
            let same = look(&path)?.filter(|entry| entry.is_single_file());
            if same.map(|entry| entry.identity()).transpose()? != Some(before.identity()?) {
                return Ok(None);
            }
            fs::remove_file(&path).at(&path)?;
            Ok(Some(before.size()))
        };
        freed += remove().ok().flatten().unwrap_or(0);
    }
    if freed > 0 {
        durable::sync_directory(&backups)?;
    }
    held.release()?;
    Ok(freed)
}
