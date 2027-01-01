//! The program: what the desktop asks for in the environment, the start in its order, and the end.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hub_contracts::Secret;
use hub_gateway::platform::{asked_to_leave, exit_with_parent, host_name, system, user_name};
use hub_gateway::secrets::SecretResolver;
use hub_js::JsValue;
use hub_memory::Host;
use hub_memory::engines::Engines;
use hub_memory::log::Log;
use hub_memory::service::{self, recover_restore};
use hub_memory::stop::Arrival;
use hub_store::snapshot::SnapshotOptions;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::assembly::{self, Here, Outside};
use crate::hub::{Config, Hub};
use crate::server::Options;
use crate::server::running::{Background, Running};
use crate::upgrade;

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Without a parent nobody else ends a stop that does not end.
const ORPHAN_LIMIT: Duration = Duration::from_secs(10);
const PARENT_EVERY: Duration = Duration::from_secs(2);
/// The update that waits for the end of this process has made sure that nothing is in course.
const UPDATE_LIMIT: Duration = Duration::from_secs(5);

/// Where the logs of this process are, for the parts that only take a function.
static LOGS: OnceLock<(Log, Log)> = OnceLock::new();

/// What the desktop decides.
pub struct Settings {
    pub host: String,
    pub port: u16,
    /// File of `hub.db`.
    pub database: PathBuf,
    pub memory: PathBuf,
    pub logs: PathBuf,
    /// Recordings that the desktop keeps, to have them in the backups.
    pub recordings: Option<PathBuf>,
    pub console: Option<PathBuf>,
    pub origins: Vec<String>,
    pub session_secret: String,
    pub session_seconds: u64,
    pub oauth_directory: PathBuf,
    pub oauth_redirect_url: String,
    pub bootstrap_token: Option<Secret>,
    pub update_secret: Option<Secret>,
    pub long_poll: Duration,
    /// How often a server that did not answer is asked again. Zero is never.
    pub retry_every: Duration,
    /// Whether the jobs of the memory run.
    pub jobs: bool,
    /// Whether the catalog starts with the known servers and the skill of the hub.
    pub starter: bool,
    /// It leaves when its standard input ends.
    pub lifeline: bool,
    pub arrival: Arrival,
}

fn is_transaction(text: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
    (8..=64).contains(&text.len()) && text.bytes().all(plain)
}

/// Ends the process if it is still here after `limit`.
fn end_after(limit: Duration, code: i32) {
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        std::process::exit(code);
    });
}

/// What the environment brings that no other program has to know.
pub const SECRETS: [&str; 3] = [
    "AGENTHUB_JWT_SECRET",
    "AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN",
    "AGENTHUB_UPDATE_DRAIN_SECRET",
];

