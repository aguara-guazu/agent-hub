//! The folder where an attempt works, and the copy it migrates there.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hub_js::{JsValue, parse, stringify};

use super::files::{fail, look, origin, stage_identity, stamp};
use super::receipt::{Receipt, TEMPORARY, object, text};
use super::{Meter, Upgrade, image, previous_file, stage_folder};
use crate::engine::{DEFAULT_BUSY_TIMEOUT, Engine, Role};
use crate::locks::{LockProbe, probe_lock_state};
use crate::log::At;
use crate::migrations::{
    MigrationOptions, VersionState, migrate_file, read_versions, validate_versions,
};
use crate::paths::{MEMORY_FILE, sibling};
use crate::snapshot::{
    CreateOptions, Manifest, Progress, SnapshotOptions, SnapshotProgress, SnapshotStore, Transfer,
    UpgradeOrigin, is_snapshot_id, private_directory, require_backup_space, upgrade_field,
};
use crate::{Result, durable, process};

const OWNER: &str = ".owner.json";
const MIGRATION: Duration = Duration::from_secs(30 * 60);
const CUT: Duration = Duration::from_secs(5 * 60);
const GIB: u128 = 1024 * 1024 * 1024;
/// The tables whose rows have to be the same after the migration.
const COUNTED: [&str; 12] = [
    "entities",
    "sources",
    "versions",
    "fragments",
    "embeddings",
    "entity_embeddings",
    "links",
    "fragment_projects",
    "changes",
    "jobs",
    "shared_events",
    "interhub_events",
];

type Counts = HashMap<&'static str, f64>;

/// Removes the folders of attempts that ended, and the receipts that were not put in place. One without an owner, that an older version left,
/// or that an unfinished publication names, is never disposable by its name.
pub(super) fn sweep(directory: &Path, finished: Option<&str>) -> Result<()> {
    let receipt = Receipt::read(directory)?;
    for entry in fs::read_dir(directory).at(directory)? {
        let name = entry?.file_name();
        // Written only by the holder of the lock, that is this one now.
        let is_receipt = name
            .to_str()
            .and_then(|name| name.strip_prefix(TEMPORARY))
            .is_some_and(is_snapshot_id);
        if is_receipt {
            let _ = fs::remove_file(directory.join(&name));
            continue;
        }
        let id = name
            .to_str()
            .and_then(|name| name.strip_prefix(".upgrade-"))
            .filter(|id| is_snapshot_id(id));
        let Some(id) = id else { continue };
        let is_pending = |receipt: &Receipt| receipt.attempt() == id && !receipt.is("published");
        if receipt.as_ref().is_some_and(is_pending) {
            continue;
        }
        // What is ambiguous, busy or unreadable stays.
        let _ = remove(&directory.join(&name), id, finished == Some(id));
    }
    Ok(())
}

fn remove(work: &Path, id: &str, is_finished: bool) -> Result<Option<()>> {
    let Some(identity) = stage_identity(work)? else {
        return Ok(None);
    };
    let marker = work.join(OWNER);
    if !look(&marker)?.is_some_and(|entry| entry.is_single_file() && entry.size() <= 1024) {
        return Ok(None);
    }
    let owner = parse(&fs::read_to_string(&marker).at(&marker)?)?;
    let is = |name, expected: &str| owner.get(name) == Some(&text(expected));
    if !is("attempt", id) || !is("identity", &identity) {
        return Ok(None);
    }
    let pid = match owner.get("pid") {
        Some(JsValue::Number(pid)) => format!("{pid}").parse::<u32>().ok(),
        _ => None,
    };
    let Some(pid) = pid.filter(|pid| *pid > 0) else {
        return Ok(None);
    };
    let is_own = is_finished && pid == std::process::id();
    if !is_own && process::alive(pid) != Some(false) {
        return Ok(None);
    }
    let lock = work.join(".agenthub.lock");
    if look(&sibling(&lock, ".sqlite"))?.is_some()
        && probe_lock_state(&lock, true)? != LockProbe::Free
    {
        return Ok(None);
    }
    if stage_identity(work)?.as_ref() == Some(&identity) {
        fs::remove_dir_all(work).at(work)?;
    }
    Ok(Some(()))
}

