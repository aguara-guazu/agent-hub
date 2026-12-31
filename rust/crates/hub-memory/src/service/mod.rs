//! The memory from its opening to its close, and what it answers while it cannot open.

pub mod admission;
pub mod backups;
mod integrity;
mod legacy;
pub mod revisions;
pub mod setup;

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, any, array, coerced_number, object, string};
use hub_js::JsValue;
use hub_store::locks::admission_for_lock;
use hub_store::paths::{MEMORY_FILE, PREVIOUS_MEMORY_FILE, database_lock_path};
use hub_store::snapshot::{RecoveryAction, SnapshotOptions, SnapshotStore};
use hub_store::upgrade::publication_pending;
use hub_store::vault::{McpCredential, Vault};
use hub_store::{Database, DatabaseOptions, Transaction, sequences};
use tokio::task::JoinHandle;

use crate::Caller;
use crate::ai::{AiConfig, NATIVE_EMBEDDING_MODEL};
use crate::cancel::{Cancel, CancelHandle};
use crate::context::{Context, Host, Signals, Switches, SystemClock};
use crate::data::{Data, head, js, object as value, to_text};
use crate::engines::{Engines, LocalModel};
use crate::error::{Error, Result};
use crate::jobs::{Runner, Wake, Worker};
use crate::log::{Log, tail};
use crate::module::{Access, Call, Module, Request, Response, Route, Scope};
use crate::registry::{Doors, Registry};
use crate::report::{Problem, build};
use crate::sql::{count, json, one, text};
use crate::stop::Arrival;
use crate::stop::drain::Drain;
use crate::store::Store;
use admission::Admission;
use backups::Backups;
use revisions::Revisions;
use setup::Setup;

const UNAVAILABLE: &str = "La memoria local no está disponible";
/// The data of a version whose format this one does not read yet.
const OLDER_DATA: &str = "memory_older_data";
const POLL: Duration = Duration::from_secs(25);
const TIDY_AFTER: Duration = Duration::from_secs(30);

/// They belong to no module: they answer with all of them off, and while the memory cannot open.
pub const ROUTES: &[Route] = &[
    Route::new("GET", "/api/memory/status", Access::Session),
    Route::new("GET", "/api/memory/revision", Access::Session),
    Route::new("POST", "/api/memory/restore-warnings/ack", Access::Session),
    Route::new("GET", "/api/memory/jobs/:id/report", Access::Session),
    Route::new("POST", "/api/memory/call", Access::Session).body_limit(36_000_000),
];

static SINCE: LazyLock<Schema> = LazyLock::new(|| {
    let since = coerced_number().int().min(0).default(0);
    object(vec![("since", since)])
});
static ACKNOWLEDGED: LazyLock<Schema> = LazyLock::new(|| {
    let ids = array(string().min(1).max(200)).max(1000);
    object(vec![("ids", ids)]).strict()
});
static ONLY_ID: LazyLock<Schema> = LazyLock::new(|| object(vec![("id", id())]));
static CALL: LazyLock<Schema> = LazyLock::new(|| {
    let operation = string().max(100);
    object(vec![("operation", operation), ("input", any().optional())]).strict()
});

/// What the start of the app decides.
pub struct Config {
    pub directory: PathBuf,
    /// Folder of the logs.
    pub logs: PathBuf,
    pub host: Host,
    pub switches: Arc<dyn Switches>,
    pub google_redirect_url: String,
    pub snapshots: SnapshotOptions,
    pub engines: Arc<dyn Engines>,
    pub arrival: Arrival,
}

/// What the modules are built with.
pub struct Wiring {
    pub store: Store,
    pub snapshots: Arc<SnapshotStore>,
    pub admission: Arc<Admission>,
    pub backups: Arc<Backups>,
    pub drain: Arc<Drain>,
    pub arrival: Arrival,
    /// Moves when something a shared project publishes may have changed.
    pub sharing: Arc<Wake>,
}

type Build = dyn Fn(&Wiring) -> Vec<Arc<dyn Module>> + Send + Sync;

#[derive(Default)]
enum State {
    #[default]
    Waiting,
    Open(Arc<Open>),
    Closed,
}

