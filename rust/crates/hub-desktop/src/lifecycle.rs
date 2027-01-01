//! The order of the start and of the close of the app, and what joins the pieces of
//! this crate. The windows, the tray, the dialogs, the lock of the single instance and the
//! relaunch belong to the shell, which is asked through [`Surface`].

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use hub_contracts::Secret;
use hub_contracts::core::UpgradeStatus;
use hub_daemon::app::Environment as Variables;
use hub_daemon::state::DaemonState;
use tokio::task::JoinHandle;

#[cfg(unix)]
use crate::command::{COPY_LIMIT, Limited, QUERY_LIMIT};
use crate::command::{Runner, System};
use crate::environment::{
    self, CORE_HOST, Environment, FALLBACK_CORE_PORTS, PortDecision, base_url,
};
use crate::hub_stop::{self, Limits, Quitting, StopRun, StopView, SupervisedCore};
use crate::i18n::Texts;
use crate::paths::Paths;
use crate::session::{self, Answered, Call, Core, Method, SessionCore, Upgrading};
use crate::stored_pdf::Files;
use crate::supervisor::{self, Event, State, Supervisor};
use crate::update::apply::{Application, Checks, Setup, Shell};
use crate::update::bookkeeping::Timing;
use crate::update::contract::TrustSet;
use crate::update::feed::{self, resolve_feed};
use crate::update::hint::{Answer, Hints, UpdateHintListener};
use crate::update::lease::{DRAIN_SECRET_HEADER, DrainClient, DrainPorts, Request};
use crate::update::report::{OverrideCheck, UpdatePhase, UpdateReport, override_is_safe};
use crate::update::silent::{SilentUpdates, hidden_update_launch, update_relaunch_args};
use crate::update::store::{Store, StoredIntent};
use crate::update::text::Message;
use crate::update::trust::{Bundled, effective_trust, load_bundled};
use crate::update::updater::{
    self, Advance, AutoUpdater, Downloaded, Options, Platform, TrustProvider,
};
use crate::{BoxFuture, Error, Log, lock, process_identity, stop_intent};

const APP_NAME: &str = "Agent Hub";
const APP_BUNDLE_ID: &str = "io.craftech.agenthub";
const SESSION_LIMIT: Duration = Duration::from_secs(60);
/// The margin of the orderly close of the core: with the lease of a drain no call is in course.
const CORE_STOP_GRACE: Duration = Duration::from_secs(18);
const QUIT_DEADLINE: Duration = Duration::from_secs(30);
const FORCED_QUIT_DEADLINE: Duration = Duration::from_secs(10);
const FORCED_STOP_GRACE: Duration = Duration::from_secs(3);
const FORCED_RECORDING_STOP: Duration = Duration::from_secs(1);
const RECONCILE_WAIT: Duration = Duration::from_secs(3);
const RETRY_LIMIT: Duration = Duration::from_secs(3);
const HINT_LIMIT: Duration = Duration::from_secs(35);
const TICK: Duration = Duration::from_secs(1);
/// How long a start that comes from an update gives the 1.0.x app to end.
const LEGACY_EXIT_WAIT: Duration = Duration::from_secs(10);
const LEGACY_EXIT_POLL: Duration = Duration::from_millis(250);

/// A dialog of the system; the answer is the index of a button.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dialog {
    pub title: String,
    pub message: String,
    pub detail: String,
    pub buttons: Vec<String>,
    pub default: usize,
    pub cancel: usize,
}

/// What the shell of the app does for its life.
pub trait Surface: Send + Sync {
    /// The window of the progress of a migration of the data; dropping it closes it.
    fn upgrading(&self) -> Box<dyn Upgrading>;
    fn ask(&self, dialog: Dialog) -> BoxFuture<'_, usize>;
    fn error_box(&self, title: &str, message: &str);
    /// To the clipboard.
    fn copy(&self, text: &str);
    fn open_external(&self, url: &str);
    /// The core gave a session: the tray, the window and the bridge with the interface.
    fn ready(&self, hidden: bool);
    /// The state of a process or of the stop of a close changed.
    fn refresh(&self);
    /// The window comes to the front: the person opened a 1.0.x over this app.
    fn show(&self) {}
    fn destroy_windows(&self);
    fn release_single_instance(&self);
    /// Starts the app again once it ends, with these arguments or with the current ones.
    fn relaunch(&self, arguments: Option<Vec<String>>);
    fn exit(&self, code: i32);
}

/// The modules of the desktop, started once the core answers and closed before it stops.
pub trait Modules: Send + Sync {
    fn start(&self);
    /// A recording in course postpones an update.
    fn recording(&self) -> bool;
    fn stop_recording(&self) -> BoxFuture<'_, ()>;
    fn close(&self);
}

/// What the shell knows of the process when it starts.
pub struct Launch {
    /// The folder of the data of the app, without the override of `AGENTHUB_DESKTOP_STATE_DIR`.
    pub state_dir: PathBuf,
    pub home: PathBuf,
    /// The home of the account, which a test server must not reach.
    pub account_home: PathBuf,
    pub executable: PathBuf,
    pub version: String,
    /// `false` in a development build: nothing is updated nor copied.
    pub packaged: bool,
    /// The arguments after the program.
    pub arguments: Vec<String>,
    /// Reads one variable of the environment of this process.
    pub variables: Variables,
    pub paths: Paths,
    /// `update-trust.json` of the package.
    pub trust: PathBuf,
    /// The architecture of this computer, as Node names it.
    pub arch: String,
    /// The release of the system.
    pub release: String,
    /// Start of this process, in milliseconds of the epoch.
    pub started: f64,
}

#[derive(Default)]
struct Closing {
    quitting: bool,
    forced: bool,
    stopped: bool,
    relaunch: bool,
    install: Option<Downloaded>,
    forced_deadline: Option<JoinHandle<()>>,
    windows_may_close: bool,
}

#[derive(Default)]
struct QuitStop {
    run: Option<Arc<StopRun>>,
    view: Option<StopView>,
    ticker: Option<JoinHandle<()>>,
}

struct Trust {
    bundled: Bundled,
    store: Arc<Store>,
    texts: Arc<Texts>,
}

impl TrustProvider for Trust {
    /// A file of keys that is there and is not valid blocks the update: taking it as no keys
    /// would let an unsigned release in.
    fn current(&self) -> Result<TrustSet, Error> {
        let bundled = match &self.bundled {
            Bundled::Invalid => {
                let message = Message::TrustInvalid.text(self.texts.language());
                return Err(Error::Update(message));
            }
            Bundled::Found(set) => Some(set),
            Bundled::Absent => None,
        };
        Ok(effective_trust(bundled, self.store.read()?.trust.as_ref()))
    }

    fn require_signature(&self) -> Result<bool, Error> {
        Ok(matches!(self.bundled, Bundled::Invalid) || self.store.read()?.require_signature)
    }
}

