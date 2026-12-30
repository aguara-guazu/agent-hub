//! The upgrade of the memory of 0.15 to the file of 1.0, as `upgrade.ts` does it.
//!
//! The old database is never written: a copy is migrated and compacted beside it, a backup of
//! everything is verified, and only then the copy takes its name. The receipt tells the next start
//! what to go on with after an interruption at any point.

mod files;
mod image;
mod offline;
mod previous;
mod publish;
mod receipt;
mod stage;
mod temporaries;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use files::{any_auxiliary, fail, is_there, look, origin, stamp};
use offline::require_offline;
use receipt::Receipt;

pub use previous::{Action, previous_data};
pub use temporaries::clean_legacy_backup_temporaries;

use crate::locks::{LockOptions, LockProbe, acquire_file_lock_reporting, probe_lock_state};
use crate::log::event;
use crate::paths::{MEMORY_FILE, PREVIOUS_MEMORY_FILE, sibling};
use crate::restore::restore_state_block;
use crate::snapshot::{SnapshotOptions, discard_provisional_backup};
use crate::{Error, Result};

const LOCK: &str = ".upgrade.lock";
const WAIT: Duration = Duration::from_secs(10 * 60);
const WAIT_TOLD_EVERY: Duration = Duration::from_secs(4);

/// Receives each phase, its percentage and, while one is being written, the file that grows.
/// Without a file, only the call itself proves that the work goes on.
pub type Report = Arc<dyn Fn(&str, u8, Option<&Path>) + Send + Sync>;

/// Reports only after real work, once a second at most. One that is blocked must not look alive.
struct Meter {
    report: Report,
    last: Mutex<Option<Instant>>,
}

impl Meter {
    fn new(report: &Report) -> Self {
        Self {
            report: report.clone(),
            last: Mutex::default(),
        }
    }

    fn tick(&self, phase: &str, percent: u8, bytes: Option<u64>, work: Option<&Path>) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if last.is_some_and(|last| last.elapsed() < Duration::from_secs(1)) {
            return;
        }
        *last = Some(Instant::now());
        drop(last);
        match bytes {
            Some(bytes) => {
                let phase = format!("{phase} · {} MiB", bytes / (1024 * 1024));
                (self.report)(&phase, percent, work);
            }
            None => (self.report)(phase, percent, work),
        }
    }
}

/// The parts of an upgrade in course.
struct Upgrade<'a> {
    directory: &'a Path,
    vault: &'a Path,
    snapshots: &'a SnapshotOptions,
    report: Report,
}

fn note(directory: &Path, name: &str) {
    event(directory, "upgrade", name, &[]);
}

fn previous_file(directory: &Path) -> PathBuf {
    directory.join(PREVIOUS_MEMORY_FILE)
}

fn stage_folder(directory: &Path, attempt: &str) -> PathBuf {
    directory.join(format!(".upgrade-{attempt}"))
}

fn needs_origin_check(directory: &Path, saved: &Receipt) -> bool {
    if saved.is("retired") {
        return false;
    }
    if saved.text("published_at").is_none() || saved.text("source_sha256").is_none() {
        return true;
    }
    let known = if saved.text("failed_sha256").is_some() {
        saved.text("failed_source")
    } else {
        saved.text("source")
    };
    origin(&previous_file(directory)).ok() != known
}

/// Whether there is something to do before opening the memory. It compares no content.
#[must_use]
pub fn needs_startup_upgrade(directory: &Path) -> bool {
    let answer = || -> Result<bool> {
        let lock = directory.join(LOCK);
        if is_there(&sibling(&lock, ".sqlite"))?
            && probe_lock_state(&lock, true)? != LockProbe::Free
        {
            return Ok(true);
        }
        let Some(saved) = Receipt::read(directory)? else {
            let source = previous_file(directory);
            return Ok(
                look(&source)?.is_some_and(|entry| entry.size() > 0) || any_auxiliary(&source)?
            );
        };
        if !saved.deferred().is_empty() || saved.is("replacing") || !saved.is("published") {
            return Ok(true);
        }
        let current = look(&directory.join(MEMORY_FILE))?;
        if !current.is_some_and(|entry| entry.is_single_file() && entry.size() > 0) {
            return Ok(true);
        }
        Ok(needs_origin_check(directory, &saved))
    };
    // What cannot be told belongs to the upgrade, that explains it.
    answer().unwrap_or(true)
}

/// Whether the memory has to wait for an upgrade that did not end. A difference that appears once
/// there is a published database belongs to the next start.
pub fn publication_pending(directory: &Path) -> Result<bool> {
    let Some(saved) = Receipt::read(directory)? else {
        return Ok(needs_startup_upgrade(directory));
    };
    if saved.is("replacing") {
        return Ok(true);
    }
    if !saved.is("published") {
        return Ok(needs_startup_upgrade(directory));
    }
    if needs_origin_check(directory, &saved) {
        note(directory, "previous_deferred_until_restart");
    }
    Ok(false)
}

