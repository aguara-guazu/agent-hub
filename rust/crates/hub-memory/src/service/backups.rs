//! Copies of everything the hub keeps, and going back to one of them.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock, Weak};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::{id, local_path};
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, boolean, object, string};
use hub_js::JsValue;
use hub_store::snapshot::{
    Barrier, CreateOptions, Listed, PrepareOptions, Receipt, Resume, SnapshotStore,
};
use hub_store::upgrade::{Action, previous_data};
use serde_json::json;
use tokio::runtime::Handle;

use super::admission::{Admission, Work};
use super::{blocking, legacy};
use crate::cancel::Cancel;
use crate::data::{js, object as value};
use crate::error::{Error, Result};
use crate::module::{Access, Body, Busy, Call, Module, Operation, Reply, Request, Response, Route};
use crate::registry::Registry;
use crate::sql::{count, one};
use crate::store::Store;

/// For the writers to stop before a copy.
const QUIET: Duration = Duration::from_secs(3);
const RETIRE_EVERY: Duration = Duration::from_secs(60 * 60);
const FULL: &str = "snapshot_insufficient_space";

static NOTHING: LazyLock<Schema> = LazyLock::new(|| object(vec![]).strict());
static RESTORE: LazyLock<Schema> = LazyLock::new(|| {
    let path = string().min(1).max(4000);
    let unsigned = boolean().optional();
    object(vec![("path", path), ("allow_unauthenticated", unsigned)]).strict()
});

static LEGACY: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("path", string().min(1).max(4000))]).strict());

const PREVIOUS: &str = "/api/memory/backups/previous";
const PREVIOUS_NOTICE: &str = "/api/memory/backups/previous/notice";
const PREVIOUS_RETIRE: &str = "/api/memory/backups/previous/retire";
static PREVIOUS_BODY: LazyLock<Schema> = LazyLock::new(|| {
    let confirmation = string().regex("^[0-9a-f]{64}$").optional();
    object(vec![("attempt", id()), ("confirmation", confirmation)]).strict()
});

const OPERATIONS: &[Operation] = &[Operation::write("export_backup").input(&NOTHING)];

const ROUTES: &[Route] = &[
    Route::new("GET", "/api/memory/backups", Access::Session),
    Route::new("POST", "/api/memory/backups", Access::Session),
    Route::new("GET", PREVIOUS, Access::Session),
    Route::new("POST", PREVIOUS_NOTICE, Access::Session),
    Route::new("POST", PREVIOUS_RETIRE, Access::Session),
    Route::new("GET", "/api/memory/backups/:id/download", Access::Session),
    Route::new("GET", "/api/memory/backups/:id", Access::Session),
    Route::new("POST", "/api/memory/restore", Access::Session),
    Route::new("POST", "/api/memory/restore/legacy", Access::Session),
];

pub struct Backups {
    store: Store,
    snapshots: Arc<SnapshotStore>,
    admission: Arc<Admission>,
    /// It holds this one among its modules.
    registry: OnceLock<Weak<Registry>>,
}

/// The two ways in which a disk tells it is full.
fn is_full(error: &hub_store::Error) -> bool {
    let told = || {
        let message = error.to_string().to_ascii_lowercase();
        message.contains("database or disk is full")
    };
    matches!(error, hub_store::Error::Space { .. })
        || error.code().as_deref() == Some("ENOSPC")
        || told()
}

