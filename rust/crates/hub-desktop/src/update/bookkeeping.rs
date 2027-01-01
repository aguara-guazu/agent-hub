//! What the app does about the updater when it starts: the recovery of an interrupted
//! transaction, the health of a version just installed and the way back that its watchdog asks
//! for.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};

use crate::hub_stop::{self, Quitting};
#[cfg(unix)]
use crate::process_identity::{self, Identity as Probe};
use crate::session::{Call, Method};
use crate::stop_intent::{self, StopIntent};
use crate::update::apply::Application;
#[cfg(unix)]
use crate::update::contract::Identity;
use crate::update::contract::{Phase, Transaction};
use crate::update::health::{
    HEALTH_DEADLINE, HEALTH_PROBE_TIMEOUT, HEALTH_STABLE, StableHealth, when_stably_healthy,
};
#[cfg(unix)]
use crate::update::health::{HealthDeps, confirm_when_healthy};
use crate::update::journal::{self, Journal, Patch, advance_phase, read_transaction};
use crate::update::lease::DRAIN_SECRET_HEADER;
use crate::update::probe::{memory_credential_path, probe_memory_mcp};
#[cfg(unix)]
use crate::update::recovery::{Recovery, RecoveryDeps, recover_transaction};
use crate::update::report::{UpdatePhase, UpdateReason, UpdateReport};
use crate::update::store::StoredIntent;
#[cfg(unix)]
use crate::update::trust::parse_trust_set;
#[cfg(unix)]
use crate::update::updater::real_bundle_of;
#[cfg(unix)]
use crate::update::watchdog::{self, Settled, settled};
use crate::{Error, lock};

/// More than what a watchdog takes to identify the app that it opened.
#[cfg(unix)]
const RECORD_LIMIT: Duration = Duration::from_secs(10);
/// A watchdog looks at its transaction every half second.
#[cfg(unix)]
const WATCHDOG_LEAVES: Duration = Duration::from_secs(5);
/// More than what a watchdog takes to exchange the bundles and end the app opened meanwhile.
#[cfg(unix)]
const EXCHANGE_ENDS: Duration = Duration::from_secs(30);

/// The windows of the observations of health.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Between two probes.
    pub poll: Duration,
    /// How long health has to hold to record what an ordinary start records.
    pub stable: Duration,
    /// The longer window before the version is announced to other hubs.
    pub announce: Duration,
    /// After this long an observation is given up.
    pub give_up: Duration,
    /// Between two looks for a rollback asked by the watchdog.
    pub observe: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2),
            stable: HEALTH_STABLE,
            announce: HEALTH_DEADLINE,
            give_up: Duration::from_secs(5 * 60),
            observe: Duration::from_secs(2),
        }
    }
}

/// What the observation of the transaction of this start keeps.
#[derive(Default)]
pub(crate) struct Observed {
    /// The transaction whose rollback may be asked.
    active: Option<Transaction>,
    /// The one that the core of this start has to admit.
    startup: Option<String>,
    observer: Option<tokio::task::JoinHandle<()>>,
    leaving: bool,
    #[cfg(unix)]
    cleaning: bool,
    /// `state.json` could be read and written: without that nothing is declared healthy.
    state_ok: bool,
    /// The version just installed has to be the one `runtime/current` points at.
    expect_runtime: bool,
    stop_intent_recovered: bool,
    /// The transaction of a stop that the core keeps applied for a version that does not run,
    /// when no intent tells it.
    undone: Option<String>,
    ending: bool,
    corrupt_intent_shown: bool,
}

impl Application {
    #[cfg(unix)]
    fn bundle(&self) -> Option<String> {
        real_bundle_of(&self.setup.executable)
    }

