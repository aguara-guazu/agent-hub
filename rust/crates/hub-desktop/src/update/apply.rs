//! From a check of updates to the exit that lets a downloaded one be installed.
//!
//! Every update waits for the coordinated stop. On macOS the app then records the intent of the
//! exchange and leaves: the watchdog exchanges the bundles and launches the next one. Elsewhere
//! the installer runs while the app closes.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_contracts::Secret;

use crate::command::Runner;
use crate::hub_stop::{self, CoreProcess, Input, Limits, Reason, StopRun, StopView};
use crate::session::Core;
use crate::stop_intent::{self, StopIntent, Wanted};
use crate::update::bookkeeping::{Observed, Timing};
use crate::update::contract::{
    Downloaded as Target, Identity, Installed, Paths, Phase, Transaction, TrustAuth, object, text,
};
#[cfg(unix)]
use crate::update::health::HEALTH_DEADLINE;
use crate::update::journal::{self, Journal, Patch, advance_phase, read_transaction};
use crate::update::lease::{DrainClient, DrainLease};
use crate::update::report::{
    UpdatePhase, UpdateReason, UpdateReport, UpdateStopReport, Waiting, postponed_line,
};
use crate::update::silent::{Applied, Updates};
use crate::update::store::Store;
use crate::update::text::{Language, Message};
use crate::update::updater::{
    self, AutoUpdater, Bridges, Downloaded, Prepared, Status, Strategy, revalidate_artifact,
};
#[cfg(unix)]
use crate::update::watchdog::{self, Prepare};
use crate::{BoxFuture, Error, Log, lock, process_identity, stop_intent::cooldown_after};

/// The cap of the daemon when the app leaves for an update: the core is gone, nothing is in course.
const EXIT_DEADLINE: Duration = Duration::from_secs(10);
const CANCEL_WAIT: Duration = Duration::from_secs(10);
const CANCEL_ATTEMPTS: u32 = 5;
const CANCEL_PAUSE: Duration = Duration::from_secs(2);
const ROLLBACK_PAUSE: Duration = Duration::from_secs(1);

/// What the app around the updater does for it.
pub trait Shell: Send + Sync {
    /// A recording in course postpones the update.
    fn recording(&self) -> bool;
    /// The close of the app started.
    fn quitting(&self) -> bool;
    /// Stops the periodic checks and the listener of announced versions.
    fn stop_checks(&self);
    fn stop_daemon(&self) -> BoxFuture<'_, ()>;
    fn daemon_running(&self) -> bool;
    /// Whether the window has a session of the core.
    fn session_ready(&self) -> bool;
    /// Ends the process now, without the close: what follows an update is launched from outside.
    fn exit(&self);
    /// Closes the app in order and then runs the installer.
    fn quit_to_install(&self, update: Downloaded) -> BoxFuture<'_, ()>;
}

pub struct Setup {
    pub state_dir: String,
    /// The executable of the running app.
    pub executable: String,
    pub version: String,
    /// Where the watchdog writes: the log of the core.
    pub log_file: PathBuf,
    pub language: Arc<dyn Fn() -> Language + Send + Sync>,
    pub store: Arc<Store>,
    pub updater: Arc<AutoUpdater>,
    pub stops: Arc<hub_stop::Client>,
    pub limits: Limits,
    pub drain: Arc<DrainClient>,
    pub core: Arc<dyn CoreProcess>,
    pub runner: Arc<dyn Runner>,
    pub shell: Arc<dyn Shell>,
    /// Where the core of this computer listens.
    pub base_url: String,
    /// The calls to the core with the session.
    pub calls: Arc<dyn Core>,
    pub drain_secret: Secret,
    /// Whether the package of the app carries keys of the publisher.
    pub publisher_keys: bool,
    /// Whether a confirmed start removes what 1.0.x left in the data folder.
    pub drop_legacy: bool,
    pub timing: Timing,
    pub log: Log,
}

/// The state of the updater that lives as long as the app.
pub struct Application {
    pub(crate) setup: Setup,
    report: Mutex<UpdateReport>,
    /// The log records a postponement only when its reasons change.
    postponed: Mutex<String>,
    /// The coordinated stop in course, of an update or of the close; one at a time.
    stop: Mutex<Option<Arc<StopRun>>>,
    pub(crate) exiting: AtomicBool,
    pub(crate) observed: Mutex<Observed>,
}

#[cfg(unix)]
fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn update_error(error: impl std::fmt::Display) -> Error {
    Error::Update(error.to_string())
}