/// What the interface tells of the data of an earlier version that could not be read or removed.
fn not_retired(error: &hub_store::Error) -> ContractError {
    let cause = error.code().unwrap_or_else(|| error.to_string());
    let (status, message, code) = match cause.as_str() {
        "upgrade_legacy_busy" => (
            409,
            "La base de 0.15 está en uso. Cerrá la versión anterior y volvé a intentarlo.",
            "upgrade_legacy_busy",
        ),
        "upgrade_attempt_changed" => (
            409,
            "El respaldo cambió. Volvé a revisar los datos actualizados.",
            "upgrade_attempt_changed",
        ),
        "ENOSPC" | "EDQUOT" => (
            507,
            "Falta espacio en el disco. Liberá espacio y volvé a intentarlo.",
            "upgrade_disk_full",
        ),
        "EPERM" | "EACCES" | "EROFS" => (
            403,
            "Revisá los permisos de la carpeta de datos.",
            "upgrade_permission_denied",
        ),
        "EIO" => (
            500,
            "Falló el acceso al disco. Revisá la unidad y volvé a intentarlo.",
            "upgrade_disk_io",
        ),
        "upgrade_retirement_blocked" => (
            409,
            "Hay una migración o restauración pendiente. Reiniciá Agent Hub.",
            "upgrade_retirement_blocked",
        ),
        "upgrade_runtime_unconfirmed" | "upgrade_proc_unavailable" => (
            409,
            "No se pudo comprobar el acceso exclusivo a la base. Revisá los permisos.",
            "upgrade_access_unknown",
        ),
        "upgrade_source_changed" | "upgrade_cleanup_changed" => (
            409,
            "Los datos cambiaron. Reiniciá Agent Hub para volver a comprobarlos.",
            "upgrade_data_changed",
        ),
        _ => (
            409,
            "No se pudo verificar el respaldo. Revisá los archivos y volvé a intentarlo.",
            "upgrade_backup_unavailable",
        ),
    };
    ContractError::coded(status, message, code)
}

fn not_copied(error: Error) -> Error {
    match error {
        Error::Store(error) if is_full(&error) => {
            let message = error.message().or_else(|| {
                let unknown = hub_store::Error::Space { missing_mib: None };
                unknown.message()
            });
            ContractError::coded(507, message.unwrap_or_default(), FULL).into()
        }
        error => error,
    }
}

fn not_restored(error: Error) -> Error {
    let error = match error {
        Error::Refused(_) => return error,
        Error::Store(error) => error,
    };
    let (cause, code) = (error.to_string(), error.code().unwrap_or_default());
    let is = |known: &str| cause == known;
    let of_key = |cause: &str| {
        let store = cause.strip_prefix("backup_").is_some_and(|rest| {
            let stores = ["auth_key_", "keychain_", "local_key_"];
            stores.iter().any(|store| rest.starts_with(store))
        });
        store || cause.starts_with("snapshot_auth_key_")
    };
    let (status, message, code) = if is(FULL) || is_full(&error) {
        let message = "No hay espacio suficiente para restaurar el respaldo. Liberá espacio y \
                       volvé a intentarlo.";
        (507, message, FULL)
    } else if is("snapshot_auth_confirmation_required") {
        let message = "No hay una clave local para comprobar el origen del respaldo.";
        (409, message, "snapshot_auth_confirmation_required")
    } else if is("snapshot_auth_invalid") {
        let message = "La firma del respaldo no coincide con las claves de este equipo. Elegí \
                       otro respaldo.";
        (422, message, "snapshot_auth_invalid")
    } else if of_key(&cause) {
        let message = "No se pudo acceder a la clave del respaldo. Revisá el acceso al llavero y \
                       volvé a intentarlo.";
        (503, message, "snapshot_auth_key_unavailable")
    } else if is("snapshot_restore_pending") {
        let message = "Ya hay una restauración pendiente. Reiniciá Agent Hub para completarla.";
        (409, message, "snapshot_restore_pending")
    } else if is("snapshot_lock_timeout") || cause.ends_with("_busy") || code == "EBUSY" {
        let message = "Los datos están en uso. Esperá unos segundos y volvé a intentarlo.";
        (409, message, "snapshot_restore_busy")
    } else if ["ENOENT", "ENOTDIR"].contains(&code.as_str()) {
        let message = "No se encontró el archivo del respaldo. Revisá la ruta.";
        (404, message, "snapshot_not_found")
    } else if ["EACCES", "EPERM", "EROFS"].contains(&code.as_str()) {
        let message = "Revisá los permisos de lectura del respaldo y de escritura de la carpeta \
                       de datos.";
        (403, message, "snapshot_access_denied")
    } else if is("snapshot_entry_too_large") || is("snapshot_too_large") {
        let message = "El respaldo supera el tamaño que se puede restaurar.";
        (422, message, "snapshot_too_large")
    } else if cause.starts_with("snapshot_")
        || matches!(error, hub_store::Error::Js(_))
        || ["EISDIR", "Z_DATA_ERROR"].contains(&code.as_str())
    {
        let message = "El respaldo está dañado o tiene un formato incompatible. Elegí otro \
                       archivo .ahb.";
        (422, message, "snapshot_invalid")
    } else {
        return error.into();
    };
    let transient = ["snapshot_auth_key_unavailable", "snapshot_restore_busy"].contains(&code);
    let refused = ContractError::coded(status, message, code);
    ContractError {
        transient,
        ..refused
    }
    .into()
}