    /// A close of the app that was cut while it waited for its stop leaves an intent of `quit`.
    /// The app runs again, so that stop is cancelled; the intent of an update that was applied
    /// still owns the admission.
    pub async fn reconcile_inherited_intent(
        &self,
        intent: Option<&StopIntent>,
        quitting: &dyn Quitting,
    ) -> Result<(), Error> {
        let setup = &self.setup;
        let store = setup.store.as_ref();
        let Some(intent) = intent.filter(|intent| {
            stop_intent::Store::read(store)
                .is_some_and(|stored| stored.source_id == intent.source_id)
        }) else {
            return Ok(());
        };
        if intent.reason == hub_stop::Reason::Update {
            let waiting = intent
                .cooldown_until
                .as_deref()
                .is_some_and(|until| !until.is_empty());
            if intent.opens_core(&setup.version) || waiting {
                return Ok(());
            }
            let known = setup.stops.status(intent.stop_id.as_deref()).await;
            let cancelled = known.view.as_ref().is_some_and(|view| {
                view.source_id == intent.source_id && view.state.name() == "cancelled"
            });
            if known.status == Some(404) || matches!(known.body, hub_stop::Body::Null) || cancelled
            {
                stop_intent::clear_if_same(store, intent).map_err(Error::Update)?;
            }
            return Ok(());
        }
        // Only the intent of that close is removed: a new one may have stored its own.
        let own = ReconciledQuit {
            application: self,
            quitting,
            intent,
        };
        hub_stop::reconcile_quit_stop(
            &setup.stops,
            &own,
            &intent.source_id,
            intent.stop_id.as_deref(),
        )
        .await
        .map_err(Error::Update)?;
        Ok(())
    }

    /// The intent of the stop, rebuilt once from the active stop of the core when it is missing or
    /// damaged: a core is never opened without the admission of its transaction.
    async fn recover_stop_intent(&self) -> Option<StopIntent> {
        let setup = &self.setup;
        let corrupt = match setup.store.read_stop_intent() {
            StoredIntent::Found(intent) => return Some(intent),
            StoredIntent::Corrupt => true,
            StoredIntent::Missing => false,
        };
        let show = {
            let mut observed = lock(&self.observed);
            let show = corrupt && !observed.corrupt_intent_shown;
            observed.corrupt_intent_shown |= corrupt;
            show
        };
        if show {
            self.log(
                "[updater] stop-intent.json dañado: se intenta reconstruir desde la parada activa del Hub",
            );
            self.set_report(UpdateReport {
                phase: UpdatePhase::Postponed,
                reasons: Some(vec![UpdateReason {
                    code: "stop_intent_corrupt".to_owned(),
                    count: None,
                }]),
                ..UpdateReport::default()
            });
        }
        if lock(&self.observed).stop_intent_recovered {
            return None;
        }
        let known = setup.stops.status(None).await;
        if known.status.is_none_or(|status| status >= 500) {
            return None;
        }
        {
            let mut observed = lock(&self.observed);
            observed.stop_intent_recovered = true;
            observed.undone = known.view.as_ref().and_then(|view| {
                let applied = view.reason == hub_stop::Reason::Update
                    && view.state == hub_stop::StopState::Applied
                    && view.target_version.as_deref() != Some(setup.version.as_str());
                view.transaction_id.clone().filter(|_| applied)
            });
        }
        let rebuilt = stop_intent::from_active_stop(known.view.as_ref(), &setup.version)?;
        if let Err(error) = setup.store.write_stop_intent(&rebuilt) {
            self.log(&format!("[updater] no se pudo guardar la parada: {error}"));
            return None;
        }
        self.log("[updater] intención de parada reconstruida desde el Hub");
        Some(rebuilt)
    }

    /// Announces the version that runs to the hubs that share projects; the core drops repeats.
    pub async fn announce_version(&self) {
        let setup = &self.setup;
        let sent = setup
            .calls
            .call(Call {
                path: "/api/internal/update-hint/announce".to_owned(),
                method: Method::POST,
                headers: vec![
                    (DRAIN_SECRET_HEADER, setup.drain_secret.expose().to_owned()),
                    ("Content-Type", "application/json".to_owned()),
                ],
                body: Some(json!({ "version": setup.version }).to_string()),
            })
            .await;
        match sent {
            Ok(answered) if answered.ok() => {}
            Ok(answered) => self.log(&format!(
                "[updater] el anuncio de versión no se aceptó (HTTP {})",
                answered.status
            )),
            Err(error) => self.log(&format!("[updater] el anuncio de versión falló: {error}")),
        }
    }

