//! The data of 0.15 once the memory of 1.0 is published: they stay thirty days, with a notice
//! before they go, unless the person removes them.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hub_js::{JsValue, iso_string, parse_date, stringify};
use sha2::{Digest, Sha256};

use super::files::{AUXILIARIES, fail, is_there, look, origin, stamp};
use super::offline::is_importing;
use super::receipt::{Receipt, object, text};
use super::{LOCK, needs_origin_check, note, previous_file, require_offline};
use crate::locks::{LockOptions, acquire_file_lock};
use crate::log::At;
use crate::paths::{MEMORY_FILE, PREVIOUS_MEMORY_FILE, sibling};
use crate::restore::restore_state_block;
use crate::snapshot::with_upgrade_backups;
use crate::{Result, durable};

const DAY: i64 = 86_400_000;
const KEPT: i64 = 30 * DAY;
const NOTICE: i64 = 3 * DAY;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Tells what there is and when it goes.
    Status,
    /// Removes what is past its date.
    Automatic,
    /// Records that the person saw the notice.
    Notice { attempt: String },
    /// Removes it now. `confirmation` is the one of the status when the data could not be compared.
    Retire {
        attempt: String,
        confirmation: Option<String>,
    },
}

impl Action {
    fn attempt(&self) -> Option<&str> {
        match self {
            Self::Status | Self::Automatic => None,
            Self::Notice { attempt } | Self::Retire { attempt, .. } => Some(attempt),
        }
    }

    /// The ones that act by themselves wait for what is not clear.
    fn is_unattended(&self) -> bool {
        matches!(self, Self::Automatic | Self::Notice { .. })
    }
}

struct Leftover {
    name: String,
    path: PathBuf,
    bytes: u64,
    identity: String,
}

fn leftover(directory: &Path, name: &str) -> Result<Option<Leftover>> {
    let path = directory.join(name);
    let Some(entry) = look(&path)? else {
        return Ok(None);
    };
    if !entry.is_single_file() {
        return Err(fail("upgrade_cleanup_ambiguous"));
    }
    Ok(Some(Leftover {
        name: name.to_owned(),
        path,
        bytes: entry.size(),
        identity: entry.identity()?,
    }))
}

/// Confirming a removal does not authorize to discard changes found later: the question is tied
/// to the files that are there, without taking as good the content of a doubtful log.
fn confirmation(source: &Path, attempt: &str) -> Result<String> {
    let mut stamps = Vec::new();
    for suffix in ["", "-wal", "-journal"] {
        let stamp = stamp(&sibling(source, suffix))?;
        stamps.push(stamp.as_deref().map_or(JsValue::Null, text));
    }
    let value = JsValue::Array(vec![text(attempt), JsValue::Array(stamps)]);
    Ok(hex::encode(Sha256::digest(stringify(&value))))
}

/// What a removal takes, with the names of the backups and of the receipt and never with a path
/// of its plan. The old database goes last, its auxiliaries before it, so that one installed again
/// is told apart even after an interruption.
fn leftovers(directory: &Path, saved: &Receipt, backups: Vec<String>) -> Result<Vec<Leftover>> {
    let with_auxiliaries = |file: &str| {
        let auxiliaries = AUXILIARIES.map(|suffix| format!("{file}{suffix}"));
        auxiliaries.into_iter().chain([file.to_owned()])
    };
    let mut names = backups;
    for archive in saved.abandoned() {
        names.extend(with_auxiliaries(&archive.name));
    }
    let plan = saved.get("cleanup");
    let planned =
        |file: &Leftover| plan.and_then(|plan| plan.get(&file.name)) == Some(&text(&file.identity));
    // A later write to the log makes it another set, even with the same main file.
    let mut is_same = true;
    if saved.is("retired") {
        is_same = plan.is_some_and(|plan| plan.get(PREVIOUS_MEMORY_FILE).is_some());
        for name in with_auxiliaries(PREVIOUS_MEMORY_FILE) {
            is_same = is_same
                && match leftover(directory, &name)? {
                    Some(file) => planned(&file),
                    None => name != PREVIOUS_MEMORY_FILE,
                };
        }
    }
    if is_same {
        names.extend(with_auxiliaries(PREVIOUS_MEMORY_FILE));
    }
    let mut files = Vec::new();
    for name in names {
        let file = leftover(directory, &name)?;
        files.extend(file.filter(|file| plan.is_none() || planned(file)));
    }
    Ok(files)
}

fn now_millis() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.map_or(0, |elapsed| elapsed.as_millis());
    i64::try_from(now).unwrap_or(i64::MAX)
}

