//! The recovery, at the start of any version, of an update that was cut.
//!
//! It only removes what a valid journal points at, `<bundle>.incoming-<transaction>`, and only when
//! the versions of both paths say on which side each one was left. Anything else is ambiguous:
//! nothing is removed and no health is declared.
//!
//! Some cases differ from 1.0.3, which keeps them for ever and prepares no further update: a
//! transaction whose exchange never began, found by another version than the one that staged it;
//! one left in `swap_intent` or `ambiguous` that holds nothing but a download, with both bundles as
//! they were before the exchange or the app replaced by hand and the download still beside it; and
//! one left in `ambiguous` whose bundles tell that the exchange was made, or made and undone.

use std::fs;
use std::io;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use super::contract::{Healthy, Identity, Phase, Started, Transaction};
use super::journal::{
    self, Journal, Patch, Recorded, Sides, SwapLock, acquire_swap_lock, add_to_blacklist,
    advance_phase, bundle_version, clear_transaction_files, fsync_path, has_incoming_remnants,
    healthy_file, inspect_sides, read_json, read_transaction, remove_durable, started_file,
};
use super::watchdog::start_time_of;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    None,
    Cleaned,
    CleanupPending,
    Monitor,
    MonitorWithoutWatchdog,
    WaitingWatchdog,
    RolledBackCleaned,
    RolledBackPendingWatchdog,
    Ambiguous,
}

impl Recovery {
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Cleaned => "cleaned",
            Self::CleanupPending => "cleanup_pending",
            Self::Monitor => "monitor",
            Self::MonitorWithoutWatchdog => "monitor_without_watchdog",
            Self::WaitingWatchdog => "waiting_watchdog",
            Self::RolledBackCleaned => "rolled_back_cleaned",
            Self::RolledBackPendingWatchdog => "rolled_back_pending_watchdog",
            Self::Ambiguous => "ambiguous",
        }
    }
}

pub struct RecoveryDeps<'a> {
    pub state_dir: &'a str,
    /// `<state_dir>/update`.
    pub update_dir: &'a Path,
    /// The installed bundle of this app.
    pub installed: &'a str,
    /// Of the app that runs now.
    pub version: &'a str,
    /// Removes a tree.
    pub remove_tree: &'a dyn Fn(&Path) -> io::Result<()>,
    /// Of this app, for the start marker after a rollback.
    pub pid: u32,
    pub alive: &'a dyn Fn(&Identity) -> bool,
    /// Proven not to exist: a process that could not be inspected is not gone.
    pub gone: &'a dyn Fn(&Identity) -> bool,
    /// Proven that no `agenthub-swap` runs.
    pub no_swap: &'a dyn Fn() -> bool,
    /// How long a watchdog that was just cancelled is given to end.
    pub patience: Duration,
    /// How long an exchange in course is given to end.
    pub exchange: Duration,
    pub log: &'a dyn Fn(&str),
}

/// Whether this is a name that only refers to a transaction.
fn is_loose_marker(name: &str) -> bool {
    let id = |id: &str| {
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    let marked = [
        "started-",
        "healthy-",
        "watchdog-ready-",
        "rollback-request-",
        "rollback-ready-",
    ]
    .iter()
    .filter_map(|prefix| name.strip_prefix(prefix)?.strip_suffix(".json"))
    .any(id);
    marked || name.strip_prefix("watchdog-").is_some_and(id)
}

fn remove_tree_durable(deps: &RecoveryDeps<'_>, path: &str) -> io::Result<()> {
    let path = Path::new(path);
    (deps.remove_tree)(path)?;
    if path.exists() {
        let path = path.display();
        return Err(io::Error::other(format!("no se pudo borrar {path}")));
    }
    fsync_path(journal::parent(path))
}

struct Pending<'a> {
    deps: &'a RecoveryDeps<'a>,
    transaction: &'a Transaction,
}