/// The life of the app. Built with [`Desktop::new`], run with [`Desktop::start`] by the single
/// instance that holds the lock, and ended with [`Desktop::quit`].
pub struct Desktop {
    me: Weak<Desktop>,
    launch: Launch,
    state_dir: PathBuf,
    texts: Arc<Texts>,
    surface: Arc<dyn Surface>,
    modules: OnceLock<Arc<dyn Modules>>,
    log: Log,
    core_log: Arc<OnceLock<hub_memory::log::Log>>,
    daemon_log: OnceLock<hub_memory::log::Log>,
    port: u16,
    bootstrap: Secret,
    drain_secret: Secret,
    environment: Arc<OnceLock<Environment>>,
    core: Supervisor,
    daemon: Supervisor,
    session: Arc<SessionCore>,
    session_ready: AtomicBool,
    store: Arc<Store>,
    updater: Arc<AutoUpdater>,
    stops: Arc<hub_stop::Client>,
    application: Arc<Application>,
    silent: SilentUpdates,
    hints: UpdateHintListener,
    override_safe: bool,
    closing: Mutex<Closing>,
    quit_stop: Mutex<QuitStop>,
    reconciling: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    /// One maintenance of the daemon at a time.
    maintenance: tokio::sync::Mutex<()>,
}

/// The app as the updater and the hints see it, without keeping it alive.
struct Around(Weak<Desktop>);

fn resolved(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_owned())
        .to_string_lossy()
        .into_owned()
}

fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

fn updater_platform() -> Platform {
    match std::env::consts::OS {
        "macos" => Platform::Macos,
        "windows" => Platform::Windows,
        "linux" => Platform::Linux,
        _ => Platform::Other,
    }
}