/// The path of a copy that the person gives, with the rest of what they ask.
fn copy_of(schema: &Schema, body: Option<&JsValue>) -> Result<(serde_json::Value, PathBuf)> {
    let input = schema.parse(body.map(JsValue::to_serde).as_ref());
    let input = input.map_err(ContractError::from)?;
    let message = "La ruta del respaldo debe ser absoluta";
    let path = input["path"].as_str().unwrap_or_default();
    let path = local_path(path, message, cfg!(windows))?;
    Ok((input, path.into()))
}

fn path_text(path: &Path) -> JsValue {
    js(path.to_string_lossy().as_ref())
}

#[allow(clippy::cast_precision_loss)]
fn bytes(size: u64) -> JsValue {
    JsValue::Number(size as f64)
}

fn receipt(made: &Receipt) -> JsValue {
    let retention = &made.retention;
    let moved = retention.quarantined.iter().map(|path| path_text(path));
    let created = js(made.created_at.as_str());
    value([
        ("id", js(made.id.as_str())),
        ("snapshot_id", js(made.id.as_str())),
        ("generation", js(made.generation.as_str())),
        ("path", path_text(&made.path)),
        (
            "download_url",
            js(format!("/api/memory/backups/{}/download", made.id)),
        ),
        ("bytes", bytes(made.bytes)),
        ("created_at", created.clone()),
        ("exported_at", created),
        ("includes_credentials", js(false)),
        ("compression", js(made.compression.name())),
        ("databases", made.databases.clone()),
        ("counts", made.counts.clone()),
        (
            "retention",
            value([
                ("kept", js(retention.kept)),
                ("removed", js(retention.removed.clone())),
                ("bytes", bytes(retention.bytes)),
                ("cap", bytes(retention.cap)),
                ("excess", bytes(retention.excess)),
                ("errors", js(retention.errors.clone())),
                ("quarantined", JsValue::Array(moved.collect())),
            ]),
        ),
    ])
}

fn listed(item: &Listed) -> JsValue {
    value([
        ("id", js(item.id.as_str())),
        ("path", path_text(&item.path)),
        ("bytes", bytes(item.bytes)),
        ("created_at", js(item.created_at.as_str())),
        ("header_valid", js(item.header_valid)),
        ("verified", js(item.verified)),
    ])
}

fn attachment(path: PathBuf, kind: &str, name: String) -> Response {
    let file = Response {
        status: 200,
        headers: Vec::new(),
        body: Body::File(path),
    };
    let named = format!("attachment; filename=\"{name}\"");
    file.header("Content-Type", kind)
        .header("Content-Disposition", named)
}

impl Backups {
    pub fn new(store: Store, snapshots: Arc<SnapshotStore>, admission: Arc<Admission>) -> Self {
        Self {
            store,
            snapshots,
            admission,
            registry: OnceLock::new(),
        }
    }

    /// The modules that stop while a copy is made. To be called once.
    pub fn watch(&self, registry: &Arc<Registry>) {
        let _ = self.registry.set(Arc::downgrade(registry));
    }

    pub(crate) fn admission(&self) -> &Arc<Admission> {
        &self.admission
    }

    fn registry(&self) -> Result<Arc<Registry>> {
        let registry = self.registry.get().and_then(Weak::upgrade);
        Ok(registry.ok_or_else(ContractError::internal)?)
    }

    /// What a stop would lose or repeat, without the short work of `except`.
    pub async fn busy(&self, except: Option<Work>) -> Result<Busy> {
        let query = "SELECT count(*) AS count FROM jobs WHERE state='running'";
        let jobs = self.store.read(|sql| one(sql, query, &[])).await?;
        let mut busy = self.registry()?.busy().await?;
        busy.work += count(jobs.as_ref(), "count") as usize;
        busy.work += self.admission.active_except(except);
        Ok(busy)
    }

