//! Journals of captures and restores, `backups/journal-<generation>.json`.

use super::format::is_snapshot_id;
use crate::{Error, Result, durable};
use hub_js::{JsValue, parse, stringify};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

const STATES: [&str; 10] = [
    "preparing",
    "published",
    "restore_prepared",
    "restoring",
    "final_prepared",
    "restore_complete",
    "closed",
    "rolled_back",
    "failed",
    "indeterminate",
];

fn invalid() -> Error {
    Error::rejected("snapshot_journal_invalid")
}

#[derive(Debug, Clone)]
pub struct Journal {
    pub path: PathBuf,
    /// The whole record, with the fields of the restore phases.
    pub value: JsValue,
    pub generation: String,
    pub backup_id: String,
    pub state: String,
}

impl Journal {
    pub fn text(&self, key: &str) -> Option<String> {
        match self.value.get(key)? {
            JsValue::String(text) => Some(text.to_string_lossy()),
            _ => None,
        }
    }
}

fn record(path: PathBuf, value: JsValue) -> Result<Journal> {
    let text = |key: &str| match value.get(key) {
        Some(JsValue::String(text)) => Some(text.to_string_lossy()),
        _ => None,
    };
    let id = |key: &str| {
        text(key)
            .filter(|id| is_snapshot_id(id))
            .ok_or_else(invalid)
    };
    let generation = id("generation")?;
    let backup_id = id("backup_id")?;
    let state = text("state")
        .filter(|state| STATES.contains(&state.as_str()))
        .ok_or_else(invalid)?;
    Ok(Journal {
        path,
        value,
        generation,
        backup_id,
        state,
    })
}

pub fn journal_file(directory: &Path, generation: &str) -> PathBuf {
    directory
        .join("backups")
        .join(format!("journal-{generation}.json"))
}

fn is_journal_name(name: &str) -> bool {
    name == "journal.json"
        || name
            .strip_prefix("journal-")
            .and_then(|rest| rest.strip_suffix(".json"))
            .is_some_and(|generation| {
                !generation.is_empty()
                    && generation
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
            })
}

/// Every journal of the profile; one that cannot be read stops the caller.
pub fn read_journals(directory: &Path) -> Result<Vec<Journal>> {
    let backups = directory.join("backups");
    let entries = match fs::read_dir(&backups) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        if name.to_str().is_some_and(is_journal_name) {
            names.push(name);
        }
    }
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let path = backups.join(name);
            let text = String::from_utf8_lossy(&fs::read(&path)?).into_owned();
            let value = parse(&text).map_err(|_| invalid())?;
            record(path, value)
        })
        .collect()
}

/// Publishes a journal durably under its generation.
pub fn write_journal(directory: &Path, value: &JsValue) -> Result<()> {
    let journal = record(PathBuf::new(), value.clone())?;
    let backups = directory.join("backups");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&backups)?;
    let path = journal_file(directory, &journal.generation);
    let mut name = path.clone().into_os_string();
    name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        durable::restore_temp_nonce()
    ));
    let temporary = PathBuf::from(name);
    let written = durable::create_new(&temporary)
        .and_then(|mut file| {
            file.write_all(stringify(value).as_bytes())?;
            file.sync_all()
        })
        .map_err(Error::from)
        .and_then(|()| durable::rename(&temporary, &path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written?;
    durable::sync_directory(&backups)
}
