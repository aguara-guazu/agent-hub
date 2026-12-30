//! The moment in which the migrated copy takes the name of the memory.

use std::fs;
use std::path::Path;
use std::time::Duration;

use hub_js::JsValue;

use super::files::{AUXILIARIES, COMPONENTS, fail, is_there, look, origin, stamp};
use super::receipt::{Archive, Receipt};
use super::{Meter, Upgrade, previous_file, require_offline, stage_folder};
use crate::durable::{self, crash_point, sync_directory};
use crate::locks::{LockOptions, acquire_file_locks};
use crate::log::At;
use crate::paths::{MEMORY_FILE, sibling};
use crate::restore::restore_state_block;
use crate::snapshot::{
    Progress, SnapshotOptions, SnapshotProgress, SnapshotStore, upgrade_field,
    with_replacement_backup,
};
use crate::{Error, Result};

const EXCLUSIVE: Duration = Duration::from_secs(60);

fn link(from: &Path, to: &Path) -> Result<()> {
    crash_point();
    fs::hard_link(from, to).at(to)?;
    crash_point();
    Ok(())
}

fn unlink(path: &Path) -> Result<()> {
    crash_point();
    fs::remove_file(path).at(path)?;
    crash_point();
    Ok(())
}

fn links(path: &Path) -> Result<u64> {
    Ok(look(path)?.map_or(0, |entry| entry.links()))
}

fn stage_changed() -> Error {
    fail("upgrade_stage_changed")
}

fn archive_changed() -> Error {
    fail("upgrade_archive_changed")
}

