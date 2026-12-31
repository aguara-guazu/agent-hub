//! Restore markers and journals that keep a database closed while a restore is pending.

use crate::durable;
use crate::log::At;
use crate::paths::{database_lock_path, resolve};
use crate::{Error, Result};
use hub_js::JsValue;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const BLOCKING: [&str; 4] = [
    "restore_prepared",
    "restoring",
    "final_prepared",
    "indeterminate",
];
const TERMINAL: [&str; 4] = ["restore_complete", "closed", "rolled_back", "failed"];

enum Marker {
    Absent,
    Invalid,
    Pending,
}

pub fn restore_marker_path(file: &Path) -> Result<PathBuf> {
    let mut name = database_lock_path(file)?.into_os_string();
    name.push(".restore.json");
    Ok(PathBuf::from(name))
}

pub(crate) fn read_json(path: &Path) -> std::io::Result<Option<JsValue>> {
    let text = fs::read(path)?;
    Ok(hub_js::parse(&String::from_utf8_lossy(&text)).ok())
}

pub(crate) fn string(value: &JsValue, key: &str) -> Option<String> {
    match value.get(key)? {
        JsValue::String(text) => Some(text.to_string_lossy()),
        _ => None,
    }
}

fn read_marker(path: &Path) -> Marker {
    match read_json(path) {
        Ok(Some(value))
            if string(&value, "journal").is_some()
                && matches!(value.get("targets"), Some(JsValue::Array(_))) =>
        {
            string(&value, "generation").map_or(Marker::Invalid, |_| Marker::Pending)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Marker::Absent,
        _ => Marker::Invalid,
    }
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("."))
}

pub fn remove_restore_marker(file: &Path) -> Result<bool> {
    let marker = restore_marker_path(file)?;
    if !matches!(read_marker(&marker), Marker::Pending) {
        return Ok(false);
    }
    fs::remove_file(&marker)?;
    durable::sync_directory(parent(&marker))?;
    Ok(true)
}

/// Writes one marker per physical lock; the caller holds every affected exclusive lock.
pub fn write_restore_markers(files: &[PathBuf], journal: &str, generation: &str) -> Result<()> {
    // In the order of first appearance, as the `Map` of 1.0.1.
    let mut groups: Vec<(PathBuf, Vec<String>)> = Vec::new();
    for file in files {
        let marker = restore_marker_path(file)?;
        let target = file.to_string_lossy().into_owned();
        match groups.iter_mut().find(|(found, _)| *found == marker) {
            Some((_, targets)) => targets.push(target),
            None => groups.push((marker, vec![target])),
        }
    }
    let updated = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .and_then(hub_js::iso_string)
        .ok_or_else(|| Error::rejected("Invalid time value"))?;
    let text = |value: &str| JsValue::String(value.into());
    for (marker, mut targets) in groups {
        targets.sort_by(|a, b| hub_js::sort_compare(a, b));
        targets.dedup();
        let targets = targets.iter().map(|target| text(target)).collect();
        let value = JsValue::Object(vec![
            ("generation".into(), text(generation)),
            ("journal".into(), text(journal)),
            ("targets".into(), JsValue::Array(targets)),
            ("updated_at".into(), text(&updated)),
        ]);
        durable::publish(&marker, hub_js::stringify(&value).as_bytes())?;
    }
    Ok(())
}

/// Clears the markers of one generation; absent or damaged ones stay blocking.
pub fn clear_restore_markers(files: &[PathBuf], generation: &str) -> Result<()> {
    let mut directories = Vec::new();
    for file in files {
        let marker = restore_marker_path(file)?;
        // Only the generation decides, whatever else the marker holds.
        let current = read_json(&marker).ok().flatten();
        if current
            .and_then(|value| string(&value, "generation"))
            .as_deref()
            != Some(generation)
        {
            continue;
        }
        fs::remove_file(&marker)?;
        let directory = parent(&marker).to_path_buf();
        if !directories.contains(&directory) {
            directories.push(directory);
        }
    }
    for directory in directories {
        durable::sync_directory(&directory)?;
    }
    Ok(())
}