fn console(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn write(log: &OnceLock<hub_memory::log::Log>, line: &str) {
    match log.get() {
        Some(log) => log.write(line, ""),
        None => console(line),
    }
}

/// `agenthub-swap` of the runtime copy of this version; it goes out of the bundle that the
/// exchange replaces.
#[cfg(unix)]
fn swap_helper(state_dir: &Path, version: &str, executable: &str) -> PathBuf {
    updater::real_bundle_of(executable)
        .and_then(|bundle| {
            let name = Path::new(&bundle)
                .file_name()?
                .to_string_lossy()
                .into_owned();
            crate::gateway_runtime::swap_helper(state_dir, version, &name)
        })
        .unwrap_or_default()
}

#[cfg(not(unix))]
fn swap_helper(_: &Path, _: &str, _: &str) -> PathBuf {
    PathBuf::new()
}

/// The events of a child, to its log.
fn listener(
    me: Weak<Desktop>,
    name: &'static str,
    log: fn(&Desktop) -> &OnceLock<hub_memory::log::Log>,
) -> supervisor::Listener {
    Arc::new(move |event| {
        let Some(desktop) = me.upgrade() else {
            return;
        };
        match event {
            Event::Log(line) => write(log(&desktop), line),
            Event::Error(message) => {
                console(&format!("[{name}] {message}"));
                write(log(&desktop), &format!("[supervisor] {message}"));
            }
            Event::Exit { code, signal } => {
                let code = code.map_or_else(|| "-".to_owned(), |code| code.to_string());
                let signal = signal.as_deref().unwrap_or("-");
                write(
                    log(&desktop),
                    &format!("[supervisor] el proceso terminó (código {code}, señal {signal})"),
                );
            }
            Event::State(_) => desktop.surface.refresh(),
        }
    })
}

impl Desktop {
    pub fn new(
        launch: Launch,
        texts: Arc<Texts>,
        surface: Arc<dyn Surface>,
    ) -> Result<Arc<Self>, Error> {
        let variable = |name: &str| (launch.variables)(name);
        let state_dir = variable("AGENTHUB_DESKTOP_STATE_DIR")
            .filter(|path| !path.is_empty())
            .map_or_else(|| launch.state_dir.clone(), PathBuf::from);
        let given = variable("AGENTHUB_HUB_PORT").or_else(|| {
            let mut arguments = launch.arguments.iter();
            arguments.find_map(|found| {
                found
                    .strip_prefix(environment::PORT_ARGUMENT)
                    .map(str::to_owned)
            })
        });
        let port = environment::core_port(&state_dir, given.as_deref());
        let bootstrap = environment::random_secret()?;
        let drain_secret = environment::random_secret()?;
        let core_log = Arc::new(OnceLock::<hub_memory::log::Log>::new());
        let written = core_log.clone();
        let log: Log = Arc::new(move |line| {
            console(line);
            if let Some(log) = written.get() {
                log.write(line, "");
            }
        });
        let store = Arc::new(Store::new(&state_dir));
        let bundled = load_bundled(&launch.trust);
        let publisher_keys = matches!(&bundled, Bundled::Found(set) if !set.keys.is_empty());

        let api = variable("AGENTHUB_UPDATE_API").filter(|value| !value.is_empty());
        let repo = variable("AGENTHUB_UPDATE_REPO").filter(|value| !value.is_empty());
        // The updater logs what it ignores of these.
        let silent: Log = Arc::new(|_| {});
        let feed = resolve_feed(api.as_deref(), repo.as_deref(), &silent);
        let executable = launch.executable.to_string_lossy().into_owned();
        // A test server on loopback never works on the real installation, state or home.
        let override_safe = !feed.loopback || {
            let install = updater::bundle_of(&executable).unwrap_or(&executable);
            override_is_safe(&OverrideCheck {
                install: resolved(Path::new(install)),
                state: resolved(&state_dir),
                home: resolved(&launch.home),
                real_install: resolved(Path::new("/Applications/Agent Hub.app")),
                real_state: resolved(
                    &launch
                        .account_home
                        .join("Library/Application Support/Agent Hub"),
                ),
                real_home: resolved(&launch.account_home),
            })
        };
        let login_base = base_url(port);
        let client = crate::http::client().map_err(Error::Startup)?;

        Ok(Arc::new_cyclic(|me: &Weak<Desktop>| {
            let login: session::Login = {
                let me = me.clone();
                Arc::new(move || {
                    let me = me.clone();
                    Box::pin(async move {
                        let desktop = me.upgrade().ok_or_else(|| "cerrando".to_owned())?;
                        desktop
                            .wait_for_session()
                            .await
                            .map_err(|error| error.to_string())
                    })
                })
            };
            let session = Arc::new(SessionCore::with_client(login_base, client, login));
            let runner: Arc<dyn Runner> = Arc::new(System);
            let mut core_options =
                supervisor::Options::new(launch.paths.core_command.clone(), Vec::new());
            core_options.stop_grace = CORE_STOP_GRACE;
            let environment = Arc::new(OnceLock::<Environment>::new());
            let seen = environment.clone();
            core_options.environment =
                Arc::new(move || seen.get().map(Environment::core).unwrap_or_default());
            let core = Supervisor::new(
                core_options,
                listener(me.clone(), "core", |desktop| &desktop.core_log),
            );
            let mut daemon_options = supervisor::Options::new(
                launch.paths.daemon_command.clone(),
                launch.paths.daemon_args.clone(),
            );
            let seen = environment.clone();
            daemon_options.environment =
                Arc::new(move || seen.get().map(Environment::daemon).unwrap_or_default());
            let daemon = Supervisor::new(
                daemon_options,
                listener(me.clone(), "daemon", |desktop| &desktop.daemon_log),
            );

            let progress = me.clone();
            let words = texts.clone();
            let swap_helper = swap_helper(&state_dir, &launch.version, &executable);
            let updater = Arc::new(AutoUpdater::new(Options {
                current_version: launch.version.clone(),
                platform: updater_platform(),
                arch: launch.arch.clone(),
                executable: executable.clone(),
                appimage: (launch.variables)("APPIMAGE"),
                no_auto_update: (launch.variables)("AGENTHUB_NO_AUTO_UPDATE").as_deref()
                    == Some("1"),
                system_root: (launch.variables)("SystemRoot"),
                bundle_id: APP_BUNDLE_ID.to_owned(),
                enabled: launch.packaged && override_safe,
                repo,
                api_base: api,
                temporary: std::env::temp_dir(),
                min_asset_bytes: feed::MIN_ASSET_BYTES,
                download_timeout: feed::DOWNLOAD_TIMEOUT,
                idle_timeout: feed::DOWNLOAD_IDLE_TIMEOUT,
                swap_helper,
                trust: Some(Arc::new(Trust {
                    bundled,
                    store: store.clone(),
                    texts: texts.clone(),
                })),
                gate: Some(store.clone()),
                runner: runner.clone(),
                spawner: Arc::new(System),
                alive: Arc::new(hub_gateway::platform::process_alive),
                new_id: Arc::new(updater::new_transaction_id),
                language: Arc::new(move || words.language()),
                on_progress: Arc::new(move |advance| {
                    let Some(desktop) = progress.upgrade() else {
                        return;
                    };
                    let (phase, version) = match advance {
                        Advance::Downloading { version, .. } => (UpdatePhase::Downloading, version),
                        Advance::Available { version, .. } => (UpdatePhase::Available, version),
                    };
                    desktop.application.set_report(UpdateReport {
                        phase,
                        version: Some(version.clone()),
                        ..UpdateReport::default()
                    });
                }),
                log: log.clone(),
            }));

            let secret = |value: &Secret| Secret::new(value.expose());
            let stops = Arc::new(hub_stop::Client::new(
                session.clone(),
                secret(&drain_secret),
                log.clone(),
            ));
            let drain = Arc::new(DrainClient::new(
                Arc::new(Around(me.clone())),
                secret(&drain_secret),
                log.clone(),
            ));
            let words = texts.clone();
            let application = Application::new(Setup {
                state_dir: state_dir.to_string_lossy().into_owned(),
                executable: executable.clone(),
                version: launch.version.clone(),
                log_file: state_dir.join("logs").join("core.log"),
                language: Arc::new(move || words.language()),
                store: store.clone(),
                updater: updater.clone(),
                stops: stops.clone(),
                limits: Limits::default(),
                drain,
                core: Arc::new(SupervisedCore {
                    supervisor: core.clone(),
                    runner: runner.clone(),
                }),
                runner,
                shell: Arc::new(Around(me.clone())),
                base_url: base_url(port),
                calls: session.clone(),
                drain_secret: secret(&drain_secret),
                publisher_keys,
                drop_legacy: launch.packaged && override_safe,
                timing: Timing::default(),
                log: log.clone(),
            });
            Self {
                me: me.clone(),
                silent: SilentUpdates::new(Arc::new(Checks(application.clone()))),
                hints: UpdateHintListener::new(Arc::new(Around(me.clone()))),
                launch,
                state_dir,
                texts,
                surface,
                modules: OnceLock::new(),
                log,
                core_log,
                daemon_log: OnceLock::new(),
                port,
                bootstrap,
                drain_secret,
                environment,
                core,
                daemon,
                session,
                session_ready: AtomicBool::new(false),
                store,
                updater,
                stops,
                application,
                override_safe,
                closing: Mutex::default(),
                quit_stop: Mutex::default(),
                reconciling: tokio::sync::Mutex::new(None),
                maintenance: tokio::sync::Mutex::new(()),
            }
        }))
    }

    pub fn application(&self) -> &Arc<Application> {
        &self.application
    }

    /// The calls to the core with the session.
    pub fn calls(&self) -> Arc<dyn Core> {
        self.session.clone()
    }

    /// The files of the core with the session.
    pub fn files(&self) -> Arc<dyn Files> {
        self.session.clone()
    }

    pub fn base_url(&self) -> String {
        base_url(self.port)
    }

    pub fn core_state(&self) -> State {
        self.core.state()
    }

    pub fn daemon_state(&self) -> State {
        self.daemon.state()
    }

    pub fn quitting(&self) -> bool {
        lock(&self.closing).quitting
    }

    /// Whether a window that is closed now stays closed for good.
    pub fn windows_may_close(&self) -> bool {
        lock(&self.closing).windows_may_close
    }

    fn variable(&self, name: &str) -> Option<String> {
        (self.launch.variables)(name)
    }

    fn argument(&self, name: &str) -> bool {
        self.launch.arguments.iter().any(|found| found == name)
    }

    /// Writes a line of the app to `core.log`, or to the console before the start opens it.
    pub fn core_line(&self, line: &str) {
        write(&self.core_log, line);
    }

    pub fn core_pid(&self) -> Option<u32> {
        self.core.pid()
    }

    /// What the window runs before the page, so it starts from what 1.0.x had chosen.
    pub fn seed_script(&self) -> String {
        crate::legacy::seed_script(&self.state_dir)
    }

    pub fn texts(&self) -> &Arc<Texts> {
        &self.texts
    }

    /// A session asked to the core again, for the interface.
    pub async fn session(self: &Arc<Self>) -> Result<Secret, Error> {
        self.wait_for_session().await
    }

    /// Restarts the daemon and the core. The answer is the session that the window loads again,
    /// or `None` when there was no restart: a close or an update is in course, another
    /// maintenance was running, or the app started to close meanwhile.
    pub async fn restart_core(self: &Arc<Self>) -> Result<Option<Secret>, Error> {
        let stopping = lock(&self.quit_stop).run.is_some();
        if self.quitting()
            || self.application.exiting()
            || self.application.active_stop().is_some()
            || stopping
        {
            (self.log)(
                "[core] reinicio omitido: hay un cierre, una parada coordinada o una \
                 actualización en curso",
            );
            return Ok(None);
        }
        let Ok(_running) = self.maintenance.try_lock() else {
            drop(self.maintenance.lock().await);
            return Ok(None);
        };
        self.daemon.stop().await;
        self.core.stop().await;
        if self.quitting() {
            return Ok(None);
        }
        self.core.start();
        let token = self.wait_for_session().await?;
        if self.quitting() {
            return Ok(None);
        }
        self.daemon.start();
        Ok(Some(token))
    }

    /// Cancels the coordinated stop of a close of the person. Without effect from its commit on.
    pub fn cancel_quit(&self) {
        let run = lock(&self.quit_stop).run.clone();
        if let Some(run) = run {
            run.cancel("cancelled_by_user");
        }
    }

    pub fn auto_update(&self) -> Result<bool, Error> {
        self.store.is_enabled()
    }

    /// What the console shows of the updates: the switch and the last report.
    pub fn update_status(&self) -> Result<(bool, UpdateReport), Error> {
        Ok((self.auto_update()?, self.application.report()))
    }

    /// Changes the switch of the updates; turning it on checks now.
    pub fn set_auto_update(self: &Arc<Self>, enabled: bool) -> Result<bool, Error> {
        let enabled = self.application.set_auto_update(enabled)?;
        if enabled {
            let desktop = self.clone();
            tokio::spawn(async move { desktop.silent.run().await });
        }
        Ok(enabled)
    }

    /// The whole start. A failure is logged, shown unless the app comes from an update, and ends
    /// the app.
    pub async fn start(self: &Arc<Self>, modules: Arc<dyn Modules>) {
        let _ = self.modules.set(modules);
        if let Err(error) = self.open().await {
            if self.quitting() {
                return;
            }
            let message = error.to_string();
            console(&message);
            self.core_line(&format!("[desktop] no pudo iniciar: {message}"));
            // Without this the app would leave in silence and look as if it did not open.
            if !self.argument("--updated") {
                self.startup_failure(&message).await;
            }
            self.quit().await;
        }
    }

    fn stored_intent(&self) -> Option<stop_intent::StopIntent> {
        match self.store.read_stop_intent() {
            StoredIntent::Found(intent) => Some(intent),
            StoredIntent::Missing | StoredIntent::Corrupt => None,
        }
    }

    /// `false` when the app has to end without going on.
    #[cfg(unix)]
    async fn close_legacy_rollback(self: &Arc<Self>, inherited: Option<&str>) -> (bool, bool) {
        use crate::update::health::{
            LegacyRollback, close_legacy_rollback, set_aside_damaged_journal,
        };

        if !(self.launch.packaged && cfg!(target_os = "macos")) {
            return (true, false);
        }
        let installed = updater::real_bundle_of(&self.launch.executable.to_string_lossy());
        let executable = self.launch.executable.file_name().map(ToOwned::to_owned);
        let me = self.me.clone();
        let version = self.launch.version.clone();
        let ready = move |installed: String| -> BoxFuture<'static, bool> {
            let (me, version, executable) = (me.clone(), version.clone(), executable.clone());
            Box::pin(async move {
                let Some(executable) = executable else {
                    return false;
                };
                let valid = crate::gateway_runtime::copy_is_valid(
                    &Limited::new(COPY_LIMIT, QUERY_LIMIT),
                    Path::new(&installed),
                    &executable,
                    &version,
                    true,
                )
                .await;
                valid && me.upgrade().is_some_and(|desktop| !desktop.quitting())
            })
        };
        let update_dir = self.store.dir.clone();
        let state_dir = self.state_dir.to_string_lossy().into_owned();
        match set_aside_damaged_journal(&update_dir, installed.as_deref(), inherited) {
            Ok(None) => {}
            Ok(Some(copy)) => {
                let log = self.state_dir.join("logs").join("core.log");
                self.core_log
                    .get_or_init(|| hub_memory::log::Log::new(&log));
                self.core_line(&format!(
                    "[updater] el journal de actualización es ilegible; quedó en {}",
                    copy.display()
                ));
            }
            Err(error) => console(&format!(
                "[updater] no se pudo apartar el journal ilegible: {error}"
            )),
        }
        let closed = close_legacy_rollback(&LegacyRollback {
            update_dir: &update_dir,
            state_dir: &state_dir,
            installed: installed.as_deref(),
            version: &self.launch.version,
            expected_id: inherited,
            runtime_ready: &ready,
            runner: &System,
        })
        .await;
        match closed {
            Ok(upgrade) => (true, upgrade),
            Err(error) => {
                let message = error.to_string();
                console(&format!("[updater] {message}"));
                if !self.argument("--updated") {
                    self.surface.error_box(APP_NAME, &message);
                }
                (false, false)
            }
        }
    }

    #[cfg(not(unix))]
    #[allow(clippy::unused_async, clippy::unused_self)]
    async fn close_legacy_rollback(self: &Arc<Self>, _: Option<&str>) -> (bool, bool) {
        (true, false)
    }

    /// The shell only sees its own instances: over the data folder of a 1.0.x app that runs,
    /// this one ends without writing. `false` ends the start.
    async fn without_legacy_instance(&self) -> bool {
        let wait = if self.argument("--updated") {
            LEGACY_EXIT_WAIT
        } else {
            Duration::ZERO
        };
        let limit = tokio::time::Instant::now() + wait;
        while crate::legacy::running(&self.state_dir, &self.launch.executable) {
            if tokio::time::Instant::now() >= limit {
                console("[desktop] hay una versión anterior de Agent Hub abierta; no se inicia");
                if !hidden_update_launch(&self.launch.arguments) {
                    let message = self.texts.text("legacy_running", &[]);
                    self.surface.error_box(APP_NAME, &message);
                }
                self.surface.exit(0);
                return false;
            }
            tokio::time::sleep(LEGACY_EXIT_POLL).await;
        }
        true
    }

    /// A 1.0.x opened from now on ends on its own: the two would share the data folder.
    #[cfg(unix)]
    fn keep_legacy_out(self: &Arc<Self>) {
        let desktop = Arc::downgrade(self);
        let staying = move |arguments: &[String]| {
            let Some(desktop) = desktop.upgrade().filter(|desktop| !desktop.quitting()) else {
                return false;
            };
            if !hidden_update_launch(arguments) {
                desktop.surface.show();
            }
            true
        };
        if let Err(error) = crate::legacy::hold(&self.state_dir, staying) {
            console(&format!(
                "[desktop] una versión anterior de Agent Hub puede abrirse a la vez: {error}"
            ));
        }
    }

    async fn open(self: &Arc<Self>) -> Result<(), Error> {
        if !self.without_legacy_instance().await {
            return Ok(());
        }
        #[cfg(unix)]
        self.keep_legacy_out();
        // Before the window exists, and with no 1.0.x writing the folder.
        if let Err(error) = crate::legacy::keep_choices(&self.state_dir) {
            console(&format!(
                "[desktop] no se pudieron leer las preferencias de la versión anterior: {error}"
            ));
        }
        let inherited_update = self
            .variable("AGENTHUB_UPDATE_TX")
            .filter(|id| !id.is_empty());
        // Taken once, under the lock of the single instance, before any new stop.
        let inherited_stop = self.stored_intent();
        #[cfg(unix)]
        self.listen_for_signals();
        let (go_on, legacy_upgrade) = self
            .close_legacy_rollback(inherited_update.as_deref())
            .await;
        if !go_on {
            self.surface.exit(1);
            return Ok(());
        }
        if self.quitting() {
            return Ok(());
        }
        let logs = self.state_dir.join("logs");
        let _ = self
            .core_log
            .set(hub_memory::log::Log::new(&logs.join("core.log")));
        let _ = self
            .daemon_log
            .set(hub_memory::log::Log::new(&logs.join("daemon.log")));
        self.core_line(&format!(
            "[desktop] Agent Hub {} en {} {} ({})",
            self.launch.version,
            node_platform(),
            self.launch.release,
            self.launch.arch
        ));
        let hidden = hidden_update_launch(&self.launch.arguments);
        self.migrate_login_item();
        if !self.ensure_core_port().await? {
            return Ok(());
        }
        #[cfg(unix)]
        self.application.watch_again().await;
        self.prepare_environment(inherited_stop.as_ref())?;
        let runtime = self.prepare_gateway_runtime().await;
        if legacy_upgrade && !(runtime && self.application.runtime_current_matches()) {
            return Err(Error::Startup(
                "No se pudo preparar la copia de Agent Hub. Volvé a abrir la aplicación."
                    .to_owned(),
            ));
        }
        self.sync_daemon_url();
        self.clean_legacy_temporaries().await;
        self.core.start();
        let token = self.wait_for_session().await?;
        self.session.adopt(token);
        self.session_ready.store(true, Ordering::Release);
        self.daemon.start();
        self.surface.ready(hidden);
        self.begin_updates(inherited_stop).await;
        if let Some(modules) = self.modules.get() {
            modules.start();
        }
        Ok(())
    }

    #[cfg(unix)]
    fn listen_for_signals(&self) {
        use tokio::signal::unix::{SignalKind, signal};

        for kind in [SignalKind::terminate(), SignalKind::interrupt()] {
            let me = self.me.clone();
            let Ok(mut signals) = signal(kind) else {
                continue;
            };
            tokio::spawn(async move {
                if signals.recv().await.is_some()
                    && let Some(desktop) = me.upgrade()
                {
                    desktop.force_quit().await;
                }
            });
        }
    }

    /// Entries of start of earlier versions of Windows. A failure is logged and the app opens.
    fn migrate_login_item(&self) {
        #[cfg(windows)]
        {
            let isolated = self
                .variable("AGENTHUB_DESKTOP_STATE_DIR")
                .is_some_and(|path| !path.is_empty());
            if isolated {
                self.core_line(
                    "[autostart] instancia aislada (AGENTHUB_DESKTOP_STATE_DIR): no se registran \
                     ítems de inicio de sesión",
                );
                return;
            }
            let run_key = crate::login_item::RunKey {
                executable: self.launch.executable.to_string_lossy().into_owned(),
            };
            if let Err(error) = run_key.migrate() {
                self.core_line(&format!("[autostart] {error}"));
            }
        }
    }

    /// The arguments of the app that starts again on `port`, or `None` to keep the current ones.
    fn arguments_for_port(&self, port: u16, stored: bool) -> Option<Vec<String>> {
        let current = &self.launch.arguments;
        let mut next: Vec<String> = current
            .iter()
            .filter(|argument| !argument.starts_with(environment::PORT_ARGUMENT))
            .cloned()
            .collect();
        if !stored {
            next.push(format!("{}{port}", environment::PORT_ARGUMENT));
        }
        (next != *current).then_some(next)
    }

    /// `false` when the app restarts with another port.
    async fn ensure_core_port(&self) -> Result<bool, Error> {
        let chosen = self.variable("AGENTHUB_HUB_PORT");
        if chosen.is_some_and(|port| !port.is_empty()) {
            return Ok(true);
        }
        match environment::choose_port(&self.state_dir, self.port).await? {
            PortDecision::Keep => Ok(true),
            PortDecision::Restart { port, stored, line } => {
                self.core_line(&line);
                self.surface.relaunch(self.arguments_for_port(port, stored));
                self.surface.exit(0);
                Ok(false)
            }
            PortDecision::Unavailable { port, problem } => {
                let fallbacks = FALLBACK_CORE_PORTS.map(|port| port.to_string()).join(", ");
                Err(Error::Startup(self.texts.text(
                    "startup.portUnavailable",
                    &[
                        ("port", &port.to_string()),
                        ("problem", problem),
                        ("fallbacks", &fallbacks),
                    ],
                )))
            }
        }
    }

    fn prepare_environment(
        &self,
        inherited: Option<&stop_intent::StopIntent>,
    ) -> Result<(), Error> {
        let previous = inherited.map(|intent| intent.source_id.clone());
        let previous = previous.unwrap_or_default();
        let secret = self.state_dir.join("jwt.secret");
        let session_secret = environment::persistent_secret(&secret, &*self.log)?;
        let application = Arc::downgrade(&self.application);
        let source = previous.clone();
        let _ = self.environment.set(Environment {
            state: self.state_dir.clone(),
            port: self.port,
            console: self.launch.paths.console.clone(),
            libraries: self.launch.paths.libraries.clone(),
            bootstrap: Secret::new(self.bootstrap.expose()),
            drain_secret: Secret::new(self.drain_secret.expose()),
            session_secret,
            previous_stop_source: previous,
            desktop_pid: std::process::id(),
            desktop_started: self.launch.started,
            runtime: Mutex::default(),
            image: (self.launch.variables)("APPIMAGE"),
            transaction: Arc::new(move || {
                application
                    .upgrade()
                    .map(|application| application.startup_transaction_id(&source))
                    .unwrap_or_default()
            }),
        });
        Ok(())
    }

    /// Leaves the versioned copy of the bundle ready. Without a valid one nothing is exported, and
    /// no update is applied either: the watchdog and the helper come from it.
    async fn prepare_gateway_runtime(&self) -> bool {
        #[cfg(unix)]
        {
            use crate::environment::Runtime;
            use crate::gateway_runtime::{Ensure, ensure, runtime_paths};

            if !(self.launch.packaged && cfg!(target_os = "macos")) {
                return false;
            }
            let prepared = ensure(Ensure {
                state_dir: &self.state_dir,
                executable: &self.launch.executable,
                version: &self.launch.version,
                runner: &Limited::new(COPY_LIMIT, QUERY_LIMIT),
                verify_signature: true,
            })
            .await;
            match prepared {
                Ok(Some(found)) => {
                    if let Some(environment) = self.environment.get() {
                        *lock(&environment.runtime) = Some(Runtime {
                            launcher: found.launcher,
                            root: runtime_paths(&self.state_dir).root,
                        });
                    }
                    self.core_line(&format!(
                        "[runtime] copia versionada lista para v{}",
                        self.launch.version
                    ));
                    return true;
                }
                Ok(None) => {}
                Err(error) => self.core_line(&format!(
                    "[runtime] sin copia versionada (no se aplican actualizaciones): {error}"
                )),
            }
        }
        false
    }

    /// The bridges read the address of the hub from the credentials of the daemon: it follows the
    /// current port.
    fn sync_daemon_url(&self) {
        let state = DaemonState::new(&self.state_dir);
        let Some(mut credentials) = state.load_credentials() else {
            return;
        };
        let url = self.base_url();
        if credentials.control_plane_url == url {
            return;
        }
        credentials.control_plane_url = url;
        if let Err(error) = state.save_credentials(&credentials) {
            write(
                &self.daemon_log,
                &format!(
                    "[desktop] no se pudo actualizar la URL del hub en las credenciales: {error}"
                ),
            );
        }
    }

    async fn clean_legacy_temporaries(&self) {
        let directory = self.state_dir.join("memory");
        let other = self
            .variable("AGENTHUB_MEMORY_DIR")
            .filter(|path| !path.is_empty());
        let own = other.is_none_or(|other| {
            matches!(
                (std::fs::canonicalize(other), std::fs::canonicalize(&directory)),
                (Ok(other), Ok(own)) if other == own
            )
        });
        if !directory.join("backups").exists() || !own {
            return;
        }
        let Some(desktop) = self.me.upgrade() else {
            return;
        };
        let cleaned = tokio::task::spawn_blocking(move || {
            let alone = || {
                !desktop.quitting()
                    && desktop.core.pid().is_none()
                    && std::net::TcpListener::bind((CORE_HOST, desktop.port)).is_ok()
            };
            hub_store::upgrade::clean_legacy_backup_temporaries(
                &directory,
                &desktop.state_dir.join("hub.db"),
                &alone,
            )
        })
        .await;
        match cleaned {
            Ok(Ok(0)) => {}
            Ok(Ok(bytes)) => self.core_line(&format!(
                "[updater] temporales de respaldo de 0.15 eliminados, {bytes} bytes"
            )),
            _ => {
                self.core_line("[updater] se omitió la limpieza de temporales de respaldo de 0.15")
            }
        }
    }

    /// The recovery of an interrupted transaction and its cleanup end before a new download can
    /// make a folder that it could remove.
    async fn begin_updates(self: &Arc<Self>, inherited: Option<stop_intent::StopIntent>) {
        let desktop = self.clone();
        *self.reconciling.lock().await = Some(tokio::spawn(async move {
            let reconciled = desktop
                .application
                .reconcile_inherited_intent(inherited.as_ref(), desktop.as_ref())
                .await;
            if let Err(error) = reconciled {
                (desktop.log)(&format!("[quit] intención anterior: {error}"));
            }
        }));
        let desktop = self.clone();
        tokio::spawn(async move {
            desktop.application.start_update_bookkeeping().await;
            desktop.updater.cleanup();
            desktop.silent.start();
        });
        if self.launch.packaged && self.override_safe {
            self.hints.start();
        }
    }

    fn upgrade_dialog(message: &str) -> Dialog {
        Dialog {
            title: APP_NAME.to_owned(),
            message: "No se completó la actualización".to_owned(),
            detail: format!(
                "{message}\n\nTus datos previos están guardados. En las notas de la versión podés \
                 consultar cómo reinstalar manualmente la versión anterior."
            ),
            buttons: vec!["Reintentar".to_owned(), "Cerrar".to_owned()],
            default: 0,
            cancel: 1,
        }
    }

    async fn upgrade_failure(self: &Arc<Self>, message: &str) -> Result<(), String> {
        if self.surface.ask(Self::upgrade_dialog(message)).await != 0 {
            self.force_quit().await;
            return Ok(());
        }
        let retried = crate::http::client()?
            .post(format!("{}/api/internal/upgrade-retry", self.base_url()))
            .bearer_auth(self.bootstrap.expose())
            .timeout(RETRY_LIMIT)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if retried.status().is_success() {
            Ok(())
        } else {
            Err("No se pudo reintentar".to_owned())
        }
    }

    async fn wait_for_session(self: &Arc<Self>) -> Result<Secret, Error> {
        let mut progress = Progress {
            desktop: self.clone(),
            shown: self.surface.upgrading(),
        };
        let core = self.core.clone();
        session::wait_for_desktop_session(
            &self.base_url(),
            &self.bootstrap,
            move || core.state() == State::Failed,
            SESSION_LIMIT,
            &mut progress,
        )
        .await
    }

    /// The failure of the start with the cause in the log of the core and a filtered report for
    /// GitHub, to copy or as a filled issue.
    async fn startup_failure(&self, message: &str) {
        let logs = self.state_dir.join("logs");
        let core = hub_memory::log::tail(&logs.join("core.log"), 200);
        let platform = match node_platform() {
            "win32" => "Windows",
            "darwin" => "macOS",
            "linux" => "Linux",
            other => other,
        };
        let version = &self.launch.version;
        let first = message.split('\n').next().unwrap_or_default();
        let first: String = first.chars().take(120).collect();
        let report = hub_memory::report::build(
            &hub_memory::report::Problem {
                title: format!("Agent Hub {version} no inicia en {platform}: {first}"),
                summary: "Al abrir la app apareció «Agent Hub no pudo iniciar».".to_owned(),
                error: message.to_owned(),
                environment: vec![
                    ("Versión", version.clone()),
                    (
                        "Sistema",
                        format!(
                            "{} {} ({})",
                            node_platform(),
                            self.launch.release,
                            self.launch.arch
                        ),
                    ),
                    (
                        "Empaquetada",
                        if self.launch.packaged { "sí" } else { "no" }.to_owned(),
                    ),
                ],
                details: Vec::new(),
                logs: vec![
                    ("core", core.clone()),
                    (
                        "daemon",
                        hub_memory::log::tail(&logs.join("daemon.log"), 60),
                    ),
                ],
            },
            &self.launch.home,
        );
        let mut detail = vec![message.to_owned()];
        let cause = causes(&core);
        if !cause.is_empty() {
            detail.push(String::new());
            detail.push(self.texts.text("startup.lastCoreError", &[]));
            detail.extend(cause);
        }
        detail.push(String::new());
        let path = logs.to_string_lossy();
        detail.push(self.texts.text("startup.logs", &[("path", &path)]));
        detail.push(self.texts.text("startup.reportNote", &[]));
        let title = self.texts.text("startup.title", &[]);
        let answer = self
            .surface
            .ask(Dialog {
                title: title.clone(),
                message: title,
                detail: detail.join("\n"),
                buttons: ["startup.openIssue", "startup.copyReport", "startup.close"]
                    .map(|key| self.texts.text(key, &[]))
                    .to_vec(),
                default: 0,
                cancel: 2,
            })
            .await;
        if answer <= 1 {
            self.surface.copy(&report.text);
        }
        if answer == 0 {
            self.surface.open_external(&report.url);
        }
    }

    /// Stops the daemon, synchronizes once with the clients and starts it again.
    pub async fn sync_now(&self) -> Result<(), Error> {
        let Ok(_running) = self.maintenance.try_lock() else {
            drop(self.maintenance.lock().await);
            return Ok(());
        };
        self.daemon.stop().await;
        if lock(&self.closing).forced {
            return Ok(());
        }
        let synced = self.sync_once().await;
        if !self.quitting() {
            self.daemon.start();
        }
        synced
    }

    async fn sync_once(&self) -> Result<(), Error> {
        use hub_daemon::app::{DaemonApp, Surroundings};
        use hub_daemon::config::{LoadOptions, load_config};

        let failed = |error: hub_daemon::Error| Error::Update(error.0);
        let env = self.launch.variables.clone();
        let home = self
            .variable("AGENTHUBD_HOME_DIR")
            .map_or_else(|| self.launch.home.clone(), PathBuf::from);
        let mut config = load_config(
            LoadOptions {
                control_plane_url: Some(self.base_url()),
                state_dir: Some(self.state_dir.clone()),
                home: Some(home),
                local: true,
            },
            &hub_daemon::config::System {
                env: env.as_ref(),
                home: self.launch.home.clone(),
            },
        )
        .map_err(failed)?;
        // A synchronization of the app gives up sooner than one of the CLI.
        config.request_timeout = 3.0;
        let app = DaemonApp::new(
            config,
            Surroundings {
                env,
                home: self.launch.home.clone(),
                executable: self.launch.paths.daemon_command.clone(),
            },
            1,
        );
        if DaemonState::new(&self.state_dir)
            .load_credentials()
            .is_none()
        {
            app.enroll_local(self.bootstrap.expose(), &hub_gateway::platform::host_name())
                .await
                .map_err(failed)?;
        }
        let report = app.sync_once(true, 0).await.map_err(failed)?;
        if report.bootstrap_error.is_empty() {
            Ok(())
        } else {
            Err(Error::Update(report.bootstrap_error))
        }
    }

    /// The line of the tray about the close that waits for the leaders.
    pub fn quit_status(&self) -> Option<String> {
        let view = {
            let stop = lock(&self.quit_stop);
            stop.run.as_ref()?;
            stop.view.clone()?
        };
        let (phase, remaining) = hub_stop::quit_phase(&view, crate::update::journal::now_ms());
        let time = hub_stop::countdown(remaining);
        let key = match phase {
            hub_stop::Phase::Waiting => "tray.quitWaiting",
            hub_stop::Phase::Grace => "tray.quitGrace",
            hub_stop::Phase::Forced => "tray.quitForced",
            hub_stop::Phase::Closing => "tray.quitClosing",
        };
        Some(self.texts.text(key, &[("time", &time)]))
    }

    /// A signal of the system (end of the session, SIGTERM, SIGINT): nobody is waited for.
    pub async fn force_quit(self: &Arc<Self>) {
        lock(&self.closing).forced = true;
        self.quit().await;
    }

    fn relaunch_after_quit(&self) {
        self.surface
            .relaunch(Some(update_relaunch_args(&self.launch.arguments)));
    }

    /// Ends the app after this long whatever the close is doing.
    fn deadline(&self, limit: Duration) -> JoinHandle<()> {
        let me = self.me.clone();
        tokio::spawn(async move {
            tokio::time::sleep(limit).await;
            let Some(desktop) = me.upgrade() else {
                return;
            };
            console(&format!(
                "[quit] el apagado excedió {} ms",
                limit.as_millis()
            ));
            let relaunch = {
                let mut closing = lock(&desktop.closing);
                closing.stopped = true;
                closing.relaunch || closing.install.is_some()
            };
            if relaunch {
                desktop.relaunch_after_quit();
            }
            desktop.surface.exit(1);
        })
    }

    /// A close asked by the person waits for the coordinated stop of the hub, which can be
    /// cancelled until its commit; a signal of the system does not wait.
    pub async fn quit(self: &Arc<Self>) {
        let force_windows = {
            let mut closing = lock(&self.closing);
            let arm = closing.forced && closing.forced_deadline.is_none() && !closing.stopped;
            if arm {
                closing.forced_deadline = Some(self.deadline(FORCED_QUIT_DEADLINE));
                closing.windows_may_close = true;
            }
            arm
        };
        if force_windows {
            self.surface.destroy_windows();
        }
        let (forced, ordinary) = {
            let mut closing = lock(&self.closing);
            if closing.quitting || closing.stopped {
                return;
            }
            closing.quitting = true;
            (
                closing.forced,
                closing.install.is_none() && !closing.relaunch,
            )
        };
        // The stop of an earlier close that the start is still cancelling is not to be adopted.
        if !forced && let Some(reconciling) = self.reconciling.lock().await.take() {
            let _ = tokio::time::timeout(RECONCILE_WAIT, reconciling).await;
        }
        // An update has the core already stopped by its commit.
        if ordinary && self.core.state() == State::Running {
            let decision = hub_stop::guarded_quit_stop(&self.stops, self.as_ref()).await;
            let mut closing = lock(&self.closing);
            if decision == hub_stop::QuitDecision::Cancelled && !closing.forced {
                closing.quitting = false;
                drop(closing);
                (self.log)("[quit] cierre cancelado");
                self.surface.refresh();
                return;
            }
        }
        // The coordination and its backup have deadlines of their own in the core.
        let forced = lock(&self.closing).forced;
        let deadline = (!forced).then(|| self.deadline(QUIT_DEADLINE));
        lock(&self.closing).windows_may_close = true;
        self.silent.stop();
        self.hints.stop();
        if let Some(modules) = self.modules.get() {
            if forced {
                let _ = tokio::time::timeout(FORCED_RECORDING_STOP, modules.stop_recording()).await;
            } else {
                modules.stop_recording().await;
            }
            modules.close();
        }
        self.stop_processes().await;
        let install = {
            let closing = lock(&self.closing);
            closing.install.clone().filter(|_| !closing.forced)
        };
        if let Some(update) = install {
            // An external installer starts the app again: the lock goes after the services.
            self.surface.release_single_instance();
            match self.updater.apply(&update) {
                Ok(_) => {}
                Err(error) => {
                    // The installed version stays and is opened again.
                    (self.log)(&format!(
                        "[updater] no se pudo iniciar el instalador: {error}"
                    ));
                    lock(&self.closing).relaunch = true;
                }
            }
        }
        if let Some(deadline) = deadline {
            deadline.abort();
        }
        let relaunch = {
            let mut closing = lock(&self.closing);
            if let Some(deadline) = closing.forced_deadline.take() {
                deadline.abort();
            }
            closing.stopped = true;
            closing.relaunch
        };
        // After the exchange of bundles on macOS the same path is already the new version.
        if relaunch {
            self.relaunch_after_quit();
        }
        self.surface.exit(0);
    }

    async fn stop_processes(&self) {
        if lock(&self.closing).forced {
            tokio::join!(
                self.daemon.stop_within(FORCED_STOP_GRACE),
                self.core.stop_within(FORCED_STOP_GRACE),
            );
            return;
        }
        drop(self.maintenance.lock().await);
        // The last switches go to the clients before the authority of the offline bridges stops.
        if self.core.state() == State::Running
            && let Err(error) = self.sync_now().await
        {
            console(&format!("[sync on quit] {error}"));
        }
        self.daemon.stop().await;
        self.core.stop().await;
    }
}