    /// `runtime/current` resolves to the copy of this version.
    pub fn runtime_current_matches(&self) -> bool {
        let runtime = Path::new(&self.setup.state_dir).join("runtime");
        let current = std::fs::canonicalize(runtime.join("current"));
        let own = std::fs::canonicalize(runtime.join("versions").join(&self.setup.version));
        matches!((current, own), (Ok(current), Ok(own)) if current == own)
    }

    #[cfg(unix)]
    async fn recover(&self) -> Result<Recovery, String> {
        let setup = &self.setup;
        let Some(installed) = self.bundle() else {
            return Ok(Recovery::None);
        };
        let (state_dir, update_dir) = (setup.state_dir.clone(), setup.store.dir.clone());
        let (version, log) = (setup.version.clone(), setup.log.clone());
        tokio::task::spawn_blocking(move || {
            recover_transaction(&RecoveryDeps {
                state_dir: &state_dir,
                update_dir: &update_dir,
                installed: &installed,
                version: &version,
                remove_tree: &journal::remove,
                pid: std::process::id(),
                alive: &watchdog::same_process,
                gone: &watchdog::proven_gone,
                no_swap: &watchdog::no_swap_running,
                patience: WATCHDOG_LEAVES,
                exchange: EXCHANGE_ENDS,
                log: &|line| log(line),
            })
        })
        .await
        .map_err(|error| error.to_string())?
    }

    fn stop_observing(&self) {
        let mut observed = lock(&self.observed);
        observed.active = None;
        observed.startup = None;
        if let Some(observer) = observed.observer.take() {
            observer.abort();
        }
    }

    /// Looks for the request of rollback of the watchdog, and finishes a cleanup left pending.
    /// `true`: this app is leaving.
    fn observe_rollback(self: &Arc<Self>) -> bool {
        let Some(active) = lock(&self.observed).active.clone() else {
            return false;
        };
        let dir = &self.setup.store.dir;
        let Some(current) = read_transaction(dir)
            .found()
            .filter(|current| current.id == active.id)
        else {
            self.stop_observing();
            return false;
        };
        if !matches!(current.phase, Phase::Admitting | Phase::Admitted) {
            match current.phase {
                Phase::Ambiguous | Phase::RolledBack => self.stop_observing(),
                Phase::Healthy | Phase::Done => self.retry_cleanup(),
                _ => {}
            }
            return false;
        }
        lock(&self.observed).active = Some(current.clone());
        if current.crosses_memory_upgrade() {
            return false;
        }
        let asked = journal::read_json(&journal::rollback_request_file(dir, &current.id))
            .ok()
            .is_some_and(|request| {
                crate::update::contract::string_at(&request, "transaction_id").as_deref()
                    == Some(&current.id)
                    && crate::update::contract::string_at(&request, "version").as_deref()
                        == Some(&current.to.version)
            });
        if !asked {
            return false;
        }
        if !std::mem::replace(&mut lock(&self.observed).leaving, true) {
            let application = self.clone();
            tokio::spawn(async move {
                application.exit_for_rollback(&current).await;
                lock(&application.observed).leaving = false;
            });
        }
        true
    }

    /// Only an exchange of bundles leaves a cleanup.
    #[cfg(not(unix))]
    #[allow(clippy::unused_self)]
    fn retry_cleanup(self: &Arc<Self>) {}