/// The memory of a data folder. It opens with the first request that needs it.
pub struct Memory {
    config: Config,
    vault: Arc<Vault>,
    host: Arc<Host>,
    log: Arc<Log>,
    snapshots: Arc<SnapshotStore>,
    signals: Arc<Bus>,
    drain: Arc<Drain>,
    build: Box<Build>,
    current: tokio::sync::Mutex<State>,
}

/// Tells who has to look again.
struct Bus {
    jobs: Arc<Wake>,
    sharing: Arc<Wake>,
    revisions: Revisions,
    log: Log,
}

impl Signals for Bus {
    fn changed(&self, resource: &'static str) {
        self.revisions.note(resource);
    }
    fn wake_jobs(&self) {
        self.jobs.kick();
    }
    fn sharing_dirty(&self) {
        self.sharing.kick();
    }
    fn log(&self, line: &str) {
        self.log.write(line, "");
    }
}

/// What the transcriptions module downloads.
const MEDIA_MODELS: [LocalModel; 7] = [
    LocalModel::Ocr,
    LocalModel::Decoder,
    LocalModel::Vision,
    LocalModel::Audio,
    LocalModel::Speech,
    LocalModel::SpeechSmall,
    LocalModel::Diarization,
];

/// An open memory.
pub struct Open {
    pub store: Store,
    pub registry: Arc<Registry>,
    pub admission: Arc<Admission>,
    pub worker: Worker,
    pub backups: Arc<Backups>,
    pub setup: Arc<Setup>,
    engines: Arc<dyn Engines>,
    /// One change of the switches is applied at a time, in the order they arrive.
    transition: tokio::sync::Mutex<()>,
    stop: CancelHandle,
    stopping: Cancel,
    background: Mutex<Vec<JoinHandle<()>>>,
}

fn lost<T>(_: T) -> Error {
    Error::Store(hub_store::Error::rejected("worker_lost"))
}

pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(lost)?
}