    /// Returns what [`Backups::resume`] needs once nobody writes.
    async fn pause(&self, fleet_too: bool) -> Result<String> {
        let token = self.admission.close().await?;
        let quiet = async {
            self.registry()?.pause().await?;
            loop {
                let busy = self.busy(Some(Work::Backup)).await?;
                if busy.work == 0 && (busy.fleet == 0 || !fleet_too) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let failed = match tokio::time::timeout(QUIET, quiet).await {
            Ok(Ok(())) => return Ok(token),
            Ok(Err(error)) => error,
            Err(_) => Error::Store(hub_store::Error::rejected("backup_barrier_timeout")),
        };
        self.resume(&token).await;
        Err(failed)
    }

    async fn resume(&self, token: &str) {
        let resumed = match self.registry() {
            Ok(registry) => registry.resume().await.map_err(Error::from),
            Err(error) => Err(error),
        };
        let reopened = self.admission.reopen(token).await;
        if let Err(error) = resumed.and(reopened) {
            let signals = &self.store.context.signals;
            signals.log(&format!("[memory] resume: {error}"));
        }
    }

    /// Copies every database and file of the hub while nobody writes. `fleet_too` also asks that
    /// no agent of the fleet be alive.
    pub async fn create(
        self: &Arc<Self>,
        reason: Option<String>,
        fleet_too: bool,
    ) -> Result<Receipt> {
        let _permit = self.admission.enter(Work::Backup)?;
        let made = self.make(reason, fleet_too, Cancel::never()).await;
        made.map_err(not_copied)
    }

    /// Before the hub stops, with the agents alive. Its id.
    pub(crate) async fn for_stop(
        self: &Arc<Self>,
        reason: Option<&str>,
        cancelled: Cancel,
    ) -> Result<String> {
        let made = self.make(reason.map(str::to_owned), false, cancelled);
        Ok(made.await?.id)
    }

    /// Nobody waits for one that was cancelled before the writers stopped.
    async fn make(
        self: &Arc<Self>,
        reason: Option<String>,
        fleet_too: bool,
        cancelled: Cancel,
    ) -> Result<Receipt> {
        let (own, runtime) = (self.clone(), Handle::current());
        blocking(move || {
            let barrier: Barrier<'_> = Box::new(|| {
                if cancelled.is_cancelled() {
                    return Err(hub_store::Error::rejected("backup_cancelled"));
                }
                let paused = runtime.block_on(own.pause(fleet_too));
                let token = paused.map_err(|error| match error {
                    Error::Store(error) => error,
                    Error::Refused(error) => hub_store::Error::Rejected {
                        code: error.code.unwrap_or(error.message),
                        status: error.status,
                    },
                })?;
                let (own, runtime) = (own.clone(), runtime.clone());
                let resume: Resume = Box::new(move || runtime.block_on(own.resume(&token)));
                Ok(resume)
            });
            let options = CreateOptions {
                barrier: Some(barrier),
                originals: Some(&own.store.context.db),
                reason: reason.as_deref(),
            };
            Ok(own.snapshots.create(options)?)
        })
        .await
    }

    /// The copy `id` is the one to go back to if the update fails.
    pub(crate) async fn confirm_update(&self, id: String) -> Result<()> {
        let snapshots = self.snapshots.clone();
        blocking(move || Ok(snapshots.confirm_update(&id)?)).await
    }

    async fn list(&self) -> Result<Vec<Listed>> {
        let snapshots = self.snapshots.clone();
        blocking(move || Ok(snapshots.list()?)).await
    }

    /// Leaves a copy ready for the next start to put it in place.
    async fn restore(&self, body: Option<&JsValue>) -> Result<JsValue> {
        let _permit = self.admission.enter(Work::Backup)?;
        let (input, path) = copy_of(&RESTORE, body)?;
        let allow_unauthenticated = input["allow_unauthenticated"] == true;
        let snapshots = self.snapshots.clone();
        let prepared = blocking(move || {
            let options = PrepareOptions {
                allow_unauthenticated,
                ..PrepareOptions::default()
            };
            Ok(snapshots.prepare_restore(&path, options)?)
        });
        let prepared = prepared.await.map_err(not_restored)?;
        Ok(value([
            ("restart_required", js(true)),
            ("generation", js(prepared.generation.as_str())),
            ("staging", path_text(&prepared.staging)),
        ]))
    }