impl Pending<'_> {
    fn ambiguous(&self, reason: &str) -> Recovery {
        let (id, phase) = (&self.transaction.id, self.transaction.phase.name());
        (self.deps.log)(&format!(
            "[updater] transacción {id} ({phase}) ambigua: {reason}; no se borró nada"
        ));
        Recovery::Ambiguous
    }

    fn advance(&self, phase: Phase) -> Result<(), String> {
        advance_phase(
            self.deps.update_dir,
            &self.transaction.id,
            phase,
            Patch::default(),
        )
        .map(drop)
    }

    fn clear(&self) -> io::Result<()> {
        clear_transaction_files(self.deps.update_dir, &self.transaction.id)
    }

    /// Removes the backup the journal points at and, once that is durable, closes the transaction.
    fn finish(&self) -> Result<bool, String> {
        let incoming = &self.transaction.paths.incoming;
        if let Err(error) = remove_tree_durable(self.deps, incoming) {
            (self.deps.log)(&format!(
                "[updater] no se pudo borrar el respaldo {incoming}: {error}; se conserva la transacción"
            ));
            return Ok(false);
        }
        self.clear().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// The app was replaced without the updater: what runs is what is installed and no watchdog
    /// is left. A phase past `staged` without a recorded watchdog cannot be checked.
    fn replaced_outside(&self) -> bool {
        let installed = Path::new(&self.transaction.paths.installed);
        bundle_version(installed).as_deref() == Some(self.deps.version)
            && match &self.transaction.watchdog {
                Some(watchdog) => (self.deps.gone)(watchdog),
                None => self.transaction.phase == Phase::Staged,
            }
    }

    fn watchdog_gone(&self) -> bool {
        let watchdog = self.transaction.watchdog.as_ref();
        watchdog.is_some_and(|watchdog| (self.deps.gone)(watchdog))
    }

    /// Keeps an exchange from starting for as long as the lock is held. The watchdog holds it from
    /// its last look at the journal until the outcome is recorded, and ends an app opened meanwhile.
    fn exclude_exchange(&self) -> Result<Option<SwapLock>, String> {
        let pid = self.deps.pid;
        let start = start_time_of(pid).unwrap_or_default();
        let owner = Identity { pid, start };
        let limit = Instant::now() + self.deps.exchange;
        loop {
            let lock = acquire_swap_lock(self.deps.update_dir, &owner);
            let lock = lock.map_err(|error| error.to_string())?;
            if lock.is_some() || Instant::now() >= limit {
                return Ok(lock);
            }
            sleep(Duration::from_millis(50));
        }
    }

    /// The app of before the exchange was opened again while its watchdog lives.
    fn cancel(&self) -> Result<Recovery, String> {
        let lock = self.exclude_exchange()?;
        if lock.is_none() && cfg!(target_os = "macos") {
            return Ok(self.ambiguous("hay un intercambio en curso que no termina"));
        }
        let now = read_transaction(self.deps.update_dir).found();
        let phase = now
            .filter(|now| now.id == self.transaction.id)
            .map(|now| now.phase);
        if phase != Some(Phase::SwapIntent) || inspect_sides(self.transaction) != Sides::NotSwapped
        {
            drop(lock);
            // A watchdog that could not exchange them leaves it without an outcome and ends.
            if phase == Some(Phase::Ambiguous) {
                self.watchdog_ends();
            }
            return recover_transaction(self.deps);
        }
        self.advance(Phase::Ambiguous)?;
        drop(lock);
        let cancelled =
            "la versión anterior volvió a abrirse después de swap_intent; el vigía fue cancelado";
        if self.watchdog_ends() {
            self.stuck(cancelled)
        } else {
            Ok(self.ambiguous(cancelled))
        }
    }

    /// A watchdog that finds its transaction cancelled ends by itself.
    fn watchdog_ends(&self) -> bool {
        let limit = Instant::now() + self.deps.patience;
        while !self.watchdog_gone() {
            if Instant::now() >= limit {
                return false;
            }
            sleep(Duration::from_millis(100));
        }
        true
    }

    /// What may still move the bundles. The watchdog is asked for first, because it starts the
    /// exchange; what the bundles hold is only true once neither is left.
    fn moving(&self) -> Option<&'static str> {
        if !self.watchdog_gone() {
            return Some("no se puede dar por terminado al vigía");
        }
        (!(self.deps.no_swap)()).then_some("no se puede descartar que haya un intercambio en curso")
    }

    /// Whether `installed` is in its place and what is beside it is `beside`, or what a removal that
    /// was cut left of it.
    fn leaves(&self, installed: &str, beside: &str) -> bool {
        let paths = &self.transaction.paths;
        bundle_version(Path::new(&paths.installed)).as_deref() == Some(installed)
            && bundle_version(Path::new(&paths.incoming)).is_none_or(|found| found == beside)
    }

    fn new_version_opened(&self) -> bool {
        let (update, transaction) = (self.deps.update_dir, self.transaction);
        let started = started_file(update, &transaction.id);
        let started_old = read_json(&started)
            .ok()
            .and_then(|raw| Started::parse(&raw))
            .is_some_and(|marker| marker.version == transaction.from.version);
        transaction.new_app.is_some()
            || healthy_file(update, &transaction.id).exists()
            || (started.exists() && !started_old)
    }

    /// What keeps a stuck transaction from being discarded: only one that left both bundles as they
    /// were, with nothing of it still running and the new version never opened, is a download.
    fn still_needed(&self) -> Option<&'static str> {
        if let Some(moving) = self.moving() {
            return Some(moving);
        }
        let (from, to) = (&self.transaction.from.version, &self.transaction.to.version);
        if !self.leaves(from, to) {
            return Some("las dos rutas no tienen las versiones de antes del intercambio");
        }
        // Only the new version migrates data.
        self.new_version_opened()
            .then_some("la versión nueva llegó a abrirse y pudo empezar una migración de datos")
    }

    /// The same for one found by another version, installed by hand: what is beside the bundle has
    /// to be the download and never the backup of an exchange.
    fn still_needed_after_replacement(&self) -> Option<&'static str> {
        let transaction = self.transaction;
        if let Some(moving) = self.moving() {
            return Some(moving);
        }
        let installed = Path::new(&transaction.paths.installed);
        if bundle_version(installed).as_deref() != Some(self.deps.version) {
            return Some("la app instalada no es la que corre");
        }
        let incoming = Path::new(&transaction.paths.incoming);
        // Nothing beside the bundle leaves nothing to remove; any other failure to look keeps it.
        if incoming
            .symlink_metadata()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            return None;
        }
        match bundle_version(incoming) {
            None => Some("no se puede leer la versión de lo que está junto al bundle"),
            Some(version) if version != transaction.to.version => {
                Some("lo que está junto al bundle no es la descarga")
            }
            Some(_) => None,
        }
    }

    fn stuck(&self, reason: &str) -> Result<Recovery, String> {
        let id = &self.transaction.id;
        let replaced = self.deps.version != self.transaction.from.version;
        let missing = if replaced {
            self.still_needed_after_replacement()
        } else {
            self.still_needed()
        };
        if let Some(missing) = missing {
            (self.deps.log)(&format!(
                "[updater] no se descarta la transacción {id}: {missing}"
            ));
            return Ok(self.ambiguous(reason));
        }
        let found = if replaced {
            "la app se reemplazó sin el actualizador"
        } else {
            "el intercambio no llegó a hacerse"
        };
        (self.deps.log)(&format!(
            "[updater] transacción {id}: {found}; se descarta la descarga"
        ));
        self.cleaned_or_ambiguous()
    }

    /// Left without an outcome by who could not tell it then. With nothing of it still running both
    /// bundles do: the new version goes on with its confirmation, or the rollback is finished.
    fn unresolved(&self) -> Result<Recovery, String> {
        let transaction = self.transaction;
        let (running, id) = (self.deps.version, &transaction.id);
        if self.moving().is_some() {
            return self.stuck("el rollback no se completó");
        }
        let sides = inspect_sides(transaction);
        let exchanged = sides == Sides::Swapped && running == transaction.to.version;
        let undone = sides == Sides::NotSwapped
            && running == transaction.from.version
            && self.new_version_opened();
        if !(exchanged || undone) {
            return self.stuck("el rollback no se completó");
        }
        journal::reopen_exchanged(self.deps.update_dir, id)?;
        if undone {
            return self.finish_rollback();
        }
        (self.deps.log)(&format!(
            "[updater] transacción {id}: el intercambio llegó a hacerse; v{running} sigue su confirmación"
        ));
        Ok(Recovery::MonitorWithoutWatchdog)
    }

    fn cleaned_or_ambiguous(&self) -> Result<Recovery, String> {
        Ok(if self.finish()? {
            Recovery::Cleaned
        } else {
            self.ambiguous("el respaldo no se pudo borrar de forma durable")
        })
    }

    fn complete_cleanup(&self) -> Recovery {
        match self.clear() {
            Ok(()) => Recovery::Cleaned,
            Err(error) => {
                let id = &self.transaction.id;
                (self.deps.log)(&format!(
                    "[updater] no se pudo cerrar la transacción {id}: {error}"
                ));
                Recovery::CleanupPending
            }
        }
    }

    /// Closes a rollback already done: the failed version is blacklisted, the restored app leaves
    /// the start marker that the watchdog waits for and the failed backup is removed. The journal is
    /// closed only when the watchdog is gone.
    fn finish_rollback(&self) -> Result<Recovery, String> {
        let (deps, transaction) = (self.deps, self.transaction);
        let version = &transaction.to.version;
        let recorded = add_to_blacklist(
            deps.update_dir,
            version,
            &transaction.to.digest,
            &transaction.id,
        )
        .map_err(|error| error.to_string())?;
        // With the entry in a sidecar the journal is kept: that file is the only record.
        if recorded == Recorded::Sidecar {
            (deps.log)(&format!(
                "[updater] v{version} quedó registrada en un archivo aparte porque state.json no es legible; se conserva la transacción"
            ));
        }
        if let Some(start) = start_time_of(deps.pid) {
            let marker = Started {
                id: transaction.id.clone(),
                version: deps.version.to_owned(),
                app: Identity {
                    pid: deps.pid,
                    start,
                },
            };
            let file = started_file(deps.update_dir, &transaction.id);
            journal::write_json_durable(&file, &marker.to_js())
                .map_err(|error| error.to_string())?;
        }
        if transaction.phase != Phase::RolledBack {
            self.advance(Phase::RolledBack)?;
        }
        if let Err(error) = remove_tree_durable(deps, &transaction.paths.incoming) {
            (deps.log)(&format!(
                "[updater] no se pudo borrar el respaldo fallido: {error}; se conserva la transacción"
            ));
            return Ok(Recovery::Ambiguous);
        }
        if recorded == Recorded::Sidecar {
            return Ok(Recovery::Ambiguous);
        }
        (deps.log)(&format!(
            "[updater] v{version} quedó en lista negra tras el rollback ({})",
            transaction.id
        ));
        if transaction
            .watchdog
            .as_ref()
            .is_some_and(|watchdog| (deps.alive)(watchdog))
        {
            return Ok(Recovery::RolledBackPendingWatchdog);
        }
        self.clear().map_err(|error| error.to_string())?;
        Ok(Recovery::RolledBackCleaned)
    }

    fn recover(&self) -> Result<Recovery, String> {
        let (deps, transaction) = (self.deps, self.transaction);
        let running = deps.version;
        let (from, to) = (&transaction.from.version, &transaction.to.version);
        let installed = Path::new(&transaction.paths.installed);
        let incoming = Path::new(&transaction.paths.incoming);
        let watchdog_alive = || {
            transaction
                .watchdog
                .as_ref()
                .is_some_and(|watchdog| (deps.alive)(watchdog))
        };
        let watched = |alive: bool| {
            if alive {
                Recovery::Monitor
            } else {
                Recovery::MonitorWithoutWatchdog
            }
        };
        Ok(match transaction.phase {
            // The exchange never began: what is beside the bundle is a prepared download.
            Phase::Staged | Phase::WatchdogReady => {
                if running != from && self.replaced_outside() {
                    let id = &transaction.id;
                    (deps.log)(&format!(
                        "[updater] v{running} no es la que preparó el stage de v{to} y no queda vigía; se descarta la transacción {id}"
                    ));
                    self.cleaned_or_ambiguous()?
                } else if running != from {
                    self.ambiguous("la app que corre no es la que preparó el stage")
                } else if bundle_version(installed).as_ref() != Some(from) {
                    self.ambiguous("el bundle instalado no es la versión anterior")
                } else {
                    self.cleaned_or_ambiguous()?
                }
            }
            Phase::SwapIntent => match inspect_sides(transaction) {
                Sides::NotSwapped if running == from => {
                    if transaction.watchdog.is_none() {
                        self.cleaned_or_ambiguous()?
                    } else if watchdog_alive() {
                        self.cancel()?
                    } else {
                        self.stuck("el vigía terminó después de swap_intent; se conserva el stage")?
                    }
                }
                // Exchanged and cut before recording it: the phase catches up.
                Sides::Swapped if running == to => {
                    self.advance(Phase::Swapped)?;
                    watched(watchdog_alive())
                }
                _ => self.stuck(
                    "las versiones de las dos rutas no permiten saber cómo quedó el intercambio",
                )?,
            },
            Phase::Swapped | Phase::Launched | Phase::Admitting | Phase::Admitted => {
                if running == to && inspect_sides(transaction) == Sides::Swapped {
                    watched(watchdog_alive())
                } else if running == from && inspect_sides(transaction) == Sides::NotSwapped {
                    // The watchdog gave the old version back and was cut before recording it.
                    self.finish_rollback()?
                } else if watchdog_alive() {
                    Recovery::WaitingWatchdog
                } else {
                    self.ambiguous(
                        "la versión que corre no es ninguna de las dos o el intercambio quedó a medias",
                    )
                }
            }
            Phase::Healthy => {
                if running != to || bundle_version(installed).as_ref() != Some(to) {
                    return Ok(self.ambiguous("la app que corre no es la confirmada"));
                }
                let marker = read_json(&healthy_file(deps.update_dir, &transaction.id))
                    .ok()
                    .and_then(|raw| Healthy::parse(&raw));
                let proven = marker
                    .is_some_and(|marker| marker.id == transaction.id && marker.version == *to);
                if inspect_sides(transaction) == Sides::Swapped
                    || (proven && incoming.exists() && self.leaves(to, from))
                {
                    let backup = &transaction.paths.incoming;
                    if let Err(error) = remove_tree_durable(deps, backup) {
                        (deps.log)(&format!(
                            "[updater] no se pudo borrar el respaldo {backup}: {error}; se conserva la transacción"
                        ));
                        return Ok(Recovery::Ambiguous);
                    }
                } else if incoming.exists() || !proven {
                    return Ok(self.ambiguous("falta el respaldo sin evidencia durable de salud"));
                }
                self.advance(Phase::Done)?;
                self.complete_cleanup()
            }
            Phase::Done => {
                if running != to || bundle_version(installed).as_ref() != Some(to) {
                    self.ambiguous("la app que corre no es la confirmada")
                } else if !self.leaves(to, from) {
                    self.ambiguous("la fase done conserva un respaldo inesperado")
                } else if incoming.exists() {
                    self.cleaned_or_ambiguous()?
                } else {
                    self.complete_cleanup()
                }
            }
            Phase::RolledBack => {
                if running != from || !self.leaves(from, to) {
                    self.ambiguous("la app que corre no es la versión restaurada")
                } else {
                    self.finish_rollback()?
                }
            }
            Phase::Ambiguous => self.unresolved()?,
        })
    }
}