/// The last three lines of the log that look like a failure, without their time.
fn causes(lines: &[String]) -> Vec<String> {
    let looks = |line: &str| {
        let line = line.to_lowercase();
        ["error", "exception", "fall\u{f3}", "fallo"]
            .iter()
            .any(|word| line.contains(word))
    };
    let found: Vec<&String> = lines.iter().filter(|line| looks(line)).collect();
    found[found.len().saturating_sub(3)..]
        .iter()
        .map(|line| match line.split_once(' ') {
            Some((time, rest)) if !time.is_empty() && !time.contains(char::is_whitespace) => {
                rest.to_owned()
            }
            _ => (*line).clone(),
        })
        .collect()
}

/// The progress of a migration, of the core that runs now.
struct Progress {
    desktop: Arc<Desktop>,
    shown: Box<dyn Upgrading>,
}

impl Upgrading for Progress {
    fn show(&mut self, status: UpgradeStatus) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if Some(status.pid) != self.desktop.core.pid().map(i64::from) {
                return Ok(());
            }
            let error = status.error.clone().filter(|error| !error.is_empty());
            self.shown.show(status).await?;
            match error {
                Some(error) => self.desktop.upgrade_failure(&error).await,
                None => Ok(()),
            }
        })
    }
}

impl Quitting for Desktop {
    fn active_update(&self) -> Option<Arc<StopRun>> {
        self.application.active_stop()
    }