impl Settings {
    /// From the variables of the environment. One that is empty or only spaces is absent.
    pub fn read(variable: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let text = |name: &str| {
            let value = variable(name)?.trim().to_owned();
            (!value.is_empty()).then_some(value)
        };
        let needed = |name: &str| text(name).ok_or_else(|| format!("falta {name}"));
        let number = |name: &str, otherwise: u64| {
            text(name).map_or(Some(otherwise), |value| value.parse().ok())
        };
        let number = |name: &str, otherwise| {
            number(name, otherwise).ok_or_else(|| format!("{name} no es un número"))
        };
        let path = |name: &str| text(name).map(PathBuf::from);
        let secret = |name: &str| text(name).map(Secret::new);

        let host = text("AGENTHUB_HUB_HOST").unwrap_or_else(|| "127.0.0.1".to_owned());
        let port = u16::try_from(number("AGENTHUB_HUB_PORT", 8765)?);
        let port = port.map_err(|_| "AGENTHUB_HUB_PORT no es un puerto".to_owned())?;
        let database = PathBuf::from(needed("AGENTHUB_DATABASE_PATH")?);
        let folder = database.parent().unwrap_or(Path::new("")).to_owned();
        let memory = path("AGENTHUB_MEMORY_DIR").unwrap_or_else(|| folder.join("memory"));
        let origins = text("AGENTHUB_CORS_ORIGINS");
        let origins = origins.as_deref();
        let origins = origins.unwrap_or("http://localhost:5173,http://127.0.0.1:5173");
        let origins = origins.split(',').map(str::trim);
        let redirect = text("AGENTHUB_OAUTH_REDIRECT_URL");
        let transaction = text("AGENTHUB_UPDATE_TX");
        if transaction
            .as_deref()
            .is_some_and(|given| !is_transaction(given))
        {
            let message = "AGENTHUB_UPDATE_TX no es un identificador de transacción válido";
            return Err(message.to_owned());
        }
        let starter = variable("AGENTHUB_STARTER_CATALOG");
        let starter = starter.map(|value| value.trim().to_lowercase());
        Ok(Self {
            logs: path("AGENTHUB_LOG_DIR").unwrap_or_else(|| memory.join("logs")),
            recordings: path("AGENTHUB_RECORDINGS_DIR"),
            console: path("AGENTHUB_CONSOLE_DIST"),
            origins: origins
                .filter(|origin| !origin.is_empty())
                .map(str::to_owned)
                .collect(),
            session_secret: needed("AGENTHUB_JWT_SECRET")?,
            session_seconds: number("AGENTHUB_ACCESS_TOKEN_TTL_SECONDS", 12 * 60 * 60)?,
            oauth_directory: path("AGENTHUB_OAUTH_DIR").unwrap_or_else(|| folder.join("oauth")),
            oauth_redirect_url: redirect
                .unwrap_or_else(|| format!("http://{host}:{port}/api/oauth/callback")),
            bootstrap_token: secret("AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN"),
            update_secret: secret("AGENTHUB_UPDATE_DRAIN_SECRET"),
            long_poll: Duration::from_secs(number("AGENTHUB_SYNC_LONG_POLL_SECONDS", 25)?),
            retry_every: Duration::from_secs(number("AGENTHUB_PROBE_RETRY_SECONDS", 30)?),
            jobs: variable("AGENTHUB_MEMORY_WORKER").as_deref() != Some("0"),
            starter: starter
                .is_none_or(|value| !["0", "false", "no", ""].contains(&value.as_str())),
            lifeline: variable("AGENTHUB_STDIN_LIFELINE").as_deref() == Some("1"),
            arrival: Arrival {
                transaction,
                previous_stop: text("AGENTHUB_PREVIOUS_STOP_SOURCE"),
            },
            host,
            port,
            database,
            memory,
        })
    }

    fn snapshots(&self) -> SnapshotOptions {
        SnapshotOptions {
            hub_database: Some(self.database.clone()),
            desktop_recordings: self.recordings.clone(),
            app_version: Some(VERSION.to_owned()),
            ..SnapshotOptions::default()
        }
    }
}

fn note(prefix: &str, line: &str) {
    if let Some((_, core)) = LOGS.get() {
        core.write(line, prefix);
    }
}

fn detail(line: &str) {
    note("[store] ", line);
}

/// The store names the folder of the data: this process has only one.
fn event(_: &Path, component: &str, event: &str, fields: &[(&str, JsValue)]) {
    if let Some((hub, _)) = LOGS.get() {
        hub.event(component, event, fields);
    }
}

fn keep_logs(folder: &Path) {
    let logs = || {
        let named = |name| Log::new(&folder.join(name));
        (named("hub.log"), named("core.log"))
    };
    LOGS.get_or_init(logs);
    hub_store::set_log_sink(detail);
    hub_store::set_event_sink(event);
}

async fn listen(host: &str, port: u16) -> Result<TcpListener, String> {
    let listener = TcpListener::bind((host, port)).await;
    listener.map_err(|error| {
        let why = match error.kind() {
            // Without anyone there it is a port that Windows keeps for Hyper-V, WSL or Docker.
            ErrorKind::PermissionDenied => {
                "(EACCES). En Windows, revise «netsh interface ipv4 show excludedportrange \
                 protocol=tcp»."
            }
            ErrorKind::AddrInUse => "(EADDRINUSE). Otro proceso usa ese puerto.",
            _ => &format!("({error})."),
        };
        format!("no se pudo escuchar en {host}:{port} {why}")
    })
}