fn entries(directory: &Path) -> Result<Vec<String>> {
    match fs::read_dir(directory) {
        Ok(found) => {
            let mut names = Vec::new();
            for entry in found {
                names.push(entry?.file_name().to_string_lossy().into_owned());
            }
            // The order `readdirSync` returns decides which reason is reported.
            names.sort();
            Ok(names)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).at(directory),
    }
}

fn is_journal(name: &str) -> bool {
    name == "journal.json"
        || name
            .strip_prefix("journal-")
            .and_then(|rest| rest.strip_suffix(".json"))
            .is_some_and(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
            })
}

struct Journal {
    state: String,
    generation: Option<String>,
    intents: bool,
}

/// `None` for a journal that cannot be read or has no state.
fn journal(path: &Path) -> Option<Journal> {
    let value = read_json(path).ok()??;
    let intents = !matches!(
        value.get("restore_intents"),
        None | Some(JsValue::Null | JsValue::Bool(false))
    ) && !matches!(value.get("restore_intents"), Some(JsValue::Number(x)) if *x == 0.0)
        && string(&value, "restore_intents").as_deref() != Some("");
    Some(Journal {
        state: string(&value, "state")?,
        generation: string(&value, "generation"),
        intents,
    })
}

/// Pending restore of a memory data directory, the one that contains `backups/`.
pub fn restore_pending_reason(directory: &Path) -> Result<Option<String>> {
    let backups = directory.join("backups");
    let names = entries(&backups)?;
    let mut active = HashSet::new();
    let mut settled = HashSet::new();
    let mut reason: Option<String> = None;
    for name in names.iter().filter(|name| is_journal(name)) {
        let Some(found) = journal(&backups.join(name)) else {
            return Ok(Some("journal_invalid".into()));
        };
        if BLOCKING.contains(&found.state.as_str()) {
            active.extend(found.generation);
            reason.get_or_insert(found.state);
        } else if TERMINAL.contains(&found.state.as_str()) {
            settled.extend(found.generation);
        } else if found.intents {
            reason.get_or_insert_with(|| "intent_pending".into());
        }
    }
    let known = |id: &str| active.contains(id) || settled.contains(id);
    for name in &names {
        if name
            .strip_prefix(".rollback-")
            .is_some_and(|id| !id.is_empty() && !known(id))
        {
            return Ok(Some("restore_orphan_rollback".into()));
        }
        if let Some(id) = name.strip_prefix(".restore-")
            && !id.starts_with("source-")
            && !known(id)
        {
            reason.get_or_insert_with(|| "restore_orphan_staging".into());
        }
        if name.strip_prefix(".final-").is_some_and(|id| !known(id)) {
            return Ok(Some("restore_final_pending".into()));
        }
    }
    Ok(reason)
}

/// Pending state published by a journal; staging debris alone does not count.
pub fn restore_published_pending_reason(directory: &Path) -> Result<Option<String>> {
    let backups = directory.join("backups");
    for name in entries(&backups)?.iter().filter(|name| is_journal(name)) {
        let Some(found) = journal(&backups.join(name)) else {
            return Ok(Some("journal_invalid".into()));
        };
        if BLOCKING.contains(&found.state.as_str()) {
            return Ok(Some(found.state));
        }
        if found.intents && !TERMINAL.contains(&found.state.as_str()) {
            return Ok(Some("intent_pending".into()));
        }
    }
    Ok(None)
}

fn blocked(file: &Path, pending: fn(&Path) -> Result<Option<String>>) -> Result<Option<String>> {
    match read_marker(&restore_marker_path(file)?) {
        Marker::Invalid => return Ok(Some("journal_invalid".into())),
        Marker::Pending => return Ok(Some("restore_pending".into())),
        Marker::Absent => {}
    }
    let absolute = resolve(file)?;
    let own = parent(&absolute);
    let mut candidates = vec![own.to_path_buf(), own.join("memory")];
    candidates.push(parent(own).join("memory"));
    candidates.dedup();
    for directory in candidates {
        if let Some(reason) = pending(&directory)? {
            return Ok(Some(reason));
        }
    }
    Ok(None)
}

/// Blocking restore state of a database; the caller already holds the shared data lock.
pub fn restore_state_block(file: &Path) -> Result<Option<String>> {
    blocked(file, restore_pending_reason)
}

pub fn restore_published_state_block(file: &Path) -> Result<Option<String>> {
    blocked(file, restore_published_pending_reason)
}