pub fn recover_transaction(deps: &RecoveryDeps<'_>) -> Result<Recovery, String> {
    let log = deps.log;
    let transaction = match read_transaction(deps.update_dir) {
        Journal::Corrupt(reason) => {
            log(&format!(
                "[updater] el journal de actualización es ilegible ({reason}); se conserva todo y no se declara salud"
            ));
            return Ok(Recovery::Ambiguous);
        }
        Journal::Missing => {
            if has_incoming_remnants(deps.installed) {
                log(
                    "[updater] hay restos .incoming-* sin journal; pueden ser el único respaldo de la versión anterior: no se borró nada",
                );
                return Ok(Recovery::Ambiguous);
            }
            // Without a transaction nor remnants, loose markers refer to nothing.
            let loose = fs::read_dir(deps.update_dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|entry| is_loose_marker(&entry.file_name().to_string_lossy()));
            for entry in loose {
                if remove_durable(&entry.path()).is_err() {
                    break;
                }
            }
            return Ok(Recovery::None);
        }
        Journal::Found(transaction) => *transaction,
    };
    let pending = Pending {
        deps,
        transaction: &transaction,
    };
    if let Err(error) = transaction.validate_layout(deps.state_dir) {
        return Ok(pending.ambiguous(&format!("rutas inesperadas ({error})")));
    }
    if transaction.paths.installed != deps.installed {
        return Ok(pending.ambiguous("el bundle instalado no coincide con el del journal"));
    }
    pending.recover()
}