/// Brings the data of 0.15 to the file of 1.0, or goes on with what an earlier start left.
pub fn upgrade_memory(
    directory: &Path,
    vault: &Path,
    snapshots: &SnapshotOptions,
    report: Report,
) -> Result<()> {
    let source = previous_file(directory);
    if !Receipt::exists(directory)? && look(&source)?.is_none_or(|entry| entry.size() == 0) {
        if any_auxiliary(&source)? {
            return Err(fail("upgrade_orphan_auxiliary"));
        }
        return Ok(());
    }
    let mut told = Duration::ZERO;
    let mut waiting = |elapsed: Duration| {
        if elapsed >= told {
            told = elapsed + WAIT_TOLD_EVERY;
            report("Esperando que otro proceso libere los datos", 1, None);
        }
    };
    let options = LockOptions::with_timeout(WAIT);
    let lock = acquire_file_lock_reporting(&directory.join(LOCK), options, &mut waiting);
    let _held = lock.map_err(|error| match &error {
        Error::Rejected { code, .. } if code == "snapshot_lock_timeout" => {
            fail("upgrade_lock_timeout")
        }
        _ => error,
    })?;
    let attempt = uuid::Uuid::new_v4().to_string();
    let upgrade = Upgrade {
        directory,
        vault,
        snapshots,
        report,
    };
    stage::sweep(directory, None)?;
    let done = upgrade.run(&attempt);
    // What cannot be proved to be of this attempt stays.
    let _ = stage::sweep(directory, Some(&attempt));
    done
}