    #[cfg(unix)]
    fn retry_cleanup(self: &Arc<Self>) {
        if std::mem::replace(&mut lock(&self.observed).cleaning, true) {
            return;
        }
        let application = self.clone();
        tokio::spawn(async move {
            match application.recover().await {
                Ok(Recovery::Cleaned) => {
                    application.stop_observing();
                    application.announce_when_stable();
                }
                Ok(_) => {}
                Err(error) => {
                    application.log(&format!("[updater] reintento de limpieza: {error}"));
                }
            }
            lock(&application.observed).cleaning = false;
        });
    }

    /// True when core, daemon, session and the memory are healthy. It also admits the core of a
    /// version just installed, which starts closed.
    async fn healthy(self: &Arc<Self>) -> bool {
        if self.observe_rollback() {
            return false;
        }
        let setup = &self.setup;
        let (state_ok, expect_runtime) = {
            let observed = lock(&self.observed);
            (observed.state_ok, observed.expect_runtime)
        };
        if !state_ok || !setup.core.running() || !setup.shell.session_ready() {
            return false;
        }
        if expect_runtime && !self.runtime_current_matches() {
            return false;
        }
        let asked = setup.calls.call(Call {
            path: "/api/modules".to_owned(),
            method: Method::GET,
            headers: Vec::new(),
            body: None,
        });
        let Ok(Ok(answered)) = tokio::time::timeout(HEALTH_PROBE_TIMEOUT, asked).await else {
            return false;
        };
        let modules: Value = serde_json::from_str(&answered.body).unwrap_or(Value::Null);
        let (Some(agents), Some(mcp)) = (modules["agents"].as_bool(), modules["mcp"].as_bool())
        else {
            return false;
        };
        if !answered.ok() || (agents && !setup.shell.daemon_running()) {
            return false;
        }
        // Without a journal of exchange the new core started closed and the intent of the stop
        // opens it.
        let pending = self.recover_stop_intent().await;
        if let Some(pending) = &pending
            && pending.strategy != Some(stop_intent::Strategy::Dmg)
            && pending.opens_core(&setup.version)
            && let Some(id) = &pending.transaction_id
        {
            if !setup.drain.admit_startup(id).await {
                return false;
            }
            // Read again: another update may have stored its intent while waiting.
            if stop_intent::clear_if_same(setup.store.as_ref(), pending).is_err() {
                return false;
            }
        }
        let startup = lock(&self.observed).startup.clone();
        let admitted = match startup {
            Some(id) => self.admit(&id).await,
            None => self.end_undone(pending.as_ref()).await,
        };
        if !admitted {
            return false;
        }
        !mcp || probe_memory_mcp(
            &setup.base_url,
            &memory_credential_path(Path::new(&setup.state_dir)),
            HEALTH_PROBE_TIMEOUT,
        )
        .await
    }

    /// The stop of an update that went back stays applied, and only the version that it brought
    /// would end it: the core would start closed every time and refuse the next update. The
    /// version that stays ends it, once no exchange is in course.
    async fn end_undone(&self, intent: Option<&StopIntent>) -> bool {
        let setup = &self.setup;
        let settled = match read_transaction(&setup.store.dir) {
            Journal::Missing => true,
            Journal::Found(found) => found.phase == Phase::RolledBack,
            Journal::Corrupt(_) => false,
        };
        let undone = match intent {
            Some(intent) => intent.transaction_id.clone().filter(|_| {
                intent.reason == hub_stop::Reason::Update && !intent.opens_core(&setup.version)
            }),
            None => lock(&self.observed).undone.clone(),
        };
        let Some(id) = undone.filter(|id| settled && !id.is_empty()) else {
            return true;
        };
        // Several observations of the health run at once.
        if std::mem::replace(&mut lock(&self.observed).ending, true) {
            return false;
        }
        let ended = !setup.drain.waits_for(&id).await || self.end_stop_of(&id, intent).await;
        lock(&self.observed).ending = false;
        ended
    }

    async fn end_stop_of(&self, id: &str, intent: Option<&StopIntent>) -> bool {
        if !self.setup.drain.admit_startup(id).await {
            return false;
        }
        self.log(&format!(
            "[updater] la actualización {id} no quedó instalada; se cierra su parada"
        ));
        lock(&self.observed).undone = None;
        intent.is_none_or(|intent| {
            stop_intent::clear_if_same(self.setup.store.as_ref(), intent).is_ok()
        })
    }

