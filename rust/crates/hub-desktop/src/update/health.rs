//! When a new version is healthy. The watchdog and the recovery at the start
//! are in their own modules.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::time::{Instant, sleep_until};

use super::contract::{Healthy, Identity, Phase, Started, Transaction};
use super::journal::{
    self, Patch, advance_phase, clear_transaction_files, healthy_file, read_transaction,
    started_file,
};
use crate::{BoxFuture, Error, Log};

/// Start of the core and session of the desktop.
pub const HEALTH_STARTUP: Duration = Duration::from_secs(60);
/// Core, daemon, session and the MCP probe have to stay healthy this long in a row.
pub const HEALTH_STABLE: Duration = Duration::from_secs(30);
pub const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const HEALTH_MARGIN: Duration = Duration::from_secs(75);
/// What the new version has to confirm that it is healthy before the old one comes back.
pub const HEALTH_DEADLINE: Duration = HEALTH_STARTUP
    .saturating_add(HEALTH_STABLE)
    .saturating_add(HEALTH_PROBE_TIMEOUT)
    .saturating_add(HEALTH_MARGIN);

pub struct StableHealth {
    /// True when core, daemon, session and the MCP probe are healthy. It only reads.
    pub healthy: Box<dyn Fn() -> BoxFuture<'static, bool> + Send>,
    pub poll: Duration,
    pub stable: Duration,
    /// After this long it stops trying.
    pub give_up: Duration,
}

impl StableHealth {
    pub fn new(healthy: impl Fn() -> BoxFuture<'static, bool> + Send + 'static) -> Self {
        Self {
            healthy: Box::new(healthy),
            poll: Duration::from_secs(2),
            stable: HEALTH_STABLE,
            give_up: Duration::from_secs(5 * 60),
        }
    }
}

/// Stops an observation; a probe in course still ends.
#[derive(Clone)]
pub struct Watching(Arc<AtomicBool>);

impl Watching {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Watches without changing anything and runs `on_healthy` once, when health holds for the stable
/// window. One probe at a time.
pub fn when_stably_healthy(
    health: StableHealth,
    on_healthy: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
) -> Watching {
    let stopped = Watching(Arc::default());
    let watching = stopped.clone();
    tokio::spawn(async move {
        let started = Instant::now();
        let mut next = started + health.poll;
        let mut healthy_since = None;
        loop {
            sleep_until(next).await;
            if watching.0.load(Ordering::Acquire) || started.elapsed() > health.give_up {
                return;
            }
            let healthy = (health.healthy)().await;
            // The polls that fell due while the probe was in course are dropped.
            while next <= Instant::now() {
                next += health.poll.max(Duration::from_millis(1));
            }
            if !healthy {
                healthy_since = None;
                continue;
            }
            if healthy_since.get_or_insert_with(Instant::now).elapsed() >= health.stable {
                break;
            }
        }
        on_healthy().await;
    });
    stopped
}

pub struct HealthDeps {
    /// `<state_dir>/update`.
    pub update_dir: PathBuf,
    pub transaction: Transaction,
    pub app: Identity,
    pub health: StableHealth,
    /// Removes the backup durably; fails when something was left.
    pub discard_backup: Box<dyn FnOnce() -> BoxFuture<'static, Result<(), Error>> + Send>,
    /// Keeps the keys and other state before health is declared.
    pub on_confirmed: Box<dyn FnOnce() -> Result<(), Error> + Send>,
    /// Runs only once healthy, done and the cleanup of the transaction are durable.
    pub on_completed: Box<dyn FnOnce() + Send>,
    pub log: Log,
}

fn advance(dir: &Path, id: &str, phase: Phase, patch: Patch) -> Result<(), Error> {
    advance_phase(dir, id, phase, patch)
        .map(drop)
        .map_err(Error::Update)
}

/// Armed when the version just installed starts. It records its identity and, once healthy for
/// the stable window, writes `healthy-<id>.json`, removes the backup and only then closes the
/// transaction. When something fails the backup stays and the watchdog takes the version back.
pub fn confirm_when_healthy(deps: HealthDeps) -> Result<Watching, Error> {
    let HealthDeps {
        update_dir,
        transaction,
        app,
        health,
        discard_backup,
        on_confirmed,
        on_completed,
        log,
    } = deps;
    let id = transaction.id.clone();
    let version = transaction.to.version.clone();
    let marker = Started {
        id: id.clone(),
        version: version.clone(),
        app: app.clone(),
    };
    journal::write_json_durable(&started_file(&update_dir, &id), &marker.to_js())?;
    let current = read_transaction(&update_dir)
        .found()
        .filter(|current| current.id == id)
        .ok_or_else(|| {
            Error::Update("la transacción cambió antes de registrar la app nueva".to_owned())
        })?;
    let phase = match current.phase {
        Phase::Swapped => Phase::Launched,
        phase @ (Phase::Launched | Phase::Admitting | Phase::Admitted) => phase,
        phase => {
            let phase = phase.name();
            return Err(Error::Update(format!(
                "la fase {phase} no admite una app nueva"
            )));
        }
    };
    let patch = Patch {
        new_app: Some(Some(app)),
        ..Patch::default()
    };
    advance(&update_dir, &id, phase, patch)?;
    Ok(when_stably_healthy(health, move || {
        Box::pin(async move {
            let confirmed = async {
                on_confirmed()?;
                let marker = Healthy {
                    id: id.clone(),
                    version: version.clone(),
                    at: journal::now_iso(),
                };
                journal::write_json_durable(&healthy_file(&update_dir, &id), &marker.to_js())?;
                advance(&update_dir, &id, Phase::Healthy, Patch::default())?;
                discard_backup().await?;
                advance(&update_dir, &id, Phase::Done, Patch::default())?;
                clear_transaction_files(&update_dir, &id)?;
                on_completed();
                log(&format!(
                    "[updater] v{version}: actualización confirmada ({id})"
                ));
                Ok::<_, Error>(())
            };
            if let Err(error) = confirmed.await {
                log(&format!(
                    "[updater] no se confirmó la actualización; se conserva el respaldo y la evidencia: {error}"
                ));
            }
        })
    }))
}

#[cfg(unix)]
pub use legacy::{LegacyRollback, close_legacy_rollback, set_aside_damaged_journal};

#[cfg(unix)]
mod legacy {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use tokio::time::Instant;

