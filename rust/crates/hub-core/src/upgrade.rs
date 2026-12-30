//! What the hub answers while the data of an earlier version are brought to this one. Until then
//! nothing opens its databases.
//!
//! The desktop shows it, and gives up on a process whose `revision` stays the same for a minute:
//! it only grows with work that was seen.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use hmac::{Hmac, Mac};
use hub_contracts::Secret;
use hub_gateway::platform::cpu_time;
use hub_js::{JsValue, stringify};
use hub_memory::data::{js, object};
use hub_memory::error::Error;
use hub_memory::service::recover_restore;
use hub_store::snapshot::SnapshotOptions;
use hub_store::upgrade::{needs_startup_upgrade, upgrade_memory};
use hyper::body::Incoming;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use sha2::Sha256;
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;

use crate::session::same_secret;

type Reply = hyper::Response<String>;

const EVERY: Duration = Duration::from_secs(1);
/// What a process that works uses of the processor in that time, at least.
const WORKING: Duration = Duration::from_millis(50);
/// How long the use of the processor alone proves that a phase goes on.
const WORKING_LIMIT: Duration = Duration::from_secs(9 * 60);
/// Before the person is asked, and how long the first one waits. The next one waits the double.
const RETRIES: u32 = 2;
const RETRY_AFTER: Duration = Duration::from_secs(2);
/// A request to this server is a few lines.
const PATIENCE: Duration = Duration::from_secs(10);

const FIRST: &str = "Preparando el respaldo";
const BUSY: &str = "Agent Hub está actualizando tus datos. Volvé a intentarlo en unos minutos.";

/// Where the data are.
pub struct Data {
    pub memory: PathBuf,
    pub logs: PathBuf,
    pub snapshots: SnapshotOptions,
}

struct State {
    phase: String,
    progress: u8,
    revision: u64,
    error: Option<String>,
    status: u16,
    /// The file that grows, and how it was the last time.
    work: Option<PathBuf>,
    seen: Vec<Option<(u64, Option<SystemTime>)>>,
    cpu: Duration,
    /// Until when the use of the processor counts.
    counts_until: Instant,
    /// Nothing goes on until the person asks for it.
    waits: bool,
}

struct Upgrade {
    started: Instant,
    token: Option<Secret>,
    state: Mutex<State>,
    again: Notify,
}

struct Failure {
    message: String,
    status: u16,
    /// Something that may be over by itself.
    passing: bool,
}

/// Brings the data up to date, if there is something to do. `listener` attends meanwhile.
pub async fn attend(data: Data, token: Option<Secret>, listener: &TcpListener, note: fn(&str)) {
    let upgrade = Arc::new(Upgrade {
        started: Instant::now(),
        token,
        state: Mutex::new(State {
            phase: FIRST.to_owned(),
            progress: 1,
            revision: 1,
            error: None,
            status: 503,
            work: None,
            seen: Vec::new(),
            cpu: cpu_time(),
            counts_until: Instant::now() + WORKING_LIMIT,
            waits: false,
        }),
        again: Notify::new(),
    });
    tokio::select! {
        () = upgrade.clone().serve(listener) => {}
        () = upgrade.work(Arc::new(data), note) => {}
    }
}

/// Whether `attend` has something to do. It compares no content.
#[must_use]
pub fn is_needed(memory: &Path) -> bool {
    needs_startup_upgrade(memory)
}