    fn start_quit(&self) -> Result<Arc<StopRun>, String> {
        // The reconciliation of the start keeps its own `source_id`.
        if self
            .stored_intent()
            .is_some_and(|intent| intent.reason == hub_stop::Reason::Quit)
        {
            self.store
                .clear_stop_intent()
                .map_err(|error| error.to_string())?;
        }
        let intent = stop_intent::attempt(
            self.store.as_ref(),
            stop_intent::Wanted {
                reason: hub_stop::Reason::Quit,
                strategy: None,
                transaction_id: None,
                target_version: None,
            },
        )?;
        let me = self.me.clone();
        Ok(self.application.start_stop(
            intent,
            move |view| {
                if let Some(desktop) = me.upgrade() {
                    lock(&desktop.quit_stop).view = Some(view.clone());
                    desktop.surface.refresh();
                }
            },
            None,
        ))
    }

    fn forced(&self) -> bool {
        lock(&self.closing).forced
    }

    fn core_running(&self) -> bool {
        self.core.state() == State::Running
    }

    fn clear_intent(&self) -> Result<(), String> {
        self.store
            .clear_stop_intent()
            .map_err(|error| error.to_string())
    }

    fn running(&self, run: Option<&Arc<StopRun>>) {
        let mut stop = lock(&self.quit_stop);
        stop.run = run.cloned();
        if let Some(ticker) = stop.ticker.take() {
            ticker.abort();
        }
        if run.is_some() {
            let me = self.me.clone();
            stop.ticker = Some(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(TICK).await;
                    let Some(desktop) = me.upgrade() else {
                        return;
                    };
                    desktop.surface.refresh();
                }
            }));
        } else {
            stop.view = None;
            drop(stop);
            self.surface.refresh();
        }
    }
}

