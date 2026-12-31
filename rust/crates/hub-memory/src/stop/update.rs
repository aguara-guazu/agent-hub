//! The requests of the desktop about an update, that are answered while the memory cannot open,
//! and what the previous process left of one.

use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::schema::{Schema, number, object, string};
use hub_js::JsValue;
use hub_store::gate::{GateOptions, GatedDatabase};
use hub_store::paths::MEMORY_FILE;
use hub_store::upgrade::publication_pending;
use serde_json::{Value, json};

use super::drain::{Drain, Lease};
use super::record;
use crate::data::js;
use crate::error::Result;
use crate::module::{Access, Request, Response, Route};
use crate::service::Memory;
use crate::service::blocking;

const ACQUIRE: &str = "/api/internal/update-drain";
const CANCEL_PENDING: &str = "/api/internal/update-drain/pending/cancel";
const CONFIRM: &str = "/api/internal/update-drain/confirm";
const COMMIT: &str = "/api/internal/update-drain/commit";
const SHUTDOWN: &str = "/api/internal/update-drain/shutdown";
const STAY: &str = "/api/internal/update-drain/shutdown/cancel";
const STATUS: &str = "/api/internal/update-drain/status";
const CANCEL: &str = "/api/internal/update-drain/cancel";

pub const ROUTES: &[Route] = &[
    Route::new("POST", ACQUIRE, Access::Update),
    Route::new("POST", CANCEL_PENDING, Access::Update),
    Route::new("POST", CONFIRM, Access::Update),
    Route::new("POST", COMMIT, Access::Update),
    Route::new("POST", SHUTDOWN, Access::Update),
    Route::new("POST", STAY, Access::Update),
    Route::new("GET", STATUS, Access::Update),
    Route::new("POST", CANCEL, Access::Update),
];

/// Between two reads of what the previous process left.
const AGAIN: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(2),
];
const BUSY: Duration = Duration::from_millis(250);
/// `SQLITE_NOTADB`.
const NOT_A_DATABASE: i32 = 26;
const APPLIED: &str = "SELECT apply_transaction_id FROM hub_stops WHERE reason='update' AND \
                       state='applied' LIMIT 1";

fn lease() -> Schema {
    object(vec![
        ("lease", string().min(1).max(100)),
        ("generation", number().int().min(0)),
    ])
}

static OWN: LazyLock<Schema> = LazyLock::new(|| lease().strict());
static WHOLE: LazyLock<Schema> = LazyLock::new(|| {
    let boot = string().min(1).max(100);
    lease().extend(vec![("boot_id", boot)]).strict()
});

fn told(status: u16, value: Value) -> Response {
    Response::json(status, js(value))
}

fn lost() -> Response {
    let reasons = json!([{ "code": "drain_lease_lost" }]);
    told(409, json!({ "ok": false, "reasons": reasons }))
}

impl Drain {
    pub(crate) async fn answer(
        self: &Arc<Self>,
        route: &'static Route,
        request: &Request,
    ) -> Result<Response, ContractError> {
        let asked = |schema: &'static LazyLock<Schema>| -> Result<Lease, ContractError> {
            let body = request.body.as_ref().map(JsValue::to_serde);
            let body = schema.parse(body.as_ref())?;
            let text = |name: &str| body[name].as_str().unwrap_or_default().to_owned();
            Ok(Lease {
                id: text("lease"),
                generation: body["generation"].as_u64().unwrap_or_default(),
                boot: text("boot_id"),
            })
        };
        Ok(match route.path {
            ACQUIRE => {
                let answer = self.acquire().await.json();
                let status = if answer["ok"] == true { 200 } else { 409 };
                told(status, answer)
            }
            CANCEL_PENDING => match self.cancel_pending().await {
                Some(reopened) => told(200, json!({ "ok": true, "reopened": reopened })),
                None => told(409, json!({ "ok": false, "reopened": false })),
            },
            CONFIRM => match self.confirm(&asked(&WHOLE)?) {
                Some(left) => told(200, json!({ "ok": true, "remaining_ms": left })),
                None => lost(),
            },
            COMMIT => {
                let lease = asked(&WHOLE)?;
                if !self.commit(&lease) && !self.is_committed(&lease) {
                    return Ok(lost());
                }
                check(self.go(), "No se pudo programar el cierre del core", 503)?;
                let own = std::process::id();
                told(
                    200,
                    json!({ "ok": true, "pid": own, "boot_id": self.boot() }),
                )
            }
            SHUTDOWN => {
                self.begin_shutdown().await;
                told(200, self.status().await)
            }
            STAY => {
                self.end_shutdown().await;
                told(200, self.status().await)
            }
            STATUS => told(200, self.status().await),
            CANCEL => {
                let lease = asked(&OWN)?;
                let cancelled = self.cancel(&lease.id, lease.generation).await;
                let message = "El drenaje no corresponde a este lease";
                let reopened = cancelled.ok_or_else(|| ContractError::new(409, message))?;
                told(200, json!({ "ok": true, "reopened": reopened }))
            }
            _ => return Err(ContractError::internal()),
        })
    }
}