/// The failure to open a database of the person, with its file and what can be done about it.
fn unopened(file: &Path, why: impl std::fmt::Display) -> String {
    format!(
        "no se pudo abrir {} ({why}). Tiene tus datos: no lo borres. Revisá que ese archivo, su \
         carpeta y los que terminan en -wal y -shm tengan permiso de lectura y escritura y que \
         quede espacio en el disco. Si está dañado, cerrá Agent Hub, mové los tres archivos a otra \
         carpeta y volvé a abrir: arranca con una base vacía.",
        file.display()
    )
}

/// A failure over a folder of the data, with its path and what can be done about it.
fn unusable(folder: &Path, why: impl std::fmt::Display) -> String {
    format!(
        "{why}. Carpeta: {}. Tiene tus datos: no la borres. Revisá que sea una carpeta (un \
         archivo en su lugar se mueve a otro sitio sin borrarlo), que tenga permiso de lectura y \
         escritura y que quede espacio en el disco.",
        folder.display()
    )
}

/// Opens everything and attends. A restore that was left in the middle goes first, before anything
/// opens a database, and the data of an earlier version come next.
pub async fn start(
    settings: Settings,
    engines: Arc<dyn Engines>,
    outside: Outside,
) -> Result<Running, String> {
    let (memory, logs) = (settings.memory.clone(), settings.logs.clone());
    let snapshots = settings.snapshots();
    // Taken as data of an earlier version, it would fail and ask to try again without end.
    if std::fs::metadata(&memory).is_ok_and(|found| !found.is_dir()) {
        let why = "la memoria local no es una carpeta";
        return Err(unusable(&memory, why));
    }
    let mut listener = None;
    if upgrade::is_needed(&memory) {
        let attending = listener.insert(listen(&settings.host, settings.port).await?);
        let data = upgrade::Data {
            memory: memory.clone(),
            logs: logs.clone(),
            snapshots: snapshots.clone(),
        };
        let told = |line: &str| note("[core] ", line);
        upgrade::attend(data, settings.bootstrap_token.clone(), attending, told).await;
    }
    recover_restore(&memory, &logs, &snapshots).map_err(|error| {
        let why = format!("no se pudo completar la recuperación de respaldos: {error}");
        unusable(&memory.join("backups"), why)
    })?;
    let base = url::Url::parse(&settings.oauth_redirect_url);
    let base = base.map_err(|_| "AGENTHUB_OAUTH_REDIRECT_URL no es una dirección")?;
    let base = base.origin().ascii_serialization();
    let database = settings.database.clone();
    let remembered = memory.join(hub_store::paths::MEMORY_FILE);
    let secrets = memory.join("secrets");
    let config = Config {
        database: settings.database,
        session_secret: settings.session_secret,
        session_seconds: settings.session_seconds,
        oauth_directory: settings.oauth_directory,
        oauth_redirect_url: settings.oauth_redirect_url,
        hostname: host_name(),
        user_name: user_name(),
        long_poll: settings.long_poll,
        bootstrap_token: settings.bootstrap_token,
        update_secret: settings.update_secret,
        secrets: Arc::new(SecretResolver::default()),
        log: Arc::new(Log::new(&logs.join("core.log"))),
    };
    let arrival = settings.arrival;
    let listening = Arc::new(OnceLock::<String>::new());
    let here = Here {
        hostname: host_name(),
        base_url: base.clone(),
        origin: {
            let (listening, host) = (listening.clone(), settings.host.clone());
            let expected = format!("http://{host}:{}", settings.port);
            Arc::new(move || listening.get().unwrap_or(&expected).clone())
        },
        program: std::env::current_exe().map_err(|error| error.to_string())?,
    };
    let hub = Hub::open(config, |store, upstream| {
        let config = service::Config {
            directory: memory,
            logs,
            host: Host {
                version: VERSION.to_owned(),
                system: system(),
                home: std::env::home_dir().unwrap_or_default(),
            },
            switches: Arc::new(store.clone()),
            google_redirect_url: format!("{base}/api/memory/google/callback"),
            snapshots,
            engines,
            arrival,
        };
        assembly::memory(config, outside, upstream, here)
    });
    let hub = hub.map_err(|error| unopened(&database, error))?;
    hub.stock(settings.starter)
        .map_err(|error| unusable(&secrets, error))?;
    let arrived = hub.memory.arrive().await;
    arrived.map_err(|error| {
        format!(
            "{} Después podés restaurar un respaldo en Ajustes › Proyectos y memoria › \
             Respaldos, en «Restaurar un respaldo».",
            unopened(&remembered, error.message)
        )
    })?;
    let listener = match listener {
        Some(listener) => listener,
        None => listen(&settings.host, settings.port).await?,
    };
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    let _ = listening.set(format!("http://{address}"));
    let options = Options {
        console: settings.console.filter(|console| console.is_dir()),
        origins: settings.origins,
    };
    let own = Background {
        retry_every: settings.retry_every,
        jobs: settings.jobs,
    };
    let running = Running::start(Arc::new(hub), options, own, listener);
    running.map_err(|error| error.to_string())
}