impl Shell for Around {
    fn recording(&self) -> bool {
        self.0
            .upgrade()
            .and_then(|desktop| desktop.modules.get().map(|modules| modules.recording()))
            .unwrap_or(false)
    }

    fn quitting(&self) -> bool {
        self.0.upgrade().is_none_or(|desktop| desktop.quitting())
    }

    fn stop_checks(&self) {
        if let Some(desktop) = self.0.upgrade() {
            desktop.silent.stop();
            desktop.hints.stop();
        }
    }

    fn stop_daemon(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(desktop) = self.0.upgrade() {
                desktop.daemon.stop().await;
            }
        })
    }

    fn daemon_running(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|desktop| desktop.daemon.state() == State::Running)
    }

    fn session_ready(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|desktop| desktop.session_ready.load(Ordering::Acquire))
    }

    fn exit(&self) {
        if let Some(desktop) = self.0.upgrade() {
            lock(&desktop.closing).stopped = true;
            desktop.surface.exit(0);
        }
    }

    fn quit_to_install(&self, update: Downloaded) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(desktop) = self.0.upgrade() {
                lock(&desktop.closing).install = Some(update);
                desktop.quit().await;
            }
        })
    }
}

impl DrainPorts for Around {
    fn call(&self, request: Request) -> BoxFuture<'_, Result<Answer, String>> {
        Box::pin(async move {
            let desktop = self.0.upgrade().ok_or_else(|| "cerrando".to_owned())?;
            let method = if request.method == "POST" {
                Method::POST
            } else {
                Method::GET
            };
            let Answered { status, body } = desktop
                .session
                .call(Call {
                    path: request.path.to_owned(),
                    method,
                    headers: request.headers,
                    body: request.body,
                })
                .await?;
            Ok(Answer { status, body })
        })
    }

    fn core(&self) -> (Option<u32>, bool) {
        self.0.upgrade().map_or((None, false), |desktop| {
            (desktop.core.pid(), desktop.core.state() == State::Running)
        })
    }

    fn start_time(&self, pid: u32) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move { process_identity::start_time(&System, pid).await })
    }
}