/// What the file of the memory says of an update.
enum Kept {
    Nothing,
    Applied(Option<String>),
    /// The file is of a version that did not keep it: it is known once the memory opens.
    Unknown,
}

/// Reads it without opening the memory, which could be long.
fn kept(directory: &Path) -> Result<Kept> {
    let file = directory.join(MEMORY_FILE);
    let entry = std::fs::symlink_metadata(&file);
    let is_there = entry.is_ok_and(|entry| entry.is_file() && entry.len() > 0);
    // With an unfinished upgrade the memory does not open, and nothing enters it.
    if !is_there || publication_pending(directory)? {
        return Ok(Kept::Nothing);
    }
    let options = GateOptions {
        read_only: true,
        busy_timeout: BUSY,
    };
    let gated = GatedDatabase::open(&file, options)?;
    let read = || -> hub_store::Result<Kept> {
        let db = gated.connection()?;
        let table = "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='hub_stops'";
        if !db.prepare(table)?.exists([])? {
            return Ok(Kept::Unknown);
        }
        let mut statement = db.prepare(APPLIED)?;
        let mut rows = statement.query([])?;
        Ok(match rows.next()? {
            Some(row) => Kept::Applied(row.get(0)?),
            None => Kept::Nothing,
        })
    };
    match read() {
        // The memory does not open either, and the hub has to listen to say so.
        Err(error) if error.sqlite_code() == Some(NOT_A_DATABASE) => Ok(Kept::Nothing),
        read => Ok(read?),
    }
}

impl Memory {
    async fn applied(&self) -> Result<Option<String>, ContractError> {
        let directory = self.directory().to_owned();
        let applied = match blocking(move || kept(&directory)).await? {
            Kept::Nothing => return Ok(None),
            Kept::Applied(transaction) => transaction,
            Kept::Unknown => {
                let store = self.open().await?.store.clone();
                let stop = store.read(record::active).await?;
                let is_applied = |stop: &record::Stop| stop.is_update() && stop.is(&["applied"]);
                match stop.filter(is_applied) {
                    Some(stop) => stop.text("apply_transaction_id").map(str::to_owned),
                    None => return Ok(None),
                }
            }
        };
        let applied = applied.filter(|transaction| !transaction.is_empty());
        let message = "La actualización aplicada no tiene una transacción válida";
        Ok(Some(
            applied.ok_or_else(|| ContractError::new(503, message))?,
        ))
    }

    /// Closes the tools when an update started this process. To be called before anybody can enter:
    /// without knowing it, and without the word of the desktop, it is not known if they can.
    pub async fn arrive(&self) -> Result<(), ContractError> {
        let mut applied = Ok(None);
        for wait in AGAIN {
            tokio::time::sleep(wait).await;
            applied = self.applied().await;
            if applied.is_ok() {
                break;
            }
        }
        let given = self.arrival().transaction.clone();
        let applied = match applied {
            Ok(applied) => applied,
            Err(error) => {
                let cause = "startup_state_unavailable";
                let fields = [("cause", js(cause)), ("fallback", js(given.is_some()))];
                self.log().event("update_drain", cause, &fields);
                self.note(&format!(
                    "[update-drain] no se pudo leer el estado de la parada al arrancar: {error}"
                ));
                if given.is_none() {
                    return Err(error);
                }
                None
            }
        };
        if let Some(transaction) = applied.or(given) {
            self.drain().begin_startup(&transaction);
        }
        Ok(())
    }
}