impl Upgrade<'_> {
    /// The backup that a receipt names is there and is whole.
    pub(super) fn verify_backup(&self, receipt: &Receipt) -> Result<()> {
        let phase = "Verificando el respaldo anterior";
        self.say(phase, 97, None);
        let id = receipt.backup();
        let name = Path::new("backups").join(format!("{id}.ahb"));
        let staged = stage_folder(self.directory, &receipt.attempt()).join(&name);
        let file = if receipt.is("replacing") && is_there(&staged)? {
            staged
        } else {
            self.directory.join(&name)
        };
        let changed = || fail("upgrade_backup_changed");
        if !look(&file)?.is_some_and(|entry| entry.is_single_file()) {
            return Err(changed());
        }
        let meter = Meter::new(&self.report);
        let options = SnapshotOptions {
            progress: Progress::new(move |step| {
                if let SnapshotProgress::Transfer(_, bytes) = step {
                    meter.tick(phase, 97, Some(bytes), None);
                }
            }),
            ..self.snapshots.clone()
        };
        let manifest = SnapshotStore::new(self.directory, self.vault, options).verify(&file)?;
        let of = receipt.text("backupSource");
        if manifest.id != id || (of.is_some() && upgrade_field(&manifest.value, "source") != of) {
            return Err(changed());
        }
        Ok(())
    }

    /// Gives the copy the name of a memory that was not there. The receipt goes first: with it, a
    /// second name of the same file says how far this one got.
    pub(super) fn publish(
        &self,
        receipt: &Receipt,
        saved: Option<&Receipt>,
        is_linked: bool,
    ) -> Result<()> {
        let directory = self.directory;
        let (source, target) = (previous_file(directory), self.target());
        let work = stage_folder(directory, &receipt.attempt());
        let stage = work.join(MEMORY_FILE);
        self.say("Publicando tus datos", 98, Some(&stage));
        let files = [target.clone()];
        let held = acquire_file_locks(&files, LockOptions::with_timeout(EXCLUSIVE))?;
        require_offline(directory, &source)?;
        let mut is_cut = origin(&source)? == receipt.source()
            && restore_state_block(&source)?.is_none()
            && restore_state_block(&target)?.is_none()
            && look(&work)?.is_some_and(|entry| entry.info.is_dir());
        for suffix in AUXILIARIES {
            is_cut &= !is_there(&sibling(&stage, suffix))? && !is_there(&sibling(&target, suffix))?;
        }
        if !is_cut {
            return Err(fail("upgrade_cut_changed"));
        }
        let finish = || {
            sync_directory(&work)?;
            let done = receipt.clone().published();
            done.persist(directory, Some(receipt))
        };
        if is_linked
            && !is_there(&stage)?
            && self.sealed_is(&target, receipt)?
            && links(&target)? == 1
        {
            finish()?;
            return held.release();
        }
        if !self.sealed_is(&stage, receipt)? {
            return Err(stage_changed());
        }
        if is_linked {
            Receipt::check(directory, saved)?;
        } else {
            if is_there(&target)? || links(&stage)? != 1 {
                return Err(fail("upgrade_destination_conflict"));
            }
            if saved.is_some_and(|saved| saved.is_same(receipt)) {
                Receipt::check(directory, saved)?;
                // The interruption may have been before the folder of the receipt was flushed.
                sync_directory(directory)?;
            } else {
                receipt.persist(directory, saved)?;
            }
            link(&stage, &target)?;
        }
        sync_directory(directory)?;
        if links(&target)? != 2
            || !self.sealed_is(&target, receipt)?
            || !self.sealed_is(&stage, receipt)?
        {
            return Err(fail("upgrade_alias_unproven"));
        }
        unlink(&stage)?;
        finish()?;
        held.release()
    }

    /// Changes the published memory for the copy of `receipt`. With `replacing` recorded the cut
    /// is sealed: nothing that 0.15 writes later takes part in how this ends.
    pub(super) fn replace(&self, receipt: Receipt, previous: Option<&Receipt>) -> Result<Receipt> {
        let directory = self.directory;
        let (source, target) = (previous_file(directory), self.target());
        let work = stage_folder(directory, &receipt.attempt());
        let stage = work.join(MEMORY_FILE);
        let cut_changed = || fail("upgrade_cut_changed");
        with_replacement_backup(directory, &work, &receipt.backup(), |publication| {
            let files = [target.clone()];
            let held = acquire_file_locks(&files, LockOptions::with_timeout(EXCLUSIVE))?;
            Receipt::check(directory, Some(previous.unwrap_or(&receipt)))?;
            // Opening the memory changes the copy. One that is still as it was sealed has not been
            // opened, and only this process may do it now. Linux cannot tell that by itself.
            if previous.is_some() || !self.sealed_is(&target, &receipt)? {
                require_offline(directory, &target)?;
            }
            if restore_state_block(&target)?.is_some()
                || !look(&work)?.is_some_and(|entry| entry.info.is_dir())
            {
                return Err(cut_changed());
            }
            for suffix in AUXILIARIES {
                if is_there(&sibling(&stage, suffix))? {
                    return Err(cut_changed());
                }
            }
            let mut receipt = receipt.clone();
            let mut rollback = previous.cloned();
            if let Some(previous) = previous {
                require_offline(directory, &source)?;
                if origin(&source)? != receipt.source()
                    || restore_state_block(&source)?.is_some()
                    || !self.sealed_is(&stage, &receipt)?
                {
                    return Err(cut_changed());
                }
                let deferred = previous.deferred();
                if !deferred.is_empty() {
                    if !previous.is_active(directory)? {
                        return Err(fail("upgrade_published_changed"));
                    }
                    receipt = receipt.with_deferred(&deferred);
                }
                if let Some(provisional) = &publication.provisional {
                    let mut next = previous.clone().with_provisional(provisional);
                    if !deferred.is_empty() {
                        next = next.with_deferred(&deferred);
                    }
                    next.persist(directory, Some(previous))?;
                    rollback = Some(next);
                }
            }
            publication.publish()?;
            if let Some(previous) = previous {
                if origin(&source)? != receipt.source() || !self.sealed_is(&stage, &receipt)? {
                    return Err(cut_changed());
                }
                // Another restore may have replaced the active one while the backup was published:
                // the identity that is checked is the one the exchange will require.
                let archive = Archive::plan(&target)?;
                if !previous.published_as(archive.stamps[0].as_deref()) {
                    return Err(fail("upgrade_published_changed"));
                }
                let mut archives = previous.abandoned();
                archives.push(archive);
                receipt = receipt
                    .with_abandoned(&archives)
                    .with("replacing", JsValue::Bool(true));
                receipt.persist(directory, rollback.as_ref())?;
            } else {
                sync_directory(directory)?;
            }
            if let Err(error) = self.exchange(&receipt) {
                if let Some(rollback) = &rollback {
                    self.undo(&receipt, rollback)?;
                }
                return Err(error);
            }
            let done = receipt.clone().published();
            done.persist(directory, Some(&receipt))?;
            held.release()?;
            Ok(done)
        })
    }

    /// The active memory gets another durable name first. Then its auxiliaries move, and one
    /// rename replaces the active name. The receipt names both sides, so any interruption between
    /// the steps can be gone on with.
    fn exchange(&self, receipt: &Receipt) -> Result<()> {
        let directory = self.directory;
        let target = self.target();
        let work = stage_folder(directory, &receipt.attempt());
        let stage = work.join(MEMORY_FILE);
        let archives = receipt.abandoned();
        let archive = archives.last().ok_or_else(archive_changed)?;
        if is_there(&sibling(&target, "-journal"))? {
            return Err(archive_changed());
        }
        let kept = directory.join(&archive.name);
        let is_done = self.sealed_is(&target, receipt)?;
        if is_done {
            if is_there(&stage)? || links(&target)? != 1 {
                return Err(stage_changed());
            }
        } else {
            if !self.sealed_is(&stage, receipt)?
                || links(&stage)? != 1
                || stamp(&target)? != archive.stamps[0]
            {
                return Err(stage_changed());
            }
            if !is_there(&kept)? {
                if links(&target)? != 1 {
                    return Err(archive_changed());
                }
                link(&target, &kept)?;
            }
            sync_directory(directory)?;
        }
        if stamp(&kept)? != archive.stamps[0] || links(&kept)? != if is_done { 1 } else { 2 } {
            return Err(archive_changed());
        }
        for (suffix, expected) in COMPONENTS.iter().zip(&archive.stamps).skip(1) {
            let (from, to) = (sibling(&target, suffix), sibling(&kept, suffix));
            if !is_there(&from)? && stamp(&to)? == *expected {
                continue;
            }
            if is_done
                || expected.is_none()
                || is_there(&to)?
                || stamp(&from)? != *expected
                || links(&from)? != 1
            {
                return Err(archive_changed());
            }
            durable::rename(&from, &to).at(&to)?;
            sync_directory(directory)?;
        }
        if !is_done {
            durable::rename(&stage, &target).at(&target)?;
        }
        sync_directory(directory)?;
        sync_directory(&work)?;
        if !self.sealed_is(&target, receipt)? || stamp(&kept)? != archive.stamps[0] {
            return Err(archive_changed());
        }
        Ok(())
    }

    /// Before the exchange the published memory can stay. Only moves whose identity can still be
    /// proved are undone.
    fn undo(&self, receipt: &Receipt, previous: &Receipt) -> Result<()> {
        let directory = self.directory;
        let target = self.target();
        let archives = receipt.abandoned();
        let Some(archive) = archives.last() else {
            return Ok(());
        };
        if stamp(&target)? != archive.stamps[0] {
            return Ok(());
        }
        let kept = directory.join(&archive.name);
        if is_there(&kept)? {
            if stamp(&kept)? != archive.stamps[0] || links(&kept)? != 2 {
                return Err(archive_changed());
            }
            for (suffix, expected) in COMPONENTS.iter().zip(&archive.stamps).skip(1) {
                let (from, to) = (sibling(&kept, suffix), sibling(&target, suffix));
                if !is_there(&from)? {
                    continue;
                }
                if is_there(&to)? || stamp(&from)? != *expected {
                    return Err(archive_changed());
                }
                durable::rename(&from, &to).at(&to)?;
                sync_directory(directory)?;
            }
            unlink(&kept)?;
            sync_directory(directory)?;
        }
        for (suffix, expected) in COMPONENTS.iter().zip(&archive.stamps) {
            if stamp(&sibling(&target, suffix))? != *expected {
                return Err(archive_changed());
            }
        }
        previous.persist(directory, Some(receipt))
    }
}