/// Resolves when the process that started this one is gone.
async fn orphaned(lifeline: bool) {
    let (gone, told) = oneshot::channel();
    let tell = move || {
        let _ = gone.send(());
    };
    // Held to the end: dropped, it stops watching.
    let mut watch = None;
    if lifeline {
        // Read outside the runtime, that would wait for it to end.
        let read = std::thread::Builder::new().spawn(move || {
            let mut unread = [0; 1024];
            let mut input = std::io::stdin().lock();
            while !matches!(input.read(&mut unread), Ok(0) | Err(_)) {}
            tell();
        });
        if read.is_err() {
            return std::future::pending().await;
        }
    } else {
        watch = exit_with_parent(tell, PARENT_EVERY).ok();
    }
    if told.await.is_err() {
        std::future::pending::<()>().await;
    }
    drop(watch);
}

/// Attends until it is asked to leave.
pub async fn run(
    settings: Settings,
    engines: Arc<dyn Engines>,
    outside: Outside,
) -> Result<(), String> {
    keep_logs(&settings.logs);
    if let Some(why) = hub_mcp::network::unused_certificates() {
        note(
            "[core] ",
            &format!("NODE_EXTRA_CA_CERTS no se usa completo: {why}"),
        );
    }
    let lifeline = settings.lifeline;
    let leave = async {
        tokio::select! {
            () = asked_to_leave() => false,
            () = orphaned(lifeline) => true,
        }
    };
    tokio::pin!(leave);
    let running = tokio::select! {
        running = start(settings, engines, outside) => running?,
        // Nothing is half done that the next start does not finish.
        _ = &mut leave => return Ok(()),
    };
    let updated = running.left();
    let is_orphan = tokio::select! {
        is_orphan = leave => is_orphan,
        () = updated.cancelled() => {
            end_after(UPDATE_LIMIT, 0);
            // The swap goes on whatever this is.
            if let Err(error) = running.stop().await {
                note("[core] ", &format!("cierre para la actualización: {error}"));
            }
            return Ok(());
        }
    };
    if is_orphan {
        note("[core] ", "el proceso padre terminó; apagado ordenado");
        end_after(ORPHAN_LIMIT, 1);
    }
    // Whoever asks twice does not wait. The parent that is gone may have asked too.
    let again = async {
        if is_orphan {
            asked_to_leave().await;
        }
        asked_to_leave().await;
    };
    tokio::select! {
        stopped = running.stop() => stopped.map_err(|error| error.to_string()),
        () = again => Err("se pidió salir otra vez antes del cierre".to_owned()),
    }
}