    /// Takes the transaction of this start through its admission: `launched`, `admitting`, the
    /// core opened and `admitted`.
    async fn admit(&self, id: &str) -> bool {
        let dir = &self.setup.store.dir;
        let read = || read_transaction(dir).found().filter(|found| found.id == id);
        let advance = |phase| advance_phase(dir, id, phase, Patch::default()).is_ok();
        let Some(mut current) = read() else {
            return false;
        };
        if current.phase == Phase::Launched {
            if !advance(Phase::Admitting) {
                return false;
            }
            let Some(found) = read() else {
                return false;
            };
            current = found;
        }
        if !matches!(current.phase, Phase::Admitting | Phase::Admitted)
            || !self.setup.drain.admit_startup(id).await
            || (current.phase == Phase::Admitting && !advance(Phase::Admitted))
        {
            return false;
        }
        let store = &self.setup.store;
        let own = stop_intent::Store::read(store.as_ref())
            .is_some_and(|intent| intent.transaction_id.as_deref() == Some(id));
        !own || store.clear_stop_intent().is_ok()
    }

    fn observation(self: &Arc<Self>, stable: Duration) -> StableHealth {
        let application = self.clone();
        let mut health = StableHealth::new(move || {
            let application = application.clone();
            Box::pin(async move { application.healthy().await })
        });
        health.poll = self.setup.timing.poll;
        health.stable = stable;
        health.give_up = self.setup.timing.give_up;
        health
    }

    fn announce_when_stable(self: &Arc<Self>) {
        let application = self.clone();
        when_stably_healthy(self.observation(self.setup.timing.announce), move || {
            Box::pin(async move { application.announce_version().await })
        });
    }

    /// A version with keys that stays healthy makes the signature mandatory for good.
    fn require_signature(&self) -> Result<(), Error> {
        let setup = &self.setup;
        if setup.publisher_keys && !setup.store.read()?.require_signature {
            setup.store.require_signature()?;
            self.log("[updater] la firma del publicador pasa a ser obligatoria");
        }
        Ok(())
    }

    /// Drops the copies of the runtime that nothing needs any more.
    #[cfg(unix)]
    fn collect_runtimes(self: &Arc<Self>, startup: bool, keep: Vec<String>) {
        if journal::has_damaged_copy(&self.setup.store.dir) {
            self.log(
                "[updater] hay un journal dañado guardado; no se borran copias de versiones \
                 anteriores",
            );
            return;
        }
        let application = self.clone();
        tokio::spawn(async move {
            let setup = &application.setup;
            let wanted = crate::gateway_runtime::Collect {
                state_dir: Path::new(&setup.state_dir),
                startup,
                keep: &keep,
                runner: setup.runner.as_ref(),
            };
            let collected = if setup.drop_legacy {
                crate::gateway_runtime::collect_without_electron(wanted).await
            } else {
                crate::gateway_runtime::collect(wanted).await
            };
            if let Err(error) = collected {
                application.log(&format!(
                    "[updater] recolección de runtimes omitida: {error}"
                ));
            }
        });
    }

    /// Removes what the Electron app left in the data folder, once this one is known to stay.
    fn drop_legacy_leftovers(self: &Arc<Self>) {
        if !self.setup.drop_legacy {
            return;
        }
        let application = self.clone();
        tokio::task::spawn_blocking(move || {
            let state = Path::new(&application.setup.state_dir);
            match crate::legacy::remove_leftovers(state) {
                Ok(removed) if removed.is_empty() => {}
                Ok(removed) => application.log(&format!(
                    "[updater] restos de 1.0.x eliminados: {}",
                    removed.join(", ")
                )),
                Err(error) => application.log(&format!(
                    "[updater] no se pudieron borrar los restos de 1.0.x: {error}"
                )),
            }
        });
    }