fn count(engine: &Engine) -> Result<Counts> {
    let mut counts = Counts::new();
    for table in COUNTED {
        let known = "SELECT 1 FROM sqlite_schema WHERE type='table' AND name=$1";
        if engine.query(known, &[table.into()])?.is_empty() {
            continue;
        }
        let rows = engine.query(&format!("SELECT count(*) AS n FROM {table}"), &[])?;
        counts.insert(
            table,
            rows.first().and_then(|row| row.number("n")).unwrap_or(0.0),
        );
    }
    Ok(counts)
}

impl Upgrade<'_> {
    /// What each step of a backup says while it looks for one that can be used again, and later
    /// while it makes one.
    fn observer(
        &self,
        size: u128,
        stage: &Path,
        looking: &Arc<AtomicBool>,
        verifying: &Arc<AtomicBool>,
    ) -> Progress {
        let (report, meter) = (self.report.clone(), Meter::new(&self.report));
        let (looking, verifying) = (looking.clone(), verifying.clone());
        let stage = stage.to_path_buf();
        Progress::new(move |step| {
            let looking = looking.load(Ordering::Relaxed);
            let either = |first, second| if looking { first } else { second };
            match step {
                SnapshotProgress::SpaceEntry => {
                    let phase = if looking {
                        "Comprobando los archivos del respaldo"
                    } else {
                        "Calculando el espacio para el respaldo"
                    };
                    meter.tick(phase, either(1, 8), None, None);
                }
                SnapshotProgress::SourceCheck(bytes) => {
                    let phase = "Comprobando los datos del respaldo";
                    meter.tick(phase, either(1, 9), Some(bytes), None);
                }
                SnapshotProgress::Transfer(_, bytes) if looking => {
                    meter.tick("Verificando el respaldo anterior", 1, Some(bytes), None);
                }
                SnapshotProgress::Transfer(Transfer::Write, bytes) => {
                    meter.tick("Escribiendo el respaldo", 46, Some(bytes), None);
                }
                SnapshotProgress::Transfer(operation, bytes) => {
                    let verifying = verifying.load(Ordering::Relaxed);
                    let percent = if verifying { 48 } else { 47 };
                    let work = (operation == Transfer::Extract).then_some(stage.as_path());
                    meter.tick("Verificando el respaldo", percent, Some(bytes), work);
                }
                SnapshotProgress::VerifyArchive => {
                    report("Verificando el contenido del respaldo", 47, Some(&stage));
                }
                SnapshotProgress::InspectCopy(copy) => {
                    let phase = "Verificando la integridad de la copia";
                    report(phase, either(1, 10), Some(copy));
                }
                // Without a file to look at, only bytes that were copied prove the work.
                SnapshotProgress::BackupCopy(bytes) => {
                    let copied = bytes / (1024 * 1024);
                    let phase = format!("Copiando los datos para el respaldo · {copied} MiB");
                    report(&phase, 9, None);
                }
                SnapshotProgress::ArchiveProgress(bytes) => {
                    let part = (30 * u128::from(bytes)).checked_div(size).unwrap_or(35);
                    let percent = u8::try_from(part.min(35)).map_or(45, |part| 10 + part);
                    meter.tick("Guardando el respaldo", percent, Some(bytes), Some(&stage));
                }
            }
        })
    }

    /// Leaves in the folder of `attempt` the database that is to be published, and a verified
    /// backup of everything. `pending` is what an interrupted attempt recorded; `previous`, what
    /// is published when 0.15 wrote again.
    pub(super) fn prepare(
        &self,
        fingerprint: &str,
        attempt: &str,
        pending: Option<&Receipt>,
        previous: Option<&Receipt>,
    ) -> Result<Receipt> {
        let directory = self.directory;
        let source = previous_file(directory);
        let work = stage_folder(directory, attempt);
        let stage = work.join(MEMORY_FILE);
        let length = |path: &Path| -> Result<u128> {
            Ok(look(path)?.map_or(0, |entry| u128::from(entry.size())))
        };
        let size = length(&source)? + length(&sibling(&source, "-wal"))?;
        let meter = Meter::new(&self.report);
        let (looking, verifying) = (Arc::new(AtomicBool::new(true)), Arc::default());
        let options = SnapshotOptions {
            cut_timeout: Some(CUT),
            progress: self.observer(size, &stage, &looking, &verifying),
            ..self.snapshots.clone()
        };
        let mut backups = SnapshotStore::new(directory, self.vault, options);

        private_directory(&work, false)?;
        let identity = stage_identity(&work)?;
        let owner = object([
            ("attempt", text(attempt)),
            ("pid", JsValue::Number(f64::from(std::process::id()))),
            ("identity", identity.as_deref().map_or(JsValue::Null, text)),
        ]);
        let mut marker = durable::create_new(&work.join(OWNER)).at(&work)?;
        marker.write_all(stringify(&owner).as_bytes())?;
        marker.sync_all()?;
        drop(marker);
        durable::sync_directory(&work)?;

        self.say("Buscando un respaldo de estos datos", 1, None);
        let parent = previous.map(Receipt::attempt);
        // A backup that could not be discarded is not one to use again.
        let manifest = if previous.is_some_and(|previous| !previous.deferred().is_empty()) {
            None
        } else {
            let phase = "Comprobando los datos previos";
            let mut read = |bytes| meter.tick(phase, 1, Some(bytes), None);
            backups.reusable_upgrade(
                &work,
                || image::files_digest(&source, &mut read),
                pending.map(Receipt::backup).as_deref(),
                parent.as_deref(),
            )?
        };
        looking.store(false, Ordering::Relaxed);
        self.unchanged(&source, fingerprint)?;
        // The sealed copy of these same data already passed the migration and the compaction. The
        // rest of the data is that of the backup that is to be published.
        if let (Some(pending), Some(manifest)) = (pending, &manifest)
            && pending.text("source_sha256").is_some()
            && let Some(of) = pending.text("backupSource")
            && upgrade_field(&manifest.value, "source") == Some(of)
        {
            return Ok(pending.clone().with("backup", text(&manifest.id)));
        }
        self.require_space(&backups, &source, size, manifest.is_some(), &meter)?;
        for suffix in ["", "-wal"] {
            let from = sibling(&source, suffix);
            if !suffix.is_empty() && length(&from)? == 0 {
                continue;
            }
            let (phase, percent) = if suffix.is_empty() {
                ("Copiando la base de datos", 2)
            } else {
                ("Copiando los últimos cambios", 4)
            };
            self.say(phase, percent, Some(&stage));
            let mut copied = |bytes| meter.tick(phase, percent, Some(bytes), None);
            image::copy(&from, &sibling(&stage, suffix), &mut copied)?;
        }
        self.unchanged(&source, fingerprint)?;

        self.say("Comprobando la copia", 5, Some(&stage));
        let mut read = |bytes| meter.tick("Comprobando la copia", 5, Some(bytes), None);
        let backup_source = image::files_digest(&stage, &mut read)?;
        let source_sha256 = image::logical_digest(&stage, &mut read)?;
        self.say("Comprobando la estructura de la base", 6, Some(&stage));
        let versions = read_versions(&stage)?;
        if versions.is_empty() {
            return Err(fail("upgrade_unknown_schema"));
        }
        validate_versions(&versions)?;
        let before = count(&Engine::open(
            &stage,
            Role::Maintenance,
            DEFAULT_BUSY_TIMEOUT,
        )?)?;
        if !before.contains_key("entities") || !before.contains_key("fragments") {
            return Err(fail("upgrade_unknown_schema"));
        }
        // The backup stops the writers of the private copy: the one to go back to is never touched.
        backups.set_memory_database(stage.clone());
        let is_of_copy = |manifest: &Manifest| {
            upgrade_field(&manifest.value, "source").as_ref() == Some(&backup_source)
        };
        let manifest = match manifest {
            Some(manifest) if is_of_copy(&manifest) => manifest,
            Some(_) => return Err(fail("upgrade_source_changed")),
            None => {
                self.say("Guardando el respaldo", 8, Some(&stage));
                backups.set_upgrade(Some(UpgradeOrigin {
                    source: backup_source.clone(),
                    attempt: attempt.to_owned(),
                    parent,
                }));
                let created = backups.create(CreateOptions {
                    reason: Some("upgrade-v1"),
                    ..CreateOptions::default()
                })?;
                verifying.store(true, Ordering::Relaxed);
                self.say("Verificando el respaldo", 48, Some(&stage));
                let manifest = backups.verify(&created.path)?;
                if manifest.id != created.id || !is_of_copy(&manifest) {
                    return Err(fail("upgrade_backup_changed"));
                }
                manifest
            }
        };
        let counts = manifest.value.get("counts");
        for (table, count) in &before {
            let kept = counts.and_then(|counts| counts.get(table));
            if kept != Some(&JsValue::Number(*count)) {
                return Err(fail("upgrade_snapshot_count"));
            }
        }
        if let Some(pending) = pending
            && pending.text("backupSource").as_ref() == Some(&backup_source)
        {
            let pending = pending.clone().with("backup", text(&manifest.id));
            return Ok(pending.with("source_sha256", text(&source_sha256)));
        }

        self.say("Actualizando la memoria", 55, Some(&stage));
        migrate_file(
            &stage,
            MigrationOptions {
                quick_check: false,
                timeout: MIGRATION,
            },
        )?;
        if validate_versions(&read_versions(&stage)?)? != VersionState::Current {
            return Err(fail("upgrade_incomplete"));
        }
        self.say("Compactando la base", 85, Some(&stage));
        let after = self.compact(&stage)?;
        if before
            .iter()
            .any(|(table, count)| after.get(table) != Some(count))
        {
            return Err(fail("upgrade_count"));
        }
        let sealed = stamp(&stage)?.ok_or_else(|| fail("upgrade_missing_stage"))?;
        durable::sync_directory(&work)?;
        let receipt = Receipt::new(attempt, fingerprint, &sealed, &manifest.id);
        let receipt = receipt.with("backupSource", text(&backup_source));
        Ok(receipt.with("source_sha256", text(&source_sha256)))
    }

    fn unchanged(&self, source: &Path, fingerprint: &str) -> Result<()> {
        if origin(source)? == fingerprint {
            Ok(())
        } else {
            Err(fail("upgrade_source_changed"))
        }
    }

    fn require_space(
        &self,
        backups: &SnapshotStore,
        source: &Path,
        size: u128,
        has_backup: bool,
        meter: &Meter,
    ) -> Result<()> {
        let phase = "Calculando el espacio necesario";
        self.say(phase, 1, None);
        if has_backup {
            // What verifying it took is already free: the copy and its compaction are left.
            return require_backup_space(self.directory, &[], &[], size * 2 + GIB, &|| {});
        }
        let targets = backups.targets();
        let databases = [source, &targets.hub_db, &targets.decisions_db].map(Path::to_path_buf);
        let mut roots = vec![targets.originals.clone(), targets.recordings.clone()];
        roots.extend(targets.desktop_recordings.clone());
        let visited = || meter.tick(phase, 1, None, None);
        require_backup_space(self.directory, &databases, &roots, size + GIB, &visited)
    }

    fn compact(&self, stage: &Path) -> Result<Counts> {
        let engine = Engine::open(stage, Role::Writer, DEFAULT_BUSY_TIMEOUT)?;
        engine.exec(
            "PRAGMA temp_store=FILE; PRAGMA mmap_size=0; PRAGMA journal_mode=DELETE; \
             PRAGMA synchronous=FULL; PRAGMA page_size=4096; VACUUM",
        )?;
        self.say("Verificando la base compactada", 93, Some(stage));
        let first = |sql: &str| Ok::<_, crate::Error>(engine.query(sql, &[])?.into_iter().next());
        let page = first("PRAGMA page_size")?.and_then(|row| row.number("page_size"));
        if page != Some(4096.0) {
            return Err(fail("upgrade_page_size"));
        }
        let sound = first("PRAGMA quick_check(1)")?;
        if sound.as_ref().and_then(|row| row.text("quick_check")) != Some("ok")
            || first("SELECT 1 FROM pragma_foreign_key_check LIMIT 1")?.is_some()
        {
            return Err(fail("upgrade_integrity"));
        }
        count(&engine)
    }
}