    /// The data of the version before 1.0, that stay for a while.
    async fn previous(&self, action: Action) -> Result<JsValue> {
        let _permit = self.admission.enter(Work::Backup)?;
        if !self.store.context.switches.enabled(ModuleId::Memory) {
            let message = "Módulo desactivado en Ajustes";
            return Err(ContractError::coded(409, message, "module_disabled").into());
        }
        let directory = self.store.context.directory.clone();
        let state = blocking(move || Ok(previous_data(&directory, &action)));
        let state = state.await?.map_err(|error| not_retired(&error))?;
        Ok(value([("backup", state.unwrap_or(JsValue::Null))]))
    }

    /// Removes the data of the version before 1.0 on their date.
    pub(super) async fn retire(self: Arc<Self>, stopping: Cancel) {
        loop {
            if self.store.context.switches.enabled(ModuleId::Memory)
                && self.previous(Action::Automatic).await.is_err()
            {
                let log = &self.store.context.log;
                log.event("upgrade", "retirement_deferred", &[]);
            }
            if stopping
                .or(tokio::time::sleep(RETIRE_EVERY))
                .await
                .is_none()
            {
                return;
            }
        }
    }

    async fn route(self: &Arc<Self>, route: &'static Route, request: Request) -> Result<Response> {
        let backup = || -> Result<String> {
            let backup = request.param("id").unwrap_or_default();
            id().parse(Some(&json!(backup)))
                .map_err(ContractError::from)?;
            Ok(backup.to_owned())
        };
        Ok(match (route.method, route.path) {
            ("GET", "/api/memory/backups") => {
                let items = self.list().await?;
                Response::json(200, JsValue::Array(items.iter().map(listed).collect()))
            }
            ("POST", "/api/memory/backups") => {
                Response::json(200, receipt(&self.create(None, true).await?))
            }
            ("GET", PREVIOUS) => Response::json(200, self.previous(Action::Status).await?),
            ("POST", PREVIOUS_NOTICE | PREVIOUS_RETIRE) => {
                let body = request.body.as_ref().map(JsValue::to_serde);
                let body = PREVIOUS_BODY.parse(body.as_ref())?;
                let field = |name: &str| body[name].as_str().map(str::to_owned);
                let attempt = field("attempt").unwrap_or_default();
                let action = if route.path == PREVIOUS_NOTICE {
                    Action::Notice { attempt }
                } else {
                    Action::Retire {
                        attempt,
                        confirmation: field("confirmation"),
                    }
                };
                Response::json(200, self.previous(action).await?)
            }
            ("GET", "/api/memory/backups/:id/download") => {
                let backup = backup()?;
                let items = self.list().await?;
                let item = items.into_iter().find(|item| item.id == backup);
                check(item.is_some(), "Respaldo inexistente", 404)?;
                let path = item.map(|item| item.path).unwrap_or_default();
                let name = format!("agenthub-snapshot-{backup}.ahb");
                attachment(path, "application/octet-stream", name)
            }
            // One that a version before 0.17 left as text.
            ("GET", "/api/memory/backups/:id") => {
                let backup = backup()?;
                let folder = self.store.context.directory.join("backups");
                let path = folder.join(format!("{backup}.json"));
                if !path.is_file() {
                    return Err(ContractError::internal().into());
                }
                let name = format!("agenthub-memory-{backup}.json");
                attachment(path, "application/json", name)
            }
            ("POST", "/api/memory/restore") => {
                Response::json(200, self.restore(request.body.as_ref()).await?)
            }
            ("POST", "/api/memory/restore/legacy") => {
                let _permit = self.admission.enter(Work::Backup)?;
                let (_, path) = copy_of(&LEGACY, request.body.as_ref())?;
                Response::json(200, legacy::import(&self.store, path).await?)
            }
            _ => return Err(ContractError::internal().into()),
        })
    }
}

/// The part of the backups that is asked for from outside.
pub struct Doors(pub Arc<Backups>);

impl Module for Doors {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn call(&self, _call: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(receipt(&self.0.create(None, true).await?)) })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move { Ok(self.0.route(route, request).await?) })
    }
}