    use super::super::contract::{Healthy, Phase, Transaction, dir_name, incoming_prefix};
    use super::super::journal::{
        self, Journal, Patch, Sides, bundle_version, healthy_file, inspect_sides, journal_file,
        read_transaction, rollback_request_file, set_journal_aside,
    };
    use super::super::watchdog::{Settled, settled};
    use super::advance;
    use crate::command::Runner;
    use crate::process_identity::{self, Identity as Probe};
    use crate::{BoxFuture, Error};

    const LIMIT: Duration = Duration::from_secs(15);

    pub struct LegacyRollback<'a> {
        pub update_dir: &'a Path,
        pub state_dir: &'a str,
        pub installed: Option<&'a str>,
        pub version: &'a str,
        pub expected_id: Option<&'a str>,
        pub runtime_ready: &'a (dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync),
        pub runner: &'a dyn Runner,
    }

    fn failure() -> Error {
        Error::Update(
            "No se pudo confirmar la instalación de Agent Hub antes de actualizar la memoria."
                .to_owned(),
        )
    }

    /// What is beside the bundle that may be the only copy of a version from before the upgrade
    /// of the memory. A copy of a download that was cut leaves the same name, with a later version
    /// or without one.
    fn old_backup(installed: &str) -> std::io::Result<Option<PathBuf>> {
        let prefix = incoming_prefix(installed);
        let mut beside = std::fs::read_dir(dir_name(installed))?.flatten();
        let old = beside.find(|entry| {
            entry.file_name().to_string_lossy().starts_with(&prefix)
                && bundle_version(&entry.path()).is_some_and(|found| found.starts_with("0."))
        });
        Ok(old.map(|entry| entry.path()))
    }

    /// Sets a damaged journal aside when nothing asks for it: no transaction was handed to this
    /// start, and it is known that no version from before the upgrade is beside the bundle. The
    /// answer is where it was left.
    pub fn set_aside_damaged_journal(
        update_dir: &Path,
        installed: Option<&str>,
        expected_id: Option<&str>,
    ) -> std::io::Result<Option<PathBuf>> {
        let free = expected_id.is_none()
            && installed.is_some_and(|installed| matches!(old_backup(installed), Ok(None)));
        if !free || !matches!(read_transaction(update_dir), Journal::Corrupt(_)) {
            return Ok(None);
        }
        set_journal_aside(update_dir).map(Some)
    }