    /// Before the core starts: when what watched the exchange died with a cut, a version whose core
    /// does not open has nobody to take the earlier one back. And an exchange that this version
    /// cancels, because the person opened it again, is only held for a while.
    #[cfg(unix)]
    pub async fn watch_again(&self) {
        let setup = &self.setup;
        let unwatched = |found: &Transaction| {
            let exchanged = found.phase.after_swap()
                || matches!(found.phase, Phase::SwapIntent | Phase::Ambiguous);
            let is_new = exchanged && found.to.version == setup.version;
            let is_old = found.phase == Phase::SwapIntent && found.from.version == setup.version;
            (is_new || is_old) && !found.crosses_memory_upgrade()
        };
        let pending = || {
            read_transaction(&setup.store.dir)
                .found()
                .filter(|found| unwatched(found))
        };
        if pending().is_none() {
            return;
        }
        // Any other outcome, and why, is told by the bookkeeping of this start.
        let is_watched = match self.recover().await {
            Ok(Recovery::Monitor) => true,
            Ok(Recovery::MonitorWithoutWatchdog) => false,
            _ => return,
        };
        let Some(found) = pending() else { return };
        if settled(&setup.store.dir, &found.id) == Settled::Healthy {
            return;
        }
        let done = if !is_watched {
            self.replace_watchdog(&found).await.map(drop)
        } else if found.phase == Phase::Swapped {
            // The watchdog is about to record the app that it opened.
            Ok(())
        } else {
            // An app that opened itself again, with another port, is not the one that was recorded.
            self.record_this_app(&found).await.map(drop)
        };
        if let Err(error) = done {
            self.log(&format!(
                "[updater] no se pudo asegurar el vigía antes de iniciar el core: {error}"
            ));
        }
    }

    /// Records the installed version, recovers an interrupted transaction and arms what confirms
    /// the health of this start.
    pub async fn start_update_bookkeeping(self: &Arc<Self>) {
        let setup = &self.setup;
        // A state that cannot be written forbids declaring healthy a version just installed: the
        // backup and the evidence stay. An unreadable `state.json` is never written over.
        match setup.store.note_installed(&setup.version) {
            Ok(()) => lock(&self.observed).state_ok = true,
            Err(Error::UpdateStateCorrupt) => {
                self.log("[updater] state.json dañado: no se sobrescribe");
            }
            Err(error) => self.log(&format!("[updater] {error}")),
        }
        #[cfg(unix)]
        self.watch_exchange().await;
        // Without an exchange of bundles there is no journal to recover.
        #[cfg(not(unix))]
        self.ordinary_start(false);
    }