/// The state of the data of 0.15, or none when there is nothing to tell.
pub fn previous_data(directory: &Path, action: &Action) -> Result<Option<JsValue>> {
    let attempt_changed = || fail("upgrade_attempt_changed");
    let source_changed = || fail("upgrade_source_changed");
    if !Receipt::exists(directory)? {
        return match action.attempt() {
            Some(_) => Err(attempt_changed()),
            None => Ok(None),
        };
    }
    let _held = acquire_file_lock(&directory.join(LOCK), LockOptions::default())?;
    let saved = Receipt::read(directory)?.filter(|saved| saved.is("published"));
    if let Some(attempt) = action.attempt()
        && !saved
            .as_ref()
            .is_some_and(|saved| saved.attempt() == attempt && !saved.is("cleanup_done"))
    {
        return Err(attempt_changed());
    }
    let Some(saved) = saved else {
        return Ok(None);
    };
    let is_retiring = saved.get("cleanup").is_some();
    let excluded: HashSet<String> = saved
        .deferred()
        .into_iter()
        .map(|item| item.backup.id)
        .collect();
    let is_pending = !excluded.is_empty();
    let has_failed = saved.text("failed_sha256").is_some() && !saved.is("retired");
    let flag = JsValue::Bool;
    if saved.is("cleanup_done") {
        return Ok((is_pending && *action == Action::Status).then(|| {
            object([
                ("cleanup_pending", flag(true)),
                ("migration_failed", flag(has_failed)),
                ("can_retire", flag(false)),
            ])
        }));
    }
    // A removal that the person confirmed is completed even after an interruption.
    if is_pending && !is_retiring && action.is_unattended() {
        return Ok(None);
    }
    // After a failure the earlier identity is kept: the same difference is compared again at the
    // next start.
    let is_unverified = needs_origin_check(directory, &saved) || (is_pending && has_failed);
    if is_unverified && action.is_unattended() {
        return Ok(None);
    }
    if !is_unverified && has_failed {
        return match action {
            Action::Retire { .. } => Err(source_changed()),
            _ => Ok(Some(object([("migration_failed", flag(true))]))),
        };
    }
    let now = now_millis();
    let date = |name: &str| match saved.text(name) {
        Some(at) => parse_date(&at)
            .map(Some)
            .ok_or_else(|| fail("upgrade_receipt_invalid")),
        None => Ok(None),
    };
    let expires = date("published_at")?.unwrap_or(now) + KEPT;
    let is_near = !is_pending && !is_unverified && now >= expires - NOTICE;
    let shown = date("notice_shown_at")?;
    let deadline = expires.max(shown.unwrap_or(now) + NOTICE);
    if *action == Action::Automatic && !is_retiring && (shown.is_none() || now < deadline) {
        return Ok(None);
    }
    if matches!(action, Action::Notice { .. }) {
        if is_near && shown.is_none() && !is_retiring {
            let at = text(&iso_string(now).unwrap_or_default());
            let next = saved.clone().with("notice_shown_at", at);
            next.persist(directory, Some(&saved))?;
        }
        return Ok(None);
    }
    with_upgrade_backups(directory, &excluded, |backups| {
        let source = previous_file(directory);
        let files = leftovers(directory, &saved, backups)?;
        if *action == Action::Status {
            if files.is_empty() && !is_pending {
                return Ok(None);
            }
            #[allow(clippy::cast_precision_loss)]
            let bytes = files.iter().map(|file| file.bytes).sum::<u64>() as f64;
            let is_dated = !is_unverified && !is_pending;
            let at = iso_string(deadline).filter(|_| is_dated);
            let mut status = object([
                ("cleanup_pending", flag(is_pending)),
                ("migration_failed", flag(has_failed)),
                ("can_retire", flag(!files.is_empty())),
                ("attempt", text(&saved.attempt())),
                ("bytes", JsValue::Number(bytes)),
                ("delete_at", at.as_deref().map_or(JsValue::Null, text)),
                ("warn", flag(is_near)),
                ("acknowledged", flag(shown.is_some())),
                ("retiring", flag(is_retiring)),
                ("unverified", flag(is_unverified)),
            ]);
            if is_unverified {
                let confirmation = text(&confirmation(&source, &saved.attempt())?);
                crate::snapshot::put(&mut status, "confirmation", confirmation);
            }
            return Ok(Some(status));
        }
        if is_importing(directory)
            || restore_state_block(&directory.join(MEMORY_FILE))?.is_some()
            || restore_state_block(&source)?.is_some()
        {
            return Err(fail("upgrade_retirement_blocked"));
        }
        let has_source = files.iter().any(|file| file.name == PREVIOUS_MEMORY_FILE);
        if !saved.is("retired") && !has_source {
            return Err(source_changed());
        }
        if has_source {
            require_offline(directory, &source)?;
            let confirmed = match action {
                Action::Retire { confirmation, .. } => confirmation.as_deref(),
                _ => None,
            };
            if is_unverified {
                if confirmed != Some(&confirmation(&source, &saved.attempt())?) {
                    return Err(attempt_changed());
                }
            } else if confirmed.is_some() {
                return Err(attempt_changed());
            } else if !saved.is("retired") && origin(&source)? != saved.source() {
                return Err(source_changed());
            }
        }
        let mut plan = saved.clone();
        if is_retiring {
            // The interruption may have been before the folder of the receipt was flushed.
            durable::sync_directory(directory)?;
        } else {
            let names = files.iter();
            let names = names.map(|file| (file.name.as_str().into(), text(&file.identity)));
            plan = plan
                .with("retired", flag(true))
                .with("cleanup", JsValue::Object(names.collect()));
            plan.persist(directory, Some(&saved))?;
        }
        for file in &files {
            let current = leftover(directory, &file.name)?;
            if current.is_none_or(|current| current.identity != file.identity) {
                return Err(fail("upgrade_cleanup_changed"));
            }
            durable::crash_point();
            fs::remove_file(&file.path).at(&file.path)?;
        }
        if is_there(&directory.join("backups"))? {
            durable::sync_directory(&directory.join("backups"))?;
        }
        durable::sync_directory(directory)?;
        let done = plan.clone().without(["cleanup"]);
        let done = done.with("cleanup_done", flag(true));
        done.persist(directory, Some(&plan))?;
        note(directory, "previous_retired");
        Ok(None)
    })
}