impl Failure {
    fn new(error: &Error) -> Self {
        let reason = error.to_string();
        let is_name = |byte: u8| byte.is_ascii_lowercase() || byte == b'_';
        let is_code = (1..=80).contains(&reason.len()) && reason.bytes().all(is_name);
        let code = if is_code {
            reason.as_str()
        } else {
            "upgrade_failed"
        };
        let space = match error {
            Error::Store(error @ hub_store::Error::Space { .. }) => error.message(),
            // SQLITE_FULL.
            Error::Store(error)
                if error.sqlite_code() == Some(13) || error.code().as_deref() == Some("ENOSPC") =>
            {
                let message = "No hay espacio suficiente. Liberá espacio y volvé a intentarlo.";
                Some(message.to_owned())
            }
            _ => None,
        };
        let status = if space.is_some() { 507 } else { 503 };
        let message = space.unwrap_or_else(|| {
            let known = match code {
                "upgrade_lock_timeout" => {
                    "Otro proceso no liberó los datos en 10 minutos. Cerrá ese proceso y elegí \
                     Reintentar."
                }
                "upgrade_proc_unavailable" => {
                    "No se pudo comprobar si tus datos están en uso. Revisá el acceso a /proc. \
                     Para identificar archivos abiertos, instalá lsof (paquete lsof)."
                }
                "upgrade_runtime_unconfirmed" => {
                    "No se pudo comprobar el acceso exclusivo a tus datos. Revisá los permisos y \
                     volvé a intentarlo."
                }
                "upgrade_legacy_busy" => {
                    "Tus datos están en uso. Cerrá el proceso que los está usando y volvé a \
                     intentarlo."
                }
                "backup_local_key_unavailable" if cfg!(target_os = "linux") => {
                    "No se pudo guardar la clave del respaldo. Revisá los permisos de tu carpeta \
                     de datos o instalá secret-tool (paquete libsecret-tools) y habilitá el \
                     servicio de secretos."
                }
                _ => {
                    return format!(
                        "No se pudieron actualizar tus datos ({code}). La base anterior se \
                         conserva."
                    );
                }
            };
            known.to_owned()
        });
        let passing = [
            "upgrade_runtime_unconfirmed",
            "upgrade_legacy_busy",
            "snapshot_cut_timeout",
            "snapshot_lock_timeout",
            "desktop_recordings_pause_unconfirmed",
        ];
        Self {
            message,
            status,
            passing: passing.contains(&code),
        }
    }
}

