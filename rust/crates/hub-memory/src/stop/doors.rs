//! The requests of the desktop about a stop.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, object, one_of, string};
use hub_js::JsValue;
use serde_json::{Value, json};

use super::Stops;
use crate::data::js;
use crate::error::Result;
use crate::module::{Access, Call, Module, Reply, Request, Response, Route};

const REQUEST: &str = "/api/internal/hub-stop";
const STATUS: &str = "/api/internal/hub-stop/status";
const RETRY: &str = "/api/internal/hub-stop/retry";
const CANCEL: &str = "/api/internal/hub-stop/cancel";
const DRAIN: &str = "/api/internal/hub-stop/drain";
const COMMIT: &str = "/api/internal/hub-stop/commit";
const ADMIT: &str = "/api/internal/update-admit";

const ROUTES: &[Route] = &[
    Route::new("POST", REQUEST, Access::Update),
    Route::new("GET", STATUS, Access::Update),
    Route::new("POST", RETRY, Access::Update),
    Route::new("POST", CANCEL, Access::Update),
    Route::new("POST", DRAIN, Access::Update),
    Route::new("POST", COMMIT, Access::Update),
    Route::new("POST", ADMIT, Access::Update),
];

fn short() -> Schema {
    string().min(1).max(100)
}

static REQUESTED: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("source_id", id()),
        ("reason", one_of(&["update", "quit"])),
        ("target_version", short().optional()),
    ])
    .strict()
});
static ASKED: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("stop_id", id().optional())]).strict());
static ONE: LazyLock<Schema> = LazyLock::new(|| object(vec![("stop_id", id())]).strict());
static CANCELLED: LazyLock<Schema> = LazyLock::new(|| {
    let reason = string().trim().min(1).max(500);
    let reason = reason.default("cancelled_by_user");
    object(vec![("stop_id", id()), ("reason", reason)]).strict()
});
static COMMITTED: LazyLock<Schema> = LazyLock::new(|| {
    let transaction = short().optional();
    object(vec![("stop_id", id()), ("transaction_id", transaction)]).strict()
});
static ADMITTED: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("transaction_id", short()), ("boot_id", short())]).strict());

fn told(status: u16, value: Value) -> Response {
    Response::json(status, js(value))
}

impl Stops {
    async fn door(&self, route: &'static Route, request: Request) -> Result<Response> {
        let body = request.body.as_ref().map(JsValue::to_serde);
        let given = |schema: &'static LazyLock<Schema>| schema.parse(body.as_ref());
        let field = |input: &Value, name: &str| input[name].as_str().map(str::to_owned);
        let stop = |input: &Value| field(input, "stop_id").unwrap_or_default();
        let view = match route.path {
            REQUEST => {
                let input = given(&REQUESTED)?;
                let source = field(&input, "source_id").unwrap_or_default();
                let reason = match input["reason"].as_str() {
                    Some("update") => "update",
                    _ => "quit",
                };
                let version = field(&input, "target_version");
                self.request(&source, reason, version.as_deref()).await?
            }
            STATUS => {
                let input = ASKED.parse(Some(&request.query.to_serde()))?;
                let id = field(&input, "stop_id");
                match self.status(id.as_deref()).await? {
                    Some(view) => view,
                    None => Value::Null,
                }
            }
            RETRY => self.retry(&stop(&given(&ONE)?)).await?,
            CANCEL => {
                let input = given(&CANCELLED)?;
                let reason = field(&input, "reason").unwrap_or_default();
                self.cancel(&stop(&input), &reason).await?
            }
            DRAIN => {
                let answer = self.acquire(&stop(&given(&ONE)?)).await?.json();
                let status = if answer["ok"] == true { 200 } else { 409 };
                return Ok(told(status, answer));
            }
            COMMIT => {
                let input = given(&COMMITTED)?;
                let transaction = field(&input, "transaction_id");
                self.commit(&stop(&input), transaction.as_deref()).await?
            }
            ADMIT => {
                let input = given(&ADMITTED)?;
                let [transaction, boot] = ["transaction_id", "boot_id"]
                    .map(|name| field(&input, name).unwrap_or_default());
                return Ok(match self.admit(&transaction, &boot).await? {
                    Ok(()) => told(200, json!({ "admitted": true })),
                    Err(reason) => told(409, json!({ "admitted": false, "reason": reason })),
                });
            }
            _ => return Err(ContractError::internal().into()),
        };
        Ok(told(200, view))
    }
}

/// It goes before the teams: what the previous process left is settled before they start.
impl Module for Stops {
    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn call(&self, _: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Err(ContractError::internal()) })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move { Ok(self.door(route, request).await?) })
    }

    fn prepare(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(self.initialize().await?) })
    }

    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async {
            Stops::close(self).await;
            Ok(())
        })
    }
}