    /// [`failure`] with the files that are in the way and what can be done with them.
    fn refusal(update_dir: &Path, damaged: bool, old: Option<&Path>) -> Error {
        let journal = journal_file(update_dir);
        let journal = journal.display();
        let what = match old {
            Some(old) => {
                let state = if damaged { "está dañado" } else { "falta" };
                let moved = if damaged { "esos dos" } else { "esa copia" };
                format!(
                    "El archivo {journal} {state} y al lado de la aplicación quedó {}, que puede \
                     ser la única copia de tu versión anterior. Mové {moved} a otra carpeta sin \
                     borrar nada y volvé a abrir Agent Hub. Con esa copia podés volver a la versión \
                     anterior.",
                    old.display()
                )
            }
            None if damaged => {
                format!("El archivo {journal} está dañado. Volvé a abrir Agent Hub.")
            }
            None => return failure(),
        };
        Error::Update(format!("{} {what}", failure()))
    }

    /// The watchdog of 0.15 only knows the health marker: before changing data its window to take
    /// the version back is closed. Admission, journal and backup stay pending until
    /// `confirm_when_healthy` ends its checks.
    pub async fn close_legacy_rollback(options: &LegacyRollback<'_>) -> Result<bool, Error> {
        let update_dir = options.update_dir;
        let initial = match read_transaction(update_dir) {
            Journal::Found(initial) => *initial,
            other => {
                let damaged = matches!(other, Journal::Corrupt(_));
                let old = options
                    .installed
                    .and_then(|installed| old_backup(installed).ok().flatten());
                if options.expected_id.is_some() || damaged || old.is_some() {
                    return Err(refusal(update_dir, damaged, old.as_deref()));
                }
                return Ok(false);
            }
        };
        let id = initial.id.as_str();
        if options.expected_id.is_some_and(|expected| expected != id) {
            return Err(failure());
        }
        if !initial.crosses_memory_upgrade() {
            return Ok(false);
        }
        if initial.to.version != options.version
            || Some(initial.paths.installed.as_str()) != options.installed
        {
            return Err(failure());
        }
        initial
            .validate_layout(options.state_dir)
            .map_err(Error::Update)?;
        if matches!(initial.phase, Phase::Healthy | Phase::Done) {
            return Ok(false);
        }
        let watchdog = initial.watchdog.clone().ok_or_else(failure)?;
        let current = || -> Result<Transaction, Error> {
            let current = read_transaction(update_dir).found().ok_or_else(failure)?;
            if current.id != id
                || current.to.version != options.version
                || current.from.version != initial.from.version
                || Some(current.paths.installed.as_str()) != options.installed
                || current.watchdog.as_ref() != Some(&watchdog)
                || rollback_request_file(update_dir, id).exists()
            {
                return Err(failure());
            }
            current
                .validate_layout(options.state_dir)
                .map_err(Error::Update)?;
            Ok(current)
        };
        let deadline = Instant::now() + LIMIT;
        let pause = || async {
            if Instant::now() >= deadline {
                return Err(failure());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        };
        let watchdog_alive = || async {
            match process_identity::probe(options.runner, watchdog.pid).await {
                Probe::Unknown => Err(failure()),
                Probe::Gone => Ok(false),
                Probe::Alive(start) => Ok(start == watchdog.start),
            }
        };
        // The process may start before the watchdog records its pid.
        while matches!(current()?.phase, Phase::SwapIntent | Phase::Swapped)
            && watchdog_alive().await?
        {
            pause().await?;
        }
        let transaction = current()?;
        if transaction.phase != Phase::SwapIntent && !transaction.phase.after_swap() {
            return Err(failure());
        }
        let confirmed = settled(update_dir, id) == Settled::Healthy;
        if !confirmed && watchdog_alive().await? {
            let pid = std::process::id();
            let start = process_identity::start_time(options.runner, pid).await;
            let own = transaction
                .new_app
                .as_ref()
                .is_some_and(|app| app.pid == pid && Some(&app.start) == start.as_ref());
            if transaction.phase != Phase::Launched || !own {
                return Err(failure());
            }
        }
        if !(options.runtime_ready)(transaction.paths.installed.clone()).await
            || inspect_sides(&current()?) != Sides::Swapped
        {
            return Err(failure());
        }
        // A relaunch for a change of port keeps the marker of the first process.
        if !confirmed {
            if transaction.phase == Phase::SwapIntent {
                advance(update_dir, id, Phase::Swapped, Patch::default())?;
            }
            let marker = Healthy {
                id: id.to_owned(),
                version: options.version.to_owned(),
                at: journal::now_iso(),
            };
            journal::write_json_durable(&healthy_file(update_dir, id), &marker.to_js())?;
        }
        // Had the watchdog already taken its last decision, the marker alone is not enough.
        while watchdog_alive().await? {
            pause().await?;
        }
        if inspect_sides(&current()?) != Sides::Swapped
            || settled(update_dir, id) != Settled::Healthy
        {
            return Err(failure());
        }
        Ok(true)
    }
}