fn reply(status: StatusCode, value: &JsValue) -> Reply {
    let mut reply = Reply::new(stringify(value));
    *reply.status_mut() = status;
    let headers = [
        (header::CONTENT_TYPE, "application/json"),
        (header::CACHE_CONTROL, "no-store"),
        (header::CONNECTION, "close"),
    ];
    for (name, value) in headers {
        reply
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    reply
}

impl Upgrade {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn told(&self, phase: &str, progress: u8, work: Option<&Path>) {
        let mut state = self.state();
        if state.phase != phase {
            state.counts_until = Instant::now() + WORKING_LIMIT;
            phase.clone_into(&mut state.phase);
        }
        state.progress = progress;
        state.work = work.map(Path::to_path_buf);
        state.revision += 1;
    }

    /// Whether the file that is being written, or the process, did something since the last time.
    fn look(&self) {
        let mut state = self.state();
        let Some(work) = &state.work else { return };
        let seen = ["", "-wal", "-journal"].map(|suffix| {
            let mut file = work.clone().into_os_string();
            file.push(suffix);
            let info = std::fs::metadata(file).ok()?;
            Some((info.len(), info.modified().ok()))
        });
        if state.seen != seen {
            state.seen = seen.into();
            state.revision += 1;
        }
        let cpu = cpu_time();
        if cpu.saturating_sub(state.cpu) >= WORKING && Instant::now() < state.counts_until {
            state.revision += 1;
        }
        state.cpu = cpu;
    }

    async fn attempt(self: &Arc<Self>, data: Arc<Data>, note: fn(&str)) -> Result<(), Failure> {
        let (tell, ended) = oneshot::channel();
        let upgrade = self.clone();
        let work = move || {
            let report = move |phase: &str, progress: u8, work: Option<&Path>| {
                upgrade.told(phase, progress, work);
            };
            let Data {
                memory,
                logs,
                snapshots,
            } = &*data;
            let done = recover_restore(memory, logs, snapshots)
                .and_then(|()| Ok(upgrade_memory(memory, memory, snapshots, Arc::new(report))?));
            let _ = tell.send(done);
        };
        // Outside the runtime, that would wait for it at the end: what it leaves in the middle the
        // next start finishes.
        let started = std::thread::Builder::new()
            .name("upgrade".to_owned())
            .stack_size(hub_js::JSON_THREAD_STACK)
            .spawn(work);
        let cut = || Failure {
            message: "Se interrumpió la actualización. Volvé a intentarlo.".to_owned(),
            status: 503,
            passing: false,
        };
        if started.is_err() {
            return Err(cut());
        }
        tokio::pin!(ended);
        let ended = loop {
            tokio::select! {
                ended = &mut ended => break ended,
                () = tokio::time::sleep(EVERY) => self.look(),
            }
        };
        match ended {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                note(&format!("no se pudieron actualizar los datos: {error}"));
                Err(Failure::new(&error))
            }
            Err(_) => Err(cut()),
        }
    }

    async fn work(self: Arc<Self>, data: Arc<Data>, note: fn(&str)) {
        let mut retries = 0;
        while let Err(failure) = self.attempt(data.clone(), note).await {
            self.state().status = failure.status;
            if failure.passing && retries < RETRIES {
                "Esperando para volver a intentar".clone_into(&mut self.state().phase);
                tokio::time::sleep(RETRY_AFTER * 2_u32.pow(retries)).await;
                retries += 1;
            } else {
                {
                    let mut state = self.state();
                    state.error = Some(failure.message);
                    "No se completó la actualización".clone_into(&mut state.phase);
                    state.revision += 1;
                    state.waits = true;
                }
                self.again.notified().await;
                retries = 0;
            }
            let mut state = self.state();
            state.revision += 1;
            state.error = None;
            state.status = 503;
            state.progress = 1;
            FIRST.clone_into(&mut state.phase);
        }
    }

    /// The state, and that whoever tells it is the process that the desktop started.
    fn health(&self) -> JsValue {
        let state = self.state();
        #[allow(clippy::cast_precision_loss)]
        let elapsed = self.started.elapsed().as_secs() as f64;
        let progress = f64::from(state.progress);
        let remaining = if state.progress < 5 || state.error.is_some() {
            JsValue::Null
        } else {
            js((elapsed * (100.0 - progress) / progress).ceil())
        };
        #[allow(clippy::cast_precision_loss)]
        let revision = state.revision as f64;
        let upgrade = object([
            ("phase", js(state.phase.as_str())),
            ("progress", js(progress)),
            ("revision", js(revision)),
            ("elapsed", js(elapsed)),
            ("remaining", remaining),
            ("error", state.error.as_deref().map_or(JsValue::Null, js)),
            ("status", js(f64::from(state.status))),
            ("pid", js(f64::from(std::process::id()))),
        ]);
        let key = self.token.as_ref().map_or("", Secret::expose);
        let proof = Hmac::<Sha256>::new_from_slice(key.as_bytes()).map(|mut mac| {
            mac.update(stringify(&upgrade).as_bytes());
            format!("{:x}", mac.finalize().into_bytes())
        });
        object([
            ("service", js("agenthub-control-plane")),
            ("status", js("upgrading")),
            ("upgrade", upgrade),
            ("proof", js(proof.unwrap_or_default())),
        ])
    }

    /// Whether the person that owns the desktop asks to go on.
    fn is_retry(&self, request: &Request<Incoming>) -> bool {
        let given = request.headers().get(header::AUTHORIZATION);
        let given = given.and_then(|given| given.to_str().ok());
        let given = given.and_then(|given| given.strip_prefix("Bearer "));
        request.method() == Method::POST
            && request.uri() == "/api/internal/upgrade-retry"
            && given
                .zip(self.token.as_ref())
                .is_some_and(|(given, token)| same_secret(given, token.expose()))
    }

    fn answer(&self, request: &Request<Incoming>) -> Reply {
        if self.is_retry(request) && std::mem::take(&mut self.state().waits) {
            self.again.notify_one();
            let mut accepted = reply(StatusCode::ACCEPTED, &JsValue::Null);
            accepted.body_mut().clear();
            return accepted;
        }
        if request.method() == Method::GET && request.uri() == "/health" {
            return reply(StatusCode::OK, &self.health());
        }
        let state = self.state();
        let detail = state.error.as_deref().unwrap_or(BUSY);
        let status = StatusCode::from_u16(state.status);
        let status = status.unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
        let mut refused = reply(status, &object([("detail", js(detail))]));
        // The gateway waits instead of telling the agent that the hub is gone.
        for (name, value) in [
            ("retry-after", "5"),
            ("x-agenthub-draining", "1"),
            ("x-agenthub-upgrading", "1"),
        ] {
            let name = HeaderName::from_static(name);
            refused
                .headers_mut()
                .insert(name, HeaderValue::from_static(value));
        }
        refused
    }

    async fn serve(self: Arc<Self>, listener: &TcpListener) {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let upgrade = self.clone();
                        let service = service_fn(move |request| {
                            let answer = upgrade.answer(&request);
                            async move { Ok::<_, Infallible>(answer) }
                        });
                        let mut http = http1::Builder::new();
                        http.timer(TokioTimer::new()).header_read_timeout(PATIENCE);
                        let connection = http.serve_connection(TokioIo::new(stream), service);
                        connections.spawn(async move { drop(connection.await) });
                    }
                    // Without descriptors left it would fail again at once.
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                },
                Some(_) = connections.join_next() => {}
            }
        }
    }
}