fn stop_report(view: &StopView) -> UpdateStopReport {
    let report = hub_stop::report_of(view);
    let count = |value: usize| u64::try_from(value).unwrap_or(u64::MAX);
    UpdateStopReport {
        state: report.state.to_owned(),
        deadline_at: report.deadline_at,
        force_at: report.force_at,
        grace_started_at: report.grace_started_at,
        waiting: Some(Waiting {
            coordinators: count(report.waiting.coordinators),
            leaders_in_turn: count(report.waiting.leaders_in_turn),
            members: count(report.waiting.members),
        }),
        error_code: report.error_code,
        actions: report
            .actions
            .map(|actions| actions.into_iter().map(str::to_owned).collect()),
    }
}

fn stop_reasons(view: &StopView) -> Vec<UpdateReason> {
    hub_stop::reasons_of(view)
        .into_iter()
        .map(|reason| UpdateReason {
            code: reason.code,
            count: reason.count.and_then(|count| i64::try_from(count).ok()),
        })
        .collect()
}

fn reason(code: &str) -> Vec<UpdateReason> {
    vec![UpdateReason {
        code: code.to_owned(),
        count: None,
    }]
}

fn report(phase: UpdatePhase, version: Option<&str>) -> UpdateReport {
    UpdateReport {
        phase,
        version: version.map(str::to_owned),
        ..UpdateReport::default()
    }
}

fn trust_name(trust: TrustAuth) -> Option<String> {
    Some(trust.name().to_owned())
}

impl Application {
    pub fn new(setup: Setup) -> Arc<Self> {
        Arc::new(Self {
            setup,
            report: Mutex::default(),
            postponed: Mutex::default(),
            stop: Mutex::default(),
            exiting: AtomicBool::new(false),
            observed: Mutex::default(),
        })
    }

    pub fn report(&self) -> UpdateReport {
        lock(&self.report).clone()
    }

    /// The trust of a version is kept while the reports are about it.
    pub fn set_report(&self, mut next: UpdateReport) {
        let mut current = lock(&self.report);
        if next.trust.is_none() && next.version == current.version {
            next.trust.clone_from(&current.trust);
        }
        *current = next;
    }

    /// Whether the app is on its way out because of an update or a rollback.
    pub fn exiting(&self) -> bool {
        self.exiting.load(Ordering::Acquire)
    }

    pub fn active_stop(&self) -> Option<Arc<StopRun>> {
        lock(&self.stop).clone()
    }

    pub(crate) fn log(&self, line: &str) {
        (self.setup.log)(line);
    }

    pub(crate) async fn start_time(&self, pid: u32) -> Option<String> {
        process_identity::start_time(self.setup.runner.as_ref(), pid).await
    }

    fn worded(&self, message: &Message) -> String {
        message.text((self.setup.language)())
    }

    pub async fn check(&self) -> Result<Status, Error> {
        let phase = self.report().phase;
        if !matches!(phase, UpdatePhase::Downloading | UpdatePhase::Postponed) {
            self.set_report(report(UpdatePhase::Checking, None));
        }
        let status = match self.setup.updater.check().await {
            Ok(status) => status,
            Err(error) => {
                if matches!(error, Error::UpdateStateCorrupt) {
                    let mut failed = report(UpdatePhase::Failed, None);
                    failed.error = Some(self.worded(&Message::StateCorrupt));
                    self.set_report(failed);
                    self.log("[updater] state.json dañado: no se actualiza ni se sobrescribe");
                }
                return Err(error);
            }
        };
        self.set_report(match &status {
            Status::Disabled => report(UpdatePhase::Disabled, None),
            Status::UpToDate { .. } => report(UpdatePhase::Idle, None),
            Status::Available { version, .. } => report(UpdatePhase::Available, Some(version)),
            Status::Failed { version, error } => UpdateReport {
                error: Some(error.clone()),
                ..report(UpdatePhase::Failed, Some(version))
            },
            Status::Downloaded(update) => UpdateReport {
                trust: trust_name(update.trust),
                ..report(UpdatePhase::Ready, Some(&update.version))
            },
        });
        Ok(status)
    }

    fn postpone(&self, version: &str, reasons: Vec<UpdateReason>) -> Applied {
        let line = postponed_line(&reasons);
        {
            let mut last = lock(&self.postponed);
            if *last != line {
                self.log(&format!("[updater] pospuesta: {line}"));
                *last = line;
            }
        }
        self.set_report(UpdateReport {
            reasons: Some(reasons),
            ..report(UpdatePhase::Postponed, Some(version))
        });
        Applied::Waiting
    }

    fn stored_intent(&self) -> Option<StopIntent> {
        stop_intent::Store::read(self.setup.store.as_ref())
    }