/// Refuses to create a database where there is something of the person that it would hide.
fn check_files(directory: &Path, vault: &Vault) -> Result<()> {
    let entry = |name: &str| match fs::symlink_metadata(directory.join(name)) {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::from(error)),
    };
    let orphans = |name: &str| -> Result<bool> {
        for suffix in ["-wal", "-shm", "-journal"] {
            if entry(&format!("{name}{suffix}"))?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let refuse = |message: &str, code: &str| Err(ContractError::coded(503, message, code).into());
    if let Some(file) = entry(MEMORY_FILE)? {
        if !file.is_file() {
            let message = "El archivo de la memoria no es un archivo regular";
            return refuse(message, "legacy_import_conflict");
        }
        if file.len() > 0 {
            if publication_pending(directory)? {
                let message = "La actualización de tus datos está pendiente";
                return refuse(message, OLDER_DATA);
            }
            return Ok(());
        }
    }
    if orphans(MEMORY_FILE)? {
        let message = "Hay archivos auxiliares de SQLite sin su base. Se conservan: no se importa \
                       ni se restaura sobre ellos.";
        return refuse(message, "memory_aux_present");
    }
    let older = entry(PREVIOUS_MEMORY_FILE)?;
    if older.as_ref().is_some_and(|file| !file.is_file()) {
        let message = "Revisá la ubicación de la memoria anterior";
        return refuse(message, "legacy_import_conflict");
    }
    let upgrading = entry(".upgrade-v1.json")?.is_some();
    if older.is_some_and(|file| file.len() > 0) || upgrading || vault.read("database")?.is_some() {
        let message = "La memoria tiene datos de una versión anterior que todavía no se \
                       convirtieron. Se conservan sin cambios.";
        return refuse(message, OLDER_DATA);
    }
    if orphans(PREVIOUS_MEMORY_FILE)? {
        let message = "Hay archivos auxiliares de la memoria anterior.";
        return refuse(message, "memory_aux_present");
    }
    Ok(())
}

/// What a request receives while the database does not open. A code tells the interface why.
fn unopened(error: hub_store::Error) -> ContractError {
    const CODES: [&str; 3] = [
        "memory_migration_failed",
        "memory_schema_newer",
        "database_hardlink_unsupported",
    ];
    let code = error.to_string();
    match ContractError::from(Error::from(error)) {
        refused if refused.status == 503 => refused,
        _ if CODES.contains(&code.as_str()) => ContractError::coded(503, UNAVAILABLE, &code),
        _ => ContractError::new(503, "No se pudo abrir la base de memoria local"),
    }
}

/// Completes or undoes a restore that was left prepared. To be called before anything opens a
/// database of the hub.
pub fn recover_restore(directory: &Path, logs: &Path, options: &SnapshotOptions) -> Result<()> {
    let snapshots = SnapshotStore::new(directory, directory, options.clone());
    let log = Log::new(&logs.join("hub.log"));
    let recovery = snapshots.recover_at_startup()?;
    let mut logged = Vec::new();
    for warning in &recovery.warnings {
        let field = |key: &str| warning.get(key).cloned().unwrap_or(JsValue::Null);
        if field("logged_at") != JsValue::Null {
            continue;
        }
        logged.extend(crate::data::string(warning.get("id")));
        let names = [
            "id",
            "code",
            "generation",
            "database",
            "component",
            "source",
            "quarantine_path",
            "bytes",
            "sha256",
            "status",
        ];
        let fields = names.map(|name| (name, field(name)));
        log.event("backup", "restore_warning", &fields);
    }
    snapshots.mark_restore_warnings_logged(&logged)?;
    match recovery.action {
        RecoveryAction::Restored => log.event("backup", "restore_applied", &[]),
        RecoveryAction::Discarded => {
            let error = recovery.error.map_or(JsValue::Null, js);
            log.event("backup", "restore_rolled_back", &[("error", error)]);
        }
        RecoveryAction::None => {}
    }
    Ok(())
}

impl Memory {
    /// `build` makes the modules in the order in which a change of the switches reaches them.
    pub fn new(
        config: Config,
        build: impl Fn(&Wiring) -> Vec<Arc<dyn Module>> + Send + Sync + 'static,
    ) -> Self {
        let directory = &config.directory;
        let options = SnapshotOptions {
            app_version: Some(config.host.version.clone()),
            ..config.snapshots.clone()
        };
        let signals = Arc::new(Bus {
            jobs: Arc::default(),
            sharing: Arc::default(),
            revisions: Revisions::default(),
            log: Log::new(&config.logs.join("core.log")),
        });
        Self {
            vault: Arc::new(Vault::new(directory)),
            host: Arc::new(config.host.clone()),
            log: Arc::new(Log::new(&config.logs.join("hub.log"))),
            snapshots: Arc::new(SnapshotStore::new(directory, directory, options)),
            drain: Arc::new(Drain::new(Arc::new(SystemClock), signals.clone())),
            signals,
            build: Box::new(build),
            current: tokio::sync::Mutex::default(),
            config,
        }
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.config.directory
    }

    pub(crate) fn arrival(&self) -> &Arrival {
        &self.config.arrival
    }

    pub(crate) fn log(&self) -> &Log {
        &self.log
    }

    pub(crate) fn note(&self, line: &str) {
        self.signals.log(line);
    }

    /// What closes the tools for an update.
    pub fn drain(&self) -> &Arc<Drain> {
        &self.drain
    }

    /// Opens it if it is not. A failure is not kept: the next request tries again.
    pub async fn open(&self) -> Result<Arc<Open>, ContractError> {
        let mut current = self.current.lock().await;
        match &*current {
            State::Open(open) => return Ok(open.clone()),
            State::Closed => return Err(ContractError::new(503, UNAVAILABLE)),
            State::Waiting => {}
        }
        let open = self.connect().await?;
        *current = State::Open(open.clone());
        Ok(open)
    }

    /// The memory when it is open. It waits for an opening in course, and starts none.
    pub async fn opened(&self) -> Option<Arc<Open>> {
        match &*self.current.lock().await {
            State::Open(open) => Some(open.clone()),
            State::Waiting | State::Closed => None,
        }
    }

    /// Refuses while a restore waits for the hub to start again.
    pub fn check_admission(&self) -> Result<()> {
        let lock = database_lock_path(&self.config.directory.join(MEMORY_FILE))?;
        match admission_for_lock(&lock)? {
            hub_store::locks::Admission::Open => Ok(()),
            closed => Err(closed.error().into()),
        }
    }

    /// What the last restore left for the person to know.
    pub fn restore_warnings(&self) -> Result<Vec<JsValue>> {
        Ok(self.snapshots.restore_warnings()?)
    }

    /// The credential of the MCP server of the memory.
    pub fn credential(&self) -> Result<McpCredential> {
        Ok(self.vault.mcp_credential()?)
    }

    async fn connect(&self) -> Result<Arc<Open>, ContractError> {
        let (directory, vault) = (self.config.directory.clone(), self.vault.clone());
        let file = directory.join(MEMORY_FILE);
        let opened = blocking(move || {
            check_files(&directory, &vault)?;
            Ok(Database::open(&file, DatabaseOptions::default())?)
        });
        let db = opened.await.map_err(|error| match error {
            Error::Refused(error) => error,
            Error::Store(error) => unopened(error),
        })?;
        let vault = self.vault.clone();
        // A restored copy may be behind what the shared projects already saw of this computer.
        let resumed = db.write(move |sql| sequences::resume(sql, &vault)).await;
        let open = match resumed {
            Ok(()) => self.assemble(db.clone()).await,
            Err(error) => Err(Error::from(error).into()),
        };
        if open.is_err() {
            let _ = tokio::task::spawn_blocking(move || db.close()).await;
        }
        open
    }

    async fn assemble(&self, db: Database) -> Result<Arc<Open>, ContractError> {
        let context = Context {
            db,
            directory: self.config.directory.clone(),
            vault: self.vault.clone(),
            clock: Arc::new(SystemClock),
            signals: self.signals.clone(),
            switches: self.config.switches.clone(),
            host: self.host.clone(),
            log: self.log.clone(),
        };
        let store = Store::new(context.clone());
        let admission = Arc::new(Admission::new(context.clone()));
        let backups = Arc::new(Backups::new(
            store.clone(),
            self.snapshots.clone(),
            admission.clone(),
        ));
        let wiring = Wiring {
            store: store.clone(),
            snapshots: self.snapshots.clone(),
            admission,
            backups: backups.clone(),
            drain: self.drain.clone(),
            arrival: self.config.arrival.clone(),
            sharing: self.signals.sharing.clone(),
        };
        let jobs = self.signals.jobs.clone();
        let wake = jobs.clone();
        let (stop, stopping) = Cancel::pair();
        let mut modules = (self.build)(&wiring);
        modules.push(Arc::new(backups::Doors(backups.clone())));
        let setup = Arc::new(Setup::new(
            store.clone(),
            self.config.engines.clone(),
            stopping.clone(),
        ));
        modules.push(Arc::new(setup::Doors(setup.clone())));
        let registry = Registry::new(
            modules,
            Arc::new(store.clone()),
            context.switches.clone(),
            move || wake.kick(),
        );
        let registry = Arc::new(registry.map_err(|defect| {
            self.signals.log(&format!("[memory] {defect}"));
            ContractError::internal()
        })?);
        backups.watch(&registry);
        self.drain.attach(&backups).await;
        registry.prepare().await?;
        wiring.admission.forget_previous().await?;
        Ok(Arc::new(Open {
            worker: Worker::new(Runner::new(context, registry.clone()), jobs),
            store,
            registry,
            admission: wiring.admission,
            backups,
            setup,
            engines: self.config.engines.clone(),
            transition: tokio::sync::Mutex::default(),
            stop,
            stopping,
            background: Mutex::default(),
        }))
    }

    /// What the interface shows of the memory. It only fails when the hub has to start again.
    pub async fn status(&self) -> Result<JsValue, ContractError> {
        let snapshots = self.snapshots.clone();
        let warnings = blocking(move || Ok(snapshots.restore_warnings()?)).await?;
        let warnings = JsValue::Array(warnings);
        let has = |key: &str| Ok::<_, Error>(js(self.vault.has(key)?));
        let mut status = Data::new(Some(&value([
            ("ready", js(false)),
            ("state", js("unavailable")),
            ("database_configured", js(true)),
            ("google_client_configured", has("google-client")?),
            ("deepseek_configured", has("deepseek")?),
            (
                "google_redirect_url",
                js(self.config.google_redirect_url.as_str()),
            ),
            ("counts", value([])),
            ("pending_jobs", js(0)),
            ("ai", AiConfig::default().json()),
            ("warnings", warnings.clone()),
            ("restore_warnings", warnings),
        ])));
        let ready = match self.open().await {
            Ok(open) => open.status().await.map_err(ContractError::from),
            Err(error) => Err(error),
        };
        match ready {
            Ok(ready) => status.assign(&ready),
            Err(error) if error.code.as_deref() == Some("restart_required") => return Err(error),
            Err(error) => {
                if error.code.as_deref() == Some(OLDER_DATA) {
                    status.set("state", "migration_pending");
                }
                let known = error.status < 500 || error.status == 503;
                status.set("detail", if known { &error.message } else { UNAVAILABLE });
                if let Some(code) = error.code {
                    status.set("code", code);
                }
            }
        }
        Ok(status.into_value())
    }

    /// `route` is one of [`ROUTES`] or of [`update::ROUTES`](crate::stop::update::ROUTES).
    pub async fn handle(
        &self,
        route: &'static Route,
        request: Request,
        doors: &dyn Doors,
    ) -> Result<Response, ContractError> {
        if route.access == Access::Update {
            doors.update(&request).await?;
            return self.drain.answer(route, &request).await;
        }
        let actor = doors.session(&request).await?;
        let answer = match route.path {
            "/api/memory/status" => self.status().await?,
            "/api/memory/revision" => self.revision(&request).await?,
            "/api/memory/restore-warnings/ack" => self.acknowledge(&request).await?,
            "/api/memory/jobs/:id/report" => self.job_report(&request).await?,
            "/api/memory/call" => self.call(request, actor).await?,
            _ => return Err(ContractError::internal()),
        };
        Ok(Response::json(200, answer))
    }

    async fn revision(&self, request: &Request) -> Result<JsValue, ContractError> {
        let query = SINCE.parse(Some(&request.query.to_serde()))?;
        let since = query["since"].as_f64().unwrap_or_default() as u64;
        self.open().await?;
        let revisions = &self.signals.revisions;
        let moved = request.cancel.or(revisions.wait(since, POLL)).await;
        let current = moved.unwrap_or(since);
        Ok(value([
            ("revision", JsValue::Number(current as f64)),
            ("resources", js(revisions.since(since))),
        ]))
    }

    async fn acknowledge(&self, request: &Request) -> Result<JsValue, ContractError> {
        let body = ACKNOWLEDGED.parse(request.body.as_ref().map(JsValue::to_serde).as_ref())?;
        let ids = body["ids"].as_array().into_iter().flatten();
        let ids: Vec<String> = ids
            .filter_map(|id| id.as_str().map(str::to_owned))
            .collect();
        let snapshots = self.snapshots.clone();
        let acknowledged = blocking(move || Ok(snapshots.acknowledge_restore_warnings(&ids)?));
        let (now, before) = acknowledged.await?;
        Ok(value([
            ("acknowledged", js(now)),
            ("already_acknowledged", js(before)),
        ]))
    }

    async fn call(&self, request: Request, actor: String) -> Result<JsValue, ContractError> {
        let body = CALL.parse(request.body.as_ref().map(JsValue::to_serde).as_ref())?;
        let call = Call {
            operation: body["operation"].as_str().unwrap_or_default().to_owned(),
            raw: request
                .body
                .as_ref()
                .and_then(|body| body.get("input").cloned()),
            input: serde_json::Value::Null,
            caller: Caller { actor, agent: None },
            scope: Scope::default(),
            cancel: request.cancel,
        };
        self.open().await?.registry.call(call).await
    }

    /// A public text: it has neither the title nor the content of what the job was reading, which
    /// name clients and projects.
    async fn job_report(&self, request: &Request) -> Result<JsValue, ContractError> {
        let params = value([("id", request.param("id").map_or(JsValue::Null, js))]);
        ONLY_ID.parse(Some(&params.to_serde()))?;
        let job = request.param("id").unwrap_or_default().to_owned();
        let wanted = job.clone();
        let query = "SELECT * FROM jobs WHERE id=$1";
        let store = self.open().await?.store.clone();
        let row = store.read(move |sql| one(sql, query, &[wanted.into()]));
        let row = row.await?;
        check(row.is_some(), "El trabajo no existe", 404)?;
        let Some(row) = row else {
            return Err(ContractError::internal());
        };
        let [kind, state, created, updated] =
            ["kind", "state", "created_at", "updated_at"].map(|name| text(&row, name));
        let number = |name: &str| hub_js::format_number(count(Some(&row), name));
        let (attempts, limit) = (number("attempts"), number("max_attempts"));
        let error = row.text("error").unwrap_or("sin mensaje").to_owned();
        let progress = Data::new(row.json("progress").map_err(Error::from)?);
        let stage = progress.some("stage").map_or("-".to_owned(), to_text);
        let mut details = vec![
            ("Tipo", kind.clone()),
            ("Estado", state.clone()),
            ("Etapa", stage),
            ("Intentos", format!("{attempts}/{limit}")),
        ];
        if progress.truthy("provider") {
            let name = |key: &str| progress.some(key).map(to_text).unwrap_or_default();
            let model = progress
                .truthy("model")
                .then(|| format!(" / {}", name("model")));
            let provider = format!("{}{}", name("provider"), model.unwrap_or_default());
            details.push(("Proveedor", provider));
        }
        details.extend([("Creado", created), ("Actualizado", updated)]);
        let lines = tail(self.signals.log.path(), 5000);
        let last = |count: usize, part: &str| {
            let named: Vec<String> = lines
                .iter()
                .filter(|line| line.contains(part))
                .cloned()
                .collect();
            named[named.len().saturating_sub(count)..].to_vec()
        };
        let problem = Problem {
            title: format!(
                "Trabajo de memoria {kind} falló: {}",
                head(&error, 120).to_string_lossy()
            ),
            summary: format!(
                "Un trabajo de la memoria ({kind}) quedó en estado «{state}» después de \
                 {attempts} de {limit} intentos."
            ),
            error,
            environment: vec![
                ("Versión", self.host.version.clone()),
                ("Sistema", self.host.system.clone()),
            ],
            details,
            logs: vec![
                ("core, este trabajo", last(60, &job)),
                (
                    "core, cierres del bucle de trabajos",
                    last(10, "[supervisor]"),
                ),
            ],
        };
        Ok(build(&problem, &self.host.home).json())
    }

    /// Waits for what is in course. It does not open again.
    pub async fn close(&self) -> Result<(), ContractError> {
        let previous = std::mem::replace(&mut *self.current.lock().await, State::Closed);
        match previous {
            State::Open(open) => open.close().await,
            State::Waiting | State::Closed => Ok(()),
        }
    }
}

impl Open {
    /// Once the server listens: what can wait and, with `jobs`, the queue and the engines.
    pub fn start(self: &Arc<Self>, jobs: bool) {
        self.registry.start();
        let (open, stopping) = (self.clone(), self.stopping.clone());
        let tidy = tokio::spawn(async move {
            if stopping.or(tokio::time::sleep(TIDY_AFTER)).await.is_some()
                && let Err(error) = open.registry.tidy().await
            {
                let signals = &open.store.context.signals;
                signals.log(&format!("[memory] tidy: {error}"));
            }
        });
        let check = tokio::spawn(integrity::watch(self.clone(), self.stopping.clone()));
        let mut background = self
            .background
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let retire = tokio::spawn(self.backups.clone().retire(self.stopping.clone()));
        background.extend([tidy, check, retire]);
        if jobs {
            self.worker.start();
            background.push(tokio::spawn(self.setup.clone().keep()));
        }
    }

    /// To be called once the preference is stored. The jobs of a module switched off are cut at
    /// once; the rest waits for the changes before it and reads the switches as they are then.
    pub async fn modules_changed(&self, changed: ModuleId) -> Result<(), ContractError> {
        self.worker.refresh_modules();
        let _turn = self.transition.lock().await;
        self.registry.modules_changed(changed).await?;
        if !self.store.context.switches.enabled(changed) {
            self.release_models(changed).await?;
        }
        Ok(())
    }

    /// Stops the downloads of a module that is off and frees the memory of the embeddings.
    async fn release_models(&self, off: ModuleId) -> Result<(), ContractError> {
        match off {
            ModuleId::Memory => {
                self.engines.cancel(LocalModel::Embeddings).await?;
                self.engines.unload(LocalModel::Embeddings).await?;
            }
            ModuleId::Transcriptions => {
                for model in MEDIA_MODELS {
                    self.engines.cancel(model).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn counts(sql: &Transaction<'_>) -> Result<Data> {
        let setting = |key: &str| -> Result<Option<JsValue>> {
            let query = "SELECT value FROM settings WHERE key=$1";
            let row = one(sql, query, &[key.into()])?;
            Ok(row
                .map(|row| row.json("value").map(|value| value.cloned()))
                .transpose()?
                .flatten())
        };
        let mut status = Data::default();
        let failed = setting(integrity::SETTING)?;
        let failed = failed.filter(|check| check.get("state") == Some(&js("failed")));
        if let Some(failed) = failed {
            status.set("code", integrity::CODE);
            let detail = failed.get("detail").cloned().unwrap_or(JsValue::Null);
            status.put("detail".into(), detail);
        }
        let mut kinds = Data::default();
        for row in &sql.query(
            "SELECT kind,count(*) AS count FROM entities GROUP BY kind",
            &[],
        )? {
            let total = JsValue::Number(count(Some(row), "count"));
            kinds.put(text(row, "kind").as_str().into(), total);
        }
        status.put("counts".into(), kinds.into_value());
        let query = "SELECT count(*) AS count,max(synced_at) AS last_import FROM sources";
        let sources = one(sql, query, &[])?;
        let sources = sources.as_ref().map_or(Ok(JsValue::Null), json)?;
        status.put("sources".into(), sources);
        let query = "SELECT count(*) AS count FROM jobs WHERE state IN \
                     ('queued','running','waiting')";
        let pending = count(one(sql, query, &[])?.as_ref(), "count");
        status.put("pending_jobs".into(), JsValue::Number(pending));
        let worker = setting("worker")?.unwrap_or_else(|| value([]));
        status.put("worker".into(), worker);

        let mut ai = AiConfig::load(sql)?;
        let defaults = setting("ai_defaults")?;
        if let Some(defaults) = defaults {
            let is = |key: &str, text: &str| defaults.get(key) == Some(&js(text));
            let coming = is("embedding_state", "pending") || is("embedding_state", "downloading");
            if coming && is("target", NATIVE_EMBEDDING_MODEL) {
                ai.embedding_model = NATIVE_EMBEDDING_MODEL.to_owned();
                ai.embeddings_enabled = true;
            }
            status.put("defaults".into(), defaults);
        }
        status.put("ai".into(), ai.json());
        Ok(status)
    }

    async fn status(&self) -> Result<JsValue> {
        let mut status = self.store.read(Self::counts).await?;
        let mut worker = Data::new(status.get("worker"));
        let running = self.worker.status().json();
        for key in [
            "state",
            "running_jobs",
            "next_wake_at",
            "last_schedule_at",
            "last_claim_at",
            "last_error",
        ] {
            let value = running.get(key).cloned().unwrap_or(JsValue::Null);
            worker.put(key.into(), value);
        }
        status.put("worker".into(), worker.into_value());
        status.set("ready", true);
        status.set("state", "ready");
        Ok(status.into_value())
    }

    async fn close(&self) -> Result<(), ContractError> {
        self.stop.cancel();
        let background = std::mem::take(
            &mut *self
                .background
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for task in background {
            let _ = task.await;
        }
        self.worker.stop().await;
        let closed = self.registry.close().await;
        let db = self.store.context.db.clone();
        let done = tokio::task::spawn_blocking(move || db.close()).await;
        done.map_err(lost)?;
        closed
    }
}