impl Hints for Around {
    fn open(&self, query: String) -> BoxFuture<'_, Result<Answer, String>> {
        Box::pin(async move {
            let desktop = self.0.upgrade().ok_or_else(|| "cerrando".to_owned())?;
            let url = format!("{}/api/internal/update-hint?{query}", desktop.base_url());
            let client = crate::http::client()?;
            let request = |token: Secret| {
                client
                    .get(&url)
                    .bearer_auth(token.expose())
                    .header(DRAIN_SECRET_HEADER, desktop.drain_secret.expose())
                    .timeout(HINT_LIMIT)
                    .send()
            };
            let failed = |error: reqwest::Error| error.to_string();
            let mut response = request(desktop.session.token().await?)
                .await
                .map_err(failed)?;
            if response.status().as_u16() == 401 {
                response = request(desktop.session.renew_token().await?)
                    .await
                    .map_err(failed)?;
            }
            let status = response.status().as_u16();
            let body = response.text().await.map_err(failed)?;
            Ok(Answer { status, body })
        })
    }

    /// Another hub announced a version: it only brings the check against GitHub forward.
    fn on_hint(&self) {
        if let Some(desktop) = self.0.upgrade()
            && desktop.launch.packaged
            && desktop.store.is_enabled().unwrap_or(false)
        {
            desktop.silent.trigger("peer");
        }
    }

    fn ready(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|desktop| desktop.core.state() == State::Running && !desktop.quitting())
    }
}