    /// The copy of the runtime of this version: the watchdog and the helper come from there, not
    /// from the bundle that is replaced.
    #[cfg(unix)]
    fn runtime_old(&self, bundle: &str) -> Option<PathBuf> {
        let setup = &self.setup;
        crate::gateway_runtime::runtime_bundle(
            Path::new(&setup.state_dir),
            &setup.version,
            &file_name(bundle),
        )
        .filter(|path| path.exists())
    }

    #[cfg(not(unix))]
    #[allow(clippy::unused_self)]
    fn runtime_old(&self, _: &str) -> Option<PathBuf> {
        None
    }

    pub async fn apply_update(self: &Arc<Self>, update: &mut Downloaded) -> Result<Applied, Error> {
        let setup = &self.setup;
        if setup.shell.quitting() || self.exiting() {
            return Ok(Applied::Waiting);
        }
        if setup.shell.recording() {
            return Ok(self.postpone(&update.version, reason("recording_active")));
        }
        // The installer of Windows closes the programs of the install folder: it waits for them
        // instead of breaking a live connection of a client.
        if update.strategy == Strategy::Nsis {
            let code = match setup.updater.bridges_at_risk().await {
                Bridges::Count(0) => None,
                Bridges::Count(_) => Some("mcp_bridges"),
                Bridges::Unknown => Some("blockers_unknown"),
            };
            if let Some(code) = code {
                self.postpone(&update.version, reason(code));
                return Ok(Applied::Bridges);
            }
        }
        if !setup.store.is_enabled()? {
            return Ok(Applied::Waiting);
        }
        // Each request of stop notifies the leaders again: none before the wait is over.
        let cooling = self
            .stored_intent()
            .is_some_and(|intent| intent.cooldown_until_ms() > journal::now_ms());
        if cooling {
            return Ok(Applied::Waiting);
        }
        let strategy = match update.strategy {
            Strategy::Dmg => {
                return self.apply_dmg(update).await;
            }
            Strategy::Nsis => stop_intent::Strategy::Nsis,
            Strategy::AppImage => stop_intent::Strategy::AppImage,
            Strategy::Notify => return Ok(Applied::Waiting),
        };
        // Without a journal of exchange the id is made here and kept in the intent.
        let kept = self
            .stored_intent()
            .filter(|intent| {
                intent.cooldown_until.is_none()
                    && intent.reason == Reason::Update
                    && intent.strategy == Some(strategy)
                    && intent.target_version.as_deref() == Some(&update.version)
            })
            .and_then(|intent| intent.transaction_id);
        let id = kept.unwrap_or_else(updater::new_transaction_id);
        self.apply_through_stop(update, strategy, &id).await
    }

    /// Everything that takes long happens before the stop, since the gateways wait little: the
    /// verified copy of the bundle, the journal and a watchdog that is ready.
    async fn apply_dmg(self: &Arc<Self>, update: &mut Downloaded) -> Result<Applied, Error> {
        let bundle = updater::real_bundle_of(&self.setup.executable);
        if bundle
            .as_deref()
            .and_then(|bundle| self.runtime_old(bundle))
            .is_none()
        {
            return Ok(self.postpone(&update.version, reason("runtime_unavailable")));
        }
        if let Prepared::Postponed(code) = self.setup.updater.prepare(update).await? {
            return Ok(self.postpone(&update.version, reason(code)));
        }
        if let Some(code) = self.record_staged(update).await {
            return Ok(self.postpone(&update.version, reason(code)));
        }
        let transaction = self.ensure_watchdog_ready(update).await?;
        self.apply_through_stop(update, stop_intent::Strategy::Dmg, &transaction.id)
            .await
    }

    /// Whether there is a transaction that cannot be written over.
    fn in_flight(&self) -> bool {
        match read_transaction(&self.setup.store.dir) {
            Journal::Corrupt(_) => true,
            Journal::Found(found) => found.phase != Phase::Staged,
            Journal::Missing => false,
        }
    }