    #[cfg(unix)]
    async fn watch_exchange(self: &Arc<Self>) {
        let setup = &self.setup;
        let bundle = self.bundle();
        // With an unreadable journal or leftovers without one it removes nothing.
        let outcome = self.recover().await.unwrap_or_else(|error| {
            self.log(&format!("[updater] recuperación: {error}"));
            Recovery::Ambiguous
        });
        if !matches!(
            outcome,
            Recovery::None
                | Recovery::Cleaned
                | Recovery::Monitor
                | Recovery::MonitorWithoutWatchdog
        ) {
            let name = outcome.name();
            self.log(&format!("[updater] la recuperación terminó en «{name}»"));
        }
        let recovered = read_transaction(&setup.store.dir);
        let missing = matches!(recovered, Journal::Missing);
        let recovered = recovered.found();
        let monitor = matches!(
            outcome,
            Recovery::Monitor | Recovery::MonitorWithoutWatchdog
        );
        let cleanup_pending = outcome == Recovery::CleanupPending
            && recovered.as_ref().is_some_and(|found| {
                matches!(found.phase, Phase::Healthy | Phase::Done)
                    && found.to.version == setup.version
                    && Some(&found.paths.installed) == bundle.as_ref()
            });
        let mut transaction = recovered.filter(|_| monitor || cleanup_pending);
        // With the durable marker of health a new watchdog would end at once: the admission and
        // the window go on with the backup in place.
        if let Some(found) = &transaction
            && !found.crosses_memory_upgrade()
            && outcome == Recovery::MonitorWithoutWatchdog
            && settled(&setup.store.dir, &found.id) != Settled::Healthy
        {
            match self.replace_watchdog(found).await {
                Ok(replaced) => transaction = Some(replaced),
                Err(error) => {
                    self.log(&format!(
                        "[updater] no se pudo reemplazar el vigía: {error}"
                    ));
                    return;
                }
            }
        }
        let Some(transaction) = transaction else {
            self.ordinary_start(
                bundle.is_some()
                    && missing
                    && matches!(outcome, Recovery::None | Recovery::Cleaned),
            );
            return;
        };
        {
            let mut observed = lock(&self.observed);
            observed.active = Some(transaction.clone());
            if !cleanup_pending {
                observed.expect_runtime = true;
                observed.startup = Some(transaction.id.clone());
            }
        }
        let application = self.clone();
        let every = setup.timing.observe;
        let observer = tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                application.observe_rollback();
            }
        });
        lock(&self.observed).observer = Some(observer);
        if cleanup_pending {
            self.observe_rollback();
            return;
        }
        self.confirm(transaction).await;
    }

    /// A start with no transaction to watch.
    fn ordinary_start(self: &Arc<Self>, settled: bool) {
        let timing = self.setup.timing;
        // There are copies of the runtime only where the bundle is exchanged.
        #[cfg(not(unix))]
        let _ = settled;
        #[cfg(unix)]
        if settled {
            let application = self.clone();
            when_stably_healthy(self.observation(timing.stable), move || {
                Box::pin(async move {
                    let dir = &application.setup.store.dir;
                    if matches!(read_transaction(dir), Journal::Missing) {
                        application.collect_runtimes(true, vec![application.setup.version.clone()]);
                    }
                })
            });
        }
        let application = self.clone();
        when_stably_healthy(self.observation(timing.stable), move || {
            Box::pin(async move {
                // A transaction in course can still go back to 1.0.x.
                #[cfg(unix)]
                let pending = !matches!(
                    read_transaction(&application.setup.store.dir),
                    Journal::Missing
                );
                #[cfg(not(unix))]
                let pending = false;
                if !pending {
                    application.drop_legacy_leftovers();
                }
                if let Err(error) = application.require_signature() {
                    application.log(&format!(
                        "[updater] no se pudo fijar la firma obligatoria: {error}"
                    ));
                }
            })
        });
        // A version that did not announce yet does it after a longer stable start.
        self.announce_when_stable();
    }

    #[cfg(unix)]
    async fn confirm(self: &Arc<Self>, transaction: Transaction) {
        let setup = &self.setup;
        let pid = std::process::id();
        let Some(start) = self.start_time(pid).await else {
            self.log(
                "[updater] no se pudo identificar este proceso; no se confirma la actualización",
            );
            return;
        };
        let backup = PathBuf::from(&transaction.paths.incoming);
        let application = self.clone();
        let next_trust = transaction.next_trust.clone();
        let keep = vec![
            transaction.from.version.clone(),
            transaction.to.version.clone(),
        ];
        let on_confirmed = move || -> Result<(), Error> {
            // Everything that has to last goes first: if it fails, nothing is declared healthy.
            if let Some(next) = next_trust {
                let trust = parse_trust_set(&next.to_js(), true, false).ok_or_else(|| {
                    Error::Update(
                        "las claves anunciadas por esta versión no son válidas".to_owned(),
                    )
                })?;
                application.setup.store.adopt_trust(trust)?;
            }
            application.require_signature()?;
            let announcing = application.clone();
            tokio::spawn(async move { announcing.announce_version().await });
            if application.bundle().is_some() {
                application.collect_runtimes(false, keep);
            }
            Ok(())
        };
        let completed = self.clone();
        self.wait_for_the_record(&transaction).await;
        let armed = confirm_when_healthy(HealthDeps {
            update_dir: setup.store.dir.clone(),
            transaction,
            app: Identity { pid, start },
            health: self.observation(setup.timing.stable),
            discard_backup: Box::new(move || {
                Box::pin(async move {
                    // A whole bundle: it does not hold a thread of the runtime.
                    tokio::task::spawn_blocking(move || journal::remove_durable(&backup))
                        .await
                        .map_err(|error| Error::Update(error.to_string()))??;
                    Ok(())
                })
            }),
            on_confirmed: Box::new(on_confirmed),
            // With the healthy mark written nothing goes back to 1.0.x, which would miss its state.
            on_completed: Box::new(move || {
                completed.stop_observing();
                completed.drop_legacy_leftovers();
            }),
            log: setup.log.clone(),
        });
        if let Err(error) = armed {
            self.log(&format!("[updater] arranque: {error}"));
        }
    }

    /// The watchdog records this process a moment after it opens it. The one of 1.0.x takes for a
    /// failed start that the app was admitted before that, and brings the old version back.
    #[cfg(unix)]
    async fn wait_for_the_record(&self, transaction: &Transaction) {
        let Some(watchdog) = &transaction.watchdog else {
            return;
        };
        let setup = &self.setup;
        let limit = tokio::time::Instant::now() + RECORD_LIMIT;
        let waits = || {
            let found = read_transaction(&setup.store.dir).found();
            found.is_some_and(|found| found.id == transaction.id && found.phase == Phase::Swapped)
        };
        while waits() && tokio::time::Instant::now() < limit {
            match process_identity::probe(setup.runner.as_ref(), watchdog.pid).await {
                Probe::Alive(start) if start == watchdog.start => {}
                Probe::Unknown => {}
                Probe::Alive(_) | Probe::Gone => return,
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// The transaction that the core of this start has to admit, from the journal and the stored
    /// intent; it is read at every start of the core. `previous_stop` is the `source_id` of the
    /// intent found when the app started.
    pub fn startup_transaction_id(&self, previous_stop: &str) -> String {
        let setup = &self.setup;
        let journal = read_transaction(&setup.store.dir)
            .found()
            .filter(|found| {
                let exchanged = found.phase == Phase::SwapIntent
                    && journal::inspect_sides(found) == journal::Sides::Swapped;
                let started = matches!(
                    found.phase,
                    Phase::Swapped | Phase::Launched | Phase::Admitting | Phase::Admitted
                );
                (started || exchanged) && found.to.version == setup.version
            })
            .map(|found| found.id)
            .unwrap_or_default();
        let intent = stop_intent::Store::read(setup.store.as_ref()).filter(|intent| {
            !(intent.reason == hub_stop::Reason::Quit && intent.source_id == previous_stop)
        });
        stop_intent::startup_transaction(intent.as_ref(), &journal, &setup.version)
    }

    /// A version under observation is not reported as leaving.
    pub fn leaving(&self) -> bool {
        lock(&self.observed).leaving || self.exiting.load(Ordering::Acquire)
    }
}

/// The close that was cut, as the reconciliation of its stop sees it.
struct ReconciledQuit<'a> {
    application: &'a Application,
    quitting: &'a dyn Quitting,
    intent: &'a StopIntent,
}

impl Quitting for ReconciledQuit<'_> {
    fn active_update(&self) -> Option<Arc<hub_stop::StopRun>> {
        self.quitting.active_update()
    }

    fn start_quit(&self) -> Result<Arc<hub_stop::StopRun>, String> {
        self.quitting.start_quit()
    }

    fn forced(&self) -> bool {
        self.quitting.forced()
    }

    fn core_running(&self) -> bool {
        self.quitting.core_running()
    }

    fn clear_intent(&self) -> Result<(), String> {
        stop_intent::clear_if_same(self.application.setup.store.as_ref(), self.intent).map(drop)
    }
}