impl Upgrade<'_> {
    fn say(&self, phase: &str, percent: u8, work: Option<&Path>) {
        (self.report)(phase, percent, work);
    }

    fn target(&self) -> PathBuf {
        self.directory.join(MEMORY_FILE)
    }

    fn run(&self, attempt: &str) -> Result<()> {
        let directory = self.directory;
        let (source, target) = (previous_file(directory), self.target());
        let mut saved = Receipt::read(directory)?;
        if let Some(receipt) = saved.take_if(|receipt| receipt.is("replacing")) {
            self.verify_backup(&receipt)?;
            self.say("Publicando tus datos", 98, None);
            saved = Some(self.replace(receipt, None)?);
        }
        if let Some(receipt) = saved.take_if(|receipt| receipt.is("published")) {
            return self.keep_published(receipt, attempt);
        }
        let current = look(&target)?;
        let fingerprint = origin(&source)?;
        if saved
            .as_ref()
            .is_some_and(|saved| saved.source() != fingerprint)
        {
            return Err(fail("upgrade_source_changed"));
        }
        if current.is_some() && saved.is_none() {
            return Err(fail("upgrade_ambiguous_destination"));
        }
        if look(&source)?.is_none_or(|entry| entry.size() == 0)
            || restore_state_block(&source)?.is_some()
            || restore_state_block(&target)?.is_some()
        {
            return Err(fail("upgrade_not_admitted"));
        }
        require_offline(directory, &source)?;
        // The copy already has the name: only what follows is left.
        if let Some(saved) = saved.as_ref().filter(|_| current.is_some()) {
            self.verify_backup(saved)?;
            return self.publish(saved, Some(saved), true);
        }
        let receipt = self.prepare(&fingerprint, attempt, saved.as_ref(), None)?;
        self.publish(&receipt, saved.as_ref(), false)
    }

    /// With a published database nothing of 0.15 keeps the hub from opening. Only another content,
    /// once proved, starts a second migration.
    fn keep_published(&self, mut saved: Receipt, attempt: &str) -> Result<()> {
        let directory = self.directory;
        if !saved.deferred().is_empty() {
            match self.discard_deferred(&saved) {
                Ok(next) => saved = next,
                Err(_) => {
                    note(directory, "provisional_cleanup_deferred");
                    saved = Receipt::read(directory)?.unwrap_or(saved);
                }
            }
            if !saved.is_active(directory)? {
                note(directory, "provisional_active_identity_changed");
                return Ok(());
            }
        }
        if saved.is("retired") {
            if is_there(&previous_file(directory))? {
                note(directory, "previous_ignored_after_retirement");
            }
            return Ok(());
        }
        let current = look(&self.target())?;
        if !current.is_some_and(|entry| entry.is_single_file() && entry.size() > 0) {
            return Err(fail("upgrade_published_missing"));
        }
        self.migrate_again(&saved, attempt)
    }

    /// Discards the backups of attempts that did not take effect. Each keeps the attempt it came
    /// after, that is what proves it.
    fn discard_deferred(&self, saved: &Receipt) -> Result<Receipt> {
        let pending = saved.deferred();
        if pending.is_empty() || !saved.is("published") || saved.is("replacing") {
            return Ok(saved.clone());
        }
        let before = pending.len();
        let mut kept = Vec::new();
        for item in pending {
            let is_current = item.backup.id == saved.backup();
            let discard =
                || discard_provisional_backup(self.directory, &item.backup, &item.parent).is_ok();
            if is_current || !discard() {
                note(self.directory, "provisional_cleanup_deferred");
                kept.push(item);
            }
        }
        if kept.len() == before {
            return Ok(saved.clone());
        }
        let mut next = saved.clone().without(["provisional", "deferred_backups"]);
        if !kept.is_empty() {
            next = next.with_deferred(&kept);
        }
        next.persist(self.directory, Some(saved))?;
        Ok(next)
    }

    /// The hash and the identity of the data of 0.15, when they are not the ones that were
    /// published. Data that is in use or cannot be read is left for another start.
    fn changed_since(&self, saved: &Receipt) -> Option<(String, String)> {
        let directory = self.directory;
        let source = previous_file(directory);
        let compare = || -> Result<Option<(String, String)>> {
            let published_at = saved
                .text("published_at")
                .unwrap_or_else(crate::snapshot::now);
            let published_at = receipt::text(&published_at);
            if !is_there(&source)? {
                let next = saved.clone().with("published_at", published_at);
                let next = next.with("retired", hub_js::JsValue::Bool(true));
                next.persist(directory, Some(saved))?;
                note(directory, "previous_missing");
                return Ok(None);
            }
            let identity = origin(&source)?;
            let failed = saved.text("failed_sha256");
            let known = saved
                .text("source_sha256")
                .filter(|_| saved.source() == identity);
            if saved.text("failed_source").as_ref() == Some(&identity)
                || (known.is_some() && saved.text("published_at").is_some() && failed.is_none())
            {
                return Ok(None);
            }
            let phase = "Comprobando los datos de la versión anterior";
            self.say(phase, 1, None);
            let hash = match known {
                Some(hash) => hash,
                None => {
                    let meter = Meter::new(&self.report);
                    let mut read = |bytes| meter.tick(phase, 1, Some(bytes), None);
                    image::logical_digest(&source, &mut read)?
                }
            };
            if origin(&source)? != identity {
                return Ok(None);
            }
            let recorded = saved.text("source_sha256");
            if recorded.as_ref().is_some_and(|recorded| *recorded != hash) {
                if failed.as_ref() == Some(&hash) {
                    let next = saved.clone();
                    let next = next.with("failed_source", receipt::text(&identity));
                    next.persist(directory, Some(saved))?;
                    return Ok(None);
                }
                return Ok(Some((hash, identity)));
            }
            let next = saved.clone().without(["failed_source", "failed_sha256"]);
            let next = next
                .with("source", receipt::text(&identity))
                .with("source_sha256", receipt::text(&hash))
                .with("published_at", published_at);
            next.persist(directory, Some(saved))?;
            note(
                directory,
                if recorded.is_some() {
                    "previous_identity_updated"
                } else {
                    "previous_source_sealed"
                },
            );
            Ok(None)
        };
        compare().unwrap_or_else(|error| {
            let damaged =
                matches!(&error, Error::Rejected { code, .. } if code == "upgrade_wal_invalid");
            note(
                directory,
                if damaged {
                    "previous_wal_damaged"
                } else {
                    "previous_check_deferred"
                },
            );
            None
        })
    }

    fn migrate_again(&self, saved: &Receipt, attempt: &str) -> Result<()> {
        let directory = self.directory;
        let Some((hash, identity)) = self.changed_since(saved) else {
            return Ok(());
        };
        let source = previous_file(directory);
        let migrate = || -> Result<()> {
            require_offline(directory, &source)?;
            if restore_state_block(&source)?.is_some()
                || restore_state_block(&self.target())?.is_some()
            {
                return Err(fail("upgrade_not_admitted"));
            }
            let receipt = self.prepare(&identity, attempt, None, Some(saved))?;
            if receipt.text("source_sha256").as_ref() != Some(&hash) {
                return Err(fail("upgrade_source_changed"));
            }
            let stage = stage_folder(directory, attempt).join(MEMORY_FILE);
            self.say("Publicando tus datos", 98, Some(&stage));
            self.replace(receipt, Some(saved))?;
            Ok(())
        };
        let Err(error) = migrate() else {
            return Ok(());
        };
        // Once the exchange began it has to be finished before the memory opens. Until then the
        // active files and the published receipt are the earlier ones.
        let current = Receipt::read(directory)?.ok_or_else(|| fail("upgrade_receipt_changed"))?;
        if current.is("replacing") {
            self.verify_backup(&current)?;
            self.replace(current, None)?;
            return Ok(());
        }
        if !current.is("published") {
            return Err(error);
        }
        if current.attempt() != saved.attempt() {
            return Ok(());
        }
        crate::log::report("upgrade", &error);
        note(directory, "previous_migration_failed");
        let failed = current.clone();
        let failed = failed
            .with("failed_sha256", receipt::text(&hash))
            .with("failed_source", receipt::text(&identity));
        let recorded = failed.persist(directory, Some(&current));
        if recorded
            .and_then(|()| self.discard_deferred(&failed))
            .is_err()
        {
            note(directory, "previous_failure_record_deferred");
        }
        Ok(())
    }

    fn sealed_is(&self, path: &Path, receipt: &Receipt) -> Result<bool> {
        Ok(stamp(path)?.is_some_and(|stamp| stamp == receipt.sealed()))
    }
}