    /// Records the verified copy in the journal and drops other copies. `Some` is the reason why
    /// the update is postponed.
    pub(crate) async fn record_staged(&self, update: &Downloaded) -> Option<&'static str> {
        let Some(bundle) = updater::real_bundle_of(&self.setup.executable) else {
            return Some("runtime_unavailable");
        };
        let Some(stage) = &update.stage else {
            return Some("runtime_unavailable");
        };
        if update.sha256.is_empty() || update.size == 0 {
            return Some("runtime_unavailable");
        }
        match self.stage(update, &bundle, stage).await {
            Ok(blocked) => blocked,
            Err(error) => {
                self.log(&format!(
                    "[updater] no se pudo registrar la transacción: {error}"
                ));
                Some("runtime_unavailable")
            }
        }
    }

    async fn stage(
        &self,
        update: &Downloaded,
        bundle: &str,
        stage: &updater::Stage,
    ) -> Result<Option<&'static str>, Error> {
        let setup = &self.setup;
        if let Journal::Found(current) = read_transaction(&setup.store.dir)
            && current.id == stage.id
            && matches!(current.phase, Phase::Staged | Phase::WatchdogReady)
        {
            return Ok(None);
        }
        if self.in_flight() {
            self.log("[updater] hay una transacción anterior sin cerrar; no se prepara otra");
            return Ok(Some("transaction_in_flight"));
        }
        let pid = std::process::id();
        let start = self
            .start_time(pid)
            .await
            .ok_or_else(|| update_error("no se pudo identificar este proceso"))?;
        let Some(runtime) = self.runtime_old(bundle) else {
            self.log(
                "[updater] sin copia de runtime de esta versión no se prepara la actualización",
            );
            return Ok(Some("runtime_unavailable"));
        };
        let plist = Path::new(bundle).join("Contents").join("Info.plist");
        setup.store.stage_transaction(&Transaction {
            id: stage.id.clone(),
            phase: Phase::Staged,
            from: Installed {
                version: setup.version.clone(),
                digest: journal::sha256_file(&plist)?,
            },
            to: Target {
                version: update.version.clone(),
                digest: update.sha256.clone(),
                size: update.size,
                auth: update.trust,
            },
            paths: Paths {
                installed: bundle.to_owned(),
                incoming: stage.path.to_string_lossy().into_owned(),
                runtime_old: runtime.to_string_lossy().into_owned(),
            },
            old_app: Identity { pid, start },
            new_app: None,
            watchdog: None,
            // Only a signed version announces keys; they travel in the journal across a restart.
            next_trust: update
                .next_trust
                .clone()
                .filter(|_| update.trust == TrustAuth::PublisherAuthenticated),
            updated_at: journal::now_iso(),
        })?;
        remove_other_copies(bundle, &stage.path);
        Ok(None)
    }

    /// Leaves a watchdog of the previous runtime waiting and records `watchdog_ready`. It does
    /// nothing while the recorded one lives; one that ended is replaced, dropping its identity
    /// first because the new one yields to any other that is recorded.
    pub(crate) async fn ensure_watchdog_ready(
        &self,
        update: &Downloaded,
    ) -> Result<Transaction, Error> {
        let setup = &self.setup;
        let dir = &setup.store.dir;
        let stage = update.stage.as_ref().map(|stage| stage.id.as_str());
        let mut transaction = read_transaction(dir)
            .found()
            .filter(|found| Some(found.id.as_str()) == stage)
            .ok_or_else(|| update_error("el journal no corresponde al stage preparado"))?;
        let pid = std::process::id();
        if transaction.old_app.pid != pid
            || self.start_time(pid).await.as_ref() != Some(&transaction.old_app.start)
        {
            return Err(update_error("el journal no corresponde a este proceso"));
        }
        let recorded = transaction
            .watchdog
            .as_ref()
            .filter(|_| transaction.phase == Phase::WatchdogReady);
        let found = match recorded {
            Some(watchdog) => {
                Some(process_identity::probe(setup.runner.as_ref(), watchdog.pid).await)
            }
            None => None,
        };
        if let (Some(process_identity::Identity::Alive(start)), Some(watchdog)) = (&found, recorded)
            && *start == watchdog.start
        {
            return Ok(transaction);
        }
        if !matches!(transaction.phase, Phase::Staged | Phase::WatchdogReady) {
            let phase = transaction.phase.name();
            return Err(update_error(format!(
                "la transacción está en {phase}; no se prepara el vigía"
            )));
        }
        if found == Some(process_identity::Identity::Unknown) {
            return Err(update_error(
                "no se pudo comprobar si el vigía sigue vivo; no se reemplaza",
            ));
        }
        if transaction.phase == Phase::WatchdogReady {
            let id = transaction.id.clone();
            if transaction.watchdog.is_some() {
                transaction = advance_phase(
                    dir,
                    &id,
                    Phase::WatchdogReady,
                    Patch {
                        watchdog: Some(None),
                        ..Patch::default()
                    },
                )
                .map_err(Error::Update)?;
            }
            self.log(&format!(
                "[updater] el vigía de {id} ya no corre; se prepara otro"
            ));
        }
        let identity = self.prepare_watchdog(&transaction).await?;
        advance_phase(
            dir,
            &transaction.id,
            Phase::WatchdogReady,
            Patch {
                watchdog: Some(Some(identity)),
                ..Patch::default()
            },
        )
        .map_err(Error::Update)
    }

    #[cfg(unix)]
    async fn prepare_watchdog(&self, transaction: &Transaction) -> Result<Identity, Error> {
        let setup = &self.setup;
        let (state_dir, log_file) = (setup.state_dir.clone(), setup.log_file.clone());
        let (update_dir, transaction) = (setup.store.dir.clone(), transaction.clone());
        let executable_name = file_name(&setup.executable);
        let own = updater::real_bundle_of(&setup.executable)
            .map(|bundle| Path::new(&bundle).join("Contents/Resources/bin"));
        // It waits for the watchdog to say that it is ready.
        tokio::task::spawn_blocking(move || {
            watchdog::prepare(&Prepare {
                state_dir: &state_dir,
                update_dir: &update_dir,
                transaction: &transaction,
                own: own.as_deref(),
                timeout: HEALTH_DEADLINE,
                log: &log_file,
                executable_name: &executable_name,
                old_exit: None,
                relaunch_confirm: None,
                ready_wait: None,
            })
        })
        .await
        .map_err(update_error)?
        .map_err(Error::Update)
    }

    #[cfg(not(unix))]
    #[allow(clippy::unused_async)]
    async fn prepare_watchdog(&self, _: &Transaction) -> Result<Identity, Error> {
        Err(update_error(
            "el intercambio de la app no existe en este sistema",
        ))
    }

    /// Leaves this process as the app that the watchdog looks at: one of an earlier start counts as
    /// a version that ended.
    pub(crate) async fn record_this_app(
        &self,
        transaction: &Transaction,
    ) -> Result<Transaction, Error> {
        let pid = std::process::id();
        let start = self
            .start_time(pid)
            .await
            .ok_or_else(|| update_error("no se pudo registrar la app en la actualización"))?;
        let phase = match transaction.phase {
            Phase::Swapped => Phase::Launched,
            phase => phase,
        };
        advance_phase(
            &self.setup.store.dir,
            &transaction.id,
            phase,
            Patch {
                new_app: Some(Some(Identity { pid, start })),
                ..Patch::default()
            },
        )
        .map_err(Error::Update)
    }

    /// Replaces a watchdog that died after the exchange, without going back a phase.
    pub(crate) async fn replace_watchdog(
        &self,
        transaction: &Transaction,
    ) -> Result<Transaction, Error> {
        let current = self.record_this_app(transaction).await?;
        let identity = self.prepare_watchdog(&current).await?;
        advance_phase(
            &self.setup.store.dir,
            &current.id,
            current.phase,
            Patch {
                watchdog: Some(Some(identity)),
                ..Patch::default()
            },
        )
        .map_err(Error::Update)
    }

    /// Creates the run of a stop and keeps it as the one in course until it ends. The id that the
    /// core gives to it is added to the stored intent.
    pub fn start_stop(
        self: &Arc<Self>,
        intent: StopIntent,
        on_view: impl Fn(&StopView) + Send + Sync + 'static,
        before_commit: Option<hub_stop::BeforeCommit>,
    ) -> Arc<StopRun> {
        let application = self.clone();
        let known = Mutex::new(intent.clone());
        let on_view = move |view: &StopView| {
            {
                let mut known = lock(&known);
                if known.stop_id.as_deref() != Some(&view.stop_id) && known.cooldown_until.is_none()
                {
                    known.stop_id = Some(view.stop_id.clone());
                    if let Err(error) = application.setup.store.write_stop_intent(&known) {
                        application
                            .log(&format!("[updater] no se pudo guardar la parada: {error}"));
                    }
                }
            }
            on_view(view);
        };
        let mut input = Input::new(intent.source_id, intent.reason);
        input.target_version = intent.target_version;
        input.transaction_id = intent.transaction_id;
        input.before_commit = before_commit;
        input.on_view = Some(Arc::new(on_view));
        let setup = &self.setup;
        let run = StopRun::start(setup.stops.clone(), setup.core.clone(), setup.limits, input);
        *lock(&self.stop) = Some(run.clone());
        let (application, finished) = (self.clone(), run.clone());
        tokio::spawn(async move {
            finished.done().await;
            let mut active = lock(&application.stop);
            if active
                .as_ref()
                .is_some_and(|run| Arc::ptr_eq(run, &finished))
            {
                *active = None;
            }
        });
        run
    }

    fn before_commit(
        self: &Arc<Self>,
        update: &Downloaded,
        strategy: stop_intent::Strategy,
        transaction_id: &str,
    ) -> hub_stop::BeforeCommit {
        let application = self.clone();
        let (update, id) = (update.clone(), transaction_id.to_owned());
        Arc::new(move || {
            let (application, update, id) = (application.clone(), update.clone(), id.clone());
            Box::pin(async move {
                let revalidate = || {
                    revalidate_artifact(&update.path, &update.sha256, update.size)
                        .map_err(|message| application.worded(&message))
                };
                match strategy {
                    // The stop may outlast the watchdog: without one alive the app would close
                    // with nobody to exchange the bundles.
                    stop_intent::Strategy::Dmg => application
                        .ensure_watchdog_ready(&update)
                        .await
                        .map(drop)
                        .map_err(|error| error.to_string()),
                    // The mark of recovery goes before the commit, which cannot be undone.
                    stop_intent::Strategy::Nsis => {
                        let setup = &application.setup;
                        let check = revalidate();
                        stop_intent::nsis_before_commit(
                            Box::pin(async move { check }),
                            setup.store.as_ref(),
                            &id,
                            &setup.version,
                            setup.log.as_ref(),
                        )
                        .await
                    }
                    stop_intent::Strategy::AppImage => revalidate(),
                }
            })
        })
    }

    async fn apply_through_stop(
        self: &Arc<Self>,
        update: &Downloaded,
        strategy: stop_intent::Strategy,
        transaction_id: &str,
    ) -> Result<Applied, Error> {
        let setup = &self.setup;
        let intent = stop_intent::attempt(
            setup.store.as_ref(),
            Wanted {
                reason: Reason::Update,
                strategy: Some(strategy),
                transaction_id: Some(transaction_id),
                target_version: Some(&update.version),
            },
        )
        .map_err(Error::Update)?;
        let (application, version) = (self.clone(), update.version.clone());
        let trust = trust_name(update.trust);
        let run = self.start_stop(
            intent.clone(),
            move |view| {
                application.set_report(UpdateReport {
                    reasons: Some(stop_reasons(view)),
                    stop: Some(stop_report(view)),
                    trust: trust.clone(),
                    ..report(UpdatePhase::Postponed, Some(&version))
                });
            },
            Some(self.before_commit(update, strategy, transaction_id)),
        );
        let outcome = run.done().await;
        if let hub_stop::Outcome::Committed { .. } = outcome {
            return self.exchange(update, strategy, transaction_id).await;
        }
        let version = &update.version;
        // With an uncertain result the stop may be alive: no wait starts and the `source_id` is
        // kept, so that the next attempt reconciles with the same one.
        if let hub_stop::Outcome::Failed {
            code,
            uncertain: true,
            ..
        } = outcome
        {
            self.log(&format!(
                "[updater] v{version}: parada coordinada incierta ({code}); se conserva la intención y se reintenta"
            ));
            return Ok(self.postpone(version, reason(code)));
        }
        let cooldown = cooldown_after(&outcome, journal::now_ms());
        let (kind, view, failed) = match &outcome {
            hub_stop::Outcome::Postponed(view) => ("postponed", Some(view), None),
            hub_stop::Outcome::Cancelled(view) => ("cancelled", view.as_ref(), None),
            hub_stop::Outcome::Failed { code, view, .. } => ("failed", view.as_ref(), Some(*code)),
            hub_stop::Outcome::Committed { .. } => ("committed", None, None),
        };
        let mut waiting = self.stored_intent().unwrap_or(intent);
        if let Some(view) = view {
            waiting.stop_id = Some(view.stop_id.clone());
        }
        waiting.cooldown_until.clone_from(&cooldown);
        if let Err(error) = setup.store.write_stop_intent(&waiting) {
            self.log(&format!(
                "[updater] no se pudo guardar el enfriamiento: {error}"
            ));
        }
        let detail = failed.map(|code| format!(" ({code})")).unwrap_or_default();
        let until = cooldown.unwrap_or_default();
        self.log(&format!(
            "[updater] v{version}: parada coordinada {kind}{detail}; sin nueva parada hasta {until}"
        ));
        let backup_failed = view
            .and_then(|view| view.error.as_ref())
            .is_some_and(|error| error.code == "backup_failed");
        let code = match failed {
            Some(code) => code.to_owned(),
            None if backup_failed => "backup_failed".to_owned(),
            None => format!("stop_{kind}"),
        };
        Ok(self.postpone(version, reason(&code)))
    }

    async fn exchange(
        self: &Arc<Self>,
        update: &Downloaded,
        strategy: stop_intent::Strategy,
        transaction_id: &str,
    ) -> Result<Applied, Error> {
        let setup = &self.setup;
        lock(&self.postponed).clear();
        self.set_report(UpdateReport {
            trust: trust_name(update.trust),
            ..report(UpdatePhase::Applying, Some(&update.version))
        });
        self.log(&format!(
            "[updater] v{}: reinicio silencioso",
            update.version
        ));
        if strategy == stop_intent::Strategy::Dmg {
            advance_phase(
                &setup.store.dir,
                transaction_id,
                Phase::SwapIntent,
                Patch::default(),
            )
            .map_err(Error::Update)?;
            self.exit_for_update().await;
        } else {
            setup.shell.quit_to_install(update.clone()).await;
        }
        Ok(Applied::Done)
    }

    /// The close of an update of the bundle: no calls are waited for, nothing is synced against a
    /// core that left, and the watchdog decides from outside if the app does not end.
    pub(crate) async fn exit_for_update(&self) {
        self.exiting.store(true, Ordering::Release);
        let shell = &self.setup.shell;
        shell.stop_checks();
        let _ = tokio::time::timeout(EXIT_DEADLINE, shell.stop_daemon()).await;
        shell.exit();
    }

    /// A rollback asked after admission drains the current core from here: the watchdog never
    /// signals this app.
    pub(crate) async fn exit_for_rollback(&self, transaction: &Transaction) {
        self.exiting.store(true, Ordering::Release);
        self.setup.shell.stop_checks();
        let id = &transaction.id;
        let dir = &self.setup.store.dir;
        while let Some(current) = read_transaction(dir).found().filter(|current| {
            current.id == *id && matches!(current.phase, Phase::Admitting | Phase::Admitted)
        }) {
            if let Some(watchdog) = &current.watchdog
                && self.start_time(watchdog.pid).await.as_ref() != Some(&watchdog.start)
            {
                break;
            }
            if !self.setup.drain.admit_startup(id).await {
                tokio::time::sleep(ROLLBACK_PAUSE).await;
                continue;
            }
            let Ok(mut lease) = self.setup.drain.acquire().await else {
                tokio::time::sleep(ROLLBACK_PAUSE).await;
                continue;
            };
            let release = self.setup.core.hold();
            match self.drain_for_rollback(transaction, &mut lease).await {
                Ok(()) => {
                    self.exit_for_update().await;
                    return;
                }
                Err(error) => {
                    self.setup
                        .drain
                        .cancel(&lease.lease, lease.generation)
                        .await;
                    release();
                    self.log(&format!("[updater] rollback {id}: {error}"));
                }
            }
            tokio::time::sleep(ROLLBACK_PAUSE).await;
        }
        self.setup.drain.cancel_pending().await;
        self.exiting.store(false, Ordering::Release);
        self.log(&format!(
            "[updater] rollback {id}: la transacción dejó de admitir rollback; se conserva la evidencia"
        ));
    }

    async fn watching(&self, watchdog: Option<&Identity>) -> bool {
        match watchdog {
            Some(watchdog) => self.start_time(watchdog.pid).await.as_ref() == Some(&watchdog.start),
            None => false,
        }
    }

    /// Commits the drain of the core and writes `rollback-ready-<id>.json` for a live watchdog.
    async fn drain_for_rollback(
        &self,
        transaction: &Transaction,
        lease: &mut DrainLease,
    ) -> Result<(), Error> {
        let dir = &self.setup.store.dir;
        let id = &transaction.id;
        let pid = std::process::id();
        let start = self
            .start_time(pid)
            .await
            .ok_or_else(|| update_error("no se pudo identificar la app antes del rollback"))?;
        let same = |found: Journal| found.found().filter(|found| found.id == *id);
        let before = same(read_transaction(dir));
        let watched = self
            .watching(before.as_ref().and_then(|found| found.watchdog.as_ref()))
            .await;
        if !watched {
            return Err(update_error("el vigía ya no controla el rollback"));
        }
        let (core_pid, core_start) = self.setup.drain.commit(lease).await.map_err(update_error)?;
        let changed = || update_error("la transacción cambió después de drenar core");
        let after = same(read_transaction(dir)).ok_or_else(changed)?;
        if !self.watching(after.watchdog.as_ref()).await {
            self.replace_watchdog(&after).await?;
            let replaced = same(read_transaction(dir));
            let watched = self
                .watching(replaced.as_ref().and_then(|found| found.watchdog.as_ref()))
                .await;
            if !watched {
                return Err(update_error(
                    "no se pudo restablecer el vigía después de drenar core",
                ));
            }
        }
        let process = |pid: u32, start: String| Identity { pid, start }.to_js();
        let ready = object([
            ("transaction_id", text(id)),
            ("version", text(&transaction.to.version)),
            ("app", process(pid, start)),
            ("core", process(core_pid, core_start)),
            ("ready_at", text(&journal::now_iso())),
        ]);
        journal::write_json_durable(&journal::rollback_ready_file(dir, id), &ready)?;
        Ok(())
    }

    /// With updates turned off no stop of an update stays alive: both the one of this session and
    /// one known only by its intent are cancelled until the core says so.
    pub async fn cancel_update_stops(&self) -> Result<(), Error> {
        let setup = &self.setup;
        setup.drain.cancel_pending().await;
        if let Some(run) = self.active_stop()
            && run.reason() == Reason::Update
        {
            run.cancel("updates_disabled");
            let outcome = tokio::time::timeout(CANCEL_WAIT, run.done()).await;
            let found = match outcome {
                Ok(hub_stop::Outcome::Cancelled(_)) => return Ok(()),
                Ok(hub_stop::Outcome::Committed { .. }) => "committed",
                Ok(hub_stop::Outcome::Postponed(_)) => "postponed",
                Ok(hub_stop::Outcome::Failed { .. }) => "failed",
                Err(_) => "sin respuesta",
            };
            self.log(&format!(
                "[updater] no se confirmó la cancelación de la parada al desactivar ({found})"
            ));
            return Ok(());
        }
        let Some(intent) = self
            .stored_intent()
            .filter(|intent| intent.reason == Reason::Update && intent.cooldown_until.is_none())
        else {
            return Ok(());
        };
        for _ in 0..CANCEL_ATTEMPTS {
            let known = setup.stops.status(intent.stop_id.as_deref()).await;
            let ended = known.view.as_ref().is_some_and(|view| {
                view.source_id != intent.source_id
                    || matches!(view.state.name(), "cancelled" | "postponed" | "resumed")
            });
            if known.status == Some(404) || ended {
                setup.store.clear_stop_intent()?;
                return Ok(());
            }
            if let Some(view) = known.view
                && view.source_id == intent.source_id
            {
                let cancelled = setup.stops.cancel(&view.stop_id, "updates_disabled").await;
                if cancelled
                    .view
                    .is_some_and(|view| view.state.name() == "cancelled")
                {
                    setup.store.clear_stop_intent()?;
                    return Ok(());
                }
            }
            tokio::time::sleep(CANCEL_PAUSE).await;
        }
        self.log(
            "[updater] la parada de una actualización sigue sin cancelarse; la intención se conserva",
        );
        Ok(())
    }

    /// The switch of Settings. `true`: the caller runs a check now.
    pub fn set_auto_update(self: &Arc<Self>, enabled: bool) -> Result<bool, Error> {
        let store = &self.setup.store;
        store.set_enabled(enabled)?;
        let enabled = store.is_enabled()?;
        let word = if enabled { "activadas" } else { "desactivadas" };
        self.log(&format!("[updater] actualizaciones automáticas {word}"));
        if !enabled {
            let application = self.clone();
            tokio::spawn(async move {
                if let Err(error) = application.cancel_update_stops().await {
                    application.log(&format!("[updater] al desactivar: {error}"));
                }
            });
            self.set_report(report(UpdatePhase::Disabled, None));
        }
        Ok(enabled)
    }
}

/// Removes, on a thread of its own, the copies of other attempts beside the bundle.
fn remove_other_copies(bundle: &str, kept: &Path) {
    let bundle = Path::new(bundle);
    let (Some(folder), Some(name)) = (bundle.parent(), bundle.file_name()) else {
        return;
    };
    let prefix = format!("{}.incoming-", name.to_string_lossy());
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let others: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .filter(|path| path != kept)
        .collect();
    drop(tokio::task::spawn_blocking(move || {
        for path in others {
            let _ = journal::remove(&path);
        }
    }));
}

/// The application as the periodic checks see it.
pub struct Checks(pub Arc<Application>);

impl Updates for Checks {
    fn check(&self) -> BoxFuture<'_, Result<Status, Error>> {
        Box::pin(self.0.check())
    }

    fn apply<'a>(&'a self, update: &'a mut Downloaded) -> BoxFuture<'a, Result<Applied, Error>> {
        Box::pin(self.0.apply_update(update))
    }

    fn enabled(&self) -> Result<bool, Error> {
        self.0.setup.store.is_enabled()
    }

    fn log(&self, line: &str) {
        self.0.log(&format!("[updater] {line}"));
    }
}
