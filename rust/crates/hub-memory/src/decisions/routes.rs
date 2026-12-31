//! The routes of the person over the decisions of a run, its deliveries and its actions. They check
//! the shape and translate the refusals; the effects of the core do the rest. Nothing they answer
//! holds the approval code.

use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::error::parse;
use hub_contracts::memory::id;
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, array, number, object, string};
use hub_js::JsValue;
use serde_json::{Value, json};

use crate::data::{js, object as answered};
use crate::error::{Error, Result};
use crate::module::{Reply, Request, Response, Route};
use crate::schedules::contract::{Availabilities, Availability, DeliveryReceipt};
use crate::sql;
use crate::store::Store;

/// Why an operation over a decision did not happen.
#[derive(Debug)]
pub enum DecisionFailure {
    /// A status and a code the app tells apart.
    Refused(u16, &'static str),
    Failed(Error),
}

impl From<Error> for DecisionFailure {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// A delivery to be made again.
#[derive(Clone, Debug)]
pub struct Redelivery {
    pub delivery_id: String,
    pub run_id: String,
    pub artifact_id: String,
    pub target: String,
    /// The attempts it had.
    pub generation: f64,
}

/// What happens to the row of a delivery.
#[derive(Clone, Debug)]
pub enum DeliveryChange {
    Sending {
        attempts: i64,
    },
    /// The delivery was cut: whether it arrived is unknown.
    Cut,
    Done(DeliveryReceipt),
}

/// What the routes ask of the effects of the core.
pub trait DecisionEffects: Send + Sync {
    fn view<'a>(&'a self, run_id: &'a str) -> Reply<'a, Option<JsValue>, DecisionFailure>;

    /// `digest` is the one of what was shown; a rejection has none.
    fn decide<'a>(
        &'a self,
        run_id: &'a str,
        approve: bool,
        ordinals: Vec<i64>,
        digest: Option<String>,
    ) -> Reply<'a, JsValue, DecisionFailure>;

    fn revise<'a>(
        &'a self,
        run_id: &'a str,
        ordinal: i64,
        seconds: f64,
    ) -> Reply<'a, JsValue, DecisionFailure>;

    fn repropose<'a>(&'a self, run_id: &'a str) -> Reply<'a, JsValue, DecisionFailure>;

    /// `integration` is `gmail` or `slack`.
    fn release_delivery<'a>(
        &'a self,
        run_id: &'a str,
        integration: &'a str,
    ) -> Reply<'a, usize, DecisionFailure>;

    fn available(&self) -> Reply<'_, Availabilities, Error>;

    fn execute_delivery(&self, delivery: Redelivery) -> Reply<'_, DeliveryReceipt, Error>;

    /// Reads the remote system only. The receipt, as it is answered.
    fn reconcile<'a>(&'a self, intent_id: &'a str) -> Reply<'a, JsValue, Error>;

    fn set_delivery<'a>(&'a self, id: &'a str, change: DeliveryChange) -> Reply<'a, (), Error>;
}

pub const VIEW: &str = "/api/memory/schedules/runs/:runId/decision";
pub const APPROVE: &str = "/api/memory/schedules/runs/:runId/approve";
pub const REJECT: &str = "/api/memory/schedules/runs/:runId/reject";
pub const REVISE: &str = "/api/memory/schedules/runs/:runId/revise";
pub const REPROPOSE: &str = "/api/memory/schedules/runs/:runId/repropose";
pub const RETRY: &str = "/api/memory/schedules/deliveries/:id/retry";
pub const RECONCILE: &str = "/api/memory/schedules/actions/:intentId/reconcile";
pub const CHANNELS: &str = "/api/memory/schedules/delivery-channels";

/// Whether a path is one of these routes.
pub fn serves(path: &str) -> bool {
    [
        VIEW, APPROVE, REJECT, REVISE, REPROPOSE, RETRY, RECONCILE, CHANNELS,
    ]
    .contains(&path)
}

/// The channels of the person's own accounts.
const CHANNEL_TARGETS: [&str; 2] = ["gmail_self", "slack_self"];

fn strict(fields: Vec<(&'static str, Schema)>) -> Schema {
    object(fields).strict()
}

fn ordinals() -> Schema {
    array(number().int().min(1).max(99)).min(1).max(99)
}

fn half_hours(value: &Value) -> std::result::Result<bool, &'static str> {
    Ok(value
        .as_f64()
        .is_some_and(|seconds| seconds % 1800.0 == 0.0))
}

static RUN: LazyLock<Schema> = LazyLock::new(|| strict(vec![("runId", id())]));
static DELIVERY: LazyLock<Schema> = LazyLock::new(|| strict(vec![("id", id())]));
static INTENT: LazyLock<Schema> = LazyLock::new(|| strict(vec![("intentId", id())]));
static APPROVAL: LazyLock<Schema> = LazyLock::new(|| {
    strict(vec![
        ("ordinals", ordinals()),
        ("digest", string().regex(r"^[0-9a-f]{64}$")),
    ])
});
static REJECTION: LazyLock<Schema> = LazyLock::new(|| strict(vec![("ordinals", ordinals())]));
static REVISION: LazyLock<Schema> = LazyLock::new(|| {
    let seconds = number().int().min(1800).max(86_400);
    let message = "seconds debe ser múltiplo de 1800";
    strict(vec![
        ("ordinal", number().int().min(1).max(99)),
        ("seconds", seconds.refine_with(half_hours, message)),
    ])
});
static EMPTY: LazyLock<Schema> = LazyLock::new(|| strict(Vec::new()));
fn refused(status: u16, message: &str, code: &str) -> Error {
    Error::Refused(ContractError::coded(status, message, code))
}

fn coded(status: u16, code: &str) -> Error {
    refused(status, code, code)
}

fn translated(failure: DecisionFailure) -> Error {
    match failure {
        DecisionFailure::Refused(status, code) => coded(status, code),
        DecisionFailure::Failed(error) => error,
    }
}

fn param(request: &Request, schema: &Schema, name: &str) -> Result<String> {
    let params = request
        .params
        .iter()
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect();
    let input: Value = parse(schema, Some(&Value::Object(params)))?;
    Ok(input[name].as_str().unwrap_or_default().to_owned())
}

fn body(request: &Request, schema: &Schema) -> Result<Value> {
    let body = request.body.as_ref().map(JsValue::to_serde);
    Ok(parse(schema, body.as_ref())?)
}

/// A request with nothing to say may come without a body.
fn nothing(request: &Request) -> Result<()> {
    let sent = match &request.body {
        None | Some(JsValue::Null) => json!({}),
        Some(body) => body.to_serde(),
    };
    let _: Value = parse(&EMPTY, Some(&sent))?;
    Ok(())
}

/// An object whose fields are not all there every time.
fn listed(entries: Vec<(&'static str, JsValue)>) -> JsValue {
    let entries = entries.into_iter();
    JsValue::Object(entries.map(|(name, value)| (name.into(), value)).collect())
}

fn selection(input: &Value) -> Vec<i64> {
    let ordinals = input["ordinals"].as_array().into_iter().flatten();
    ordinals.filter_map(Value::as_i64).collect()
}

struct Row {
    id: String,
    run_id: String,
    target: String,
    state: String,
    attempts: i64,
    artifact_id: String,
}

fn integration(target: &str) -> &'static str {
    if target == "gmail_self" {
        "gmail"
    } else {
        "slack"
    }
}

fn channel(available: Option<&Availability>) -> Vec<(&'static str, JsValue)> {
    let mut entry = vec![
        ("channel", js("gmail")),
        (
            "available",
            JsValue::Bool(available.is_some_and(|one| one.available)),
        ),
    ];
    match available {
        None => entry.push(("reason", js("not_connected"))),
        Some(one) => {
            if let Some(reason) = &one.reason {
                entry.push(("reason", js(reason.as_str())));
            }
            if let Some(destination) = &one.destination {
                entry.push(("destination", js(destination.as_str())));
            }
        }
    }
    entry
}

pub struct DecisionRoutes<'a> {
    pub store: &'a Store,
    /// Without them nothing can be decided, delivered or reconciled.
    pub effects: Option<&'a Arc<dyn DecisionEffects>>,
}

impl DecisionRoutes<'_> {
    fn reviewing(&self) -> Result<&Arc<dyn DecisionEffects>> {
        self.effects.ok_or_else(|| {
            let message = "Las decisiones no están disponibles en este servicio.";
            refused(503, message, "decisions_unavailable")
        })
    }

    fn automations(&self) -> bool {
        self.store.context.switches.enabled(ModuleId::Schedules)
    }

    async fn rows(&self, column: &'static str, value: String) -> Result<Vec<Row>> {
        let query = format!(
            "SELECT d.id, d.run_id, d.target, d.state, d.attempts, a.id AS artifact_id FROM \
             schedule_deliveries d JOIN schedule_artifacts a ON a.run_id = d.run_id WHERE \
             d.{column} = $1"
        );
        sql::write(&self.store.context.db, move |sql| {
            let rows = sql.query(&query, &[value.as_str().into()])?;
            Ok(rows
                .iter()
                .map(|row| Row {
                    id: sql::text(row, "id"),
                    run_id: sql::text(row, "run_id"),
                    target: sql::text(row, "target"),
                    state: sql::text(row, "state"),
                    attempts: row.number("attempts").unwrap_or_default() as i64,
                    artifact_id: sql::text(row, "artifact_id"),
                })
                .collect())
        })
        .await
    }

    /// A new delivery through the person's own channel; what comes of it stays in its row. The
    /// answer is its state and the code of its error.
    async fn send_again(
        &self,
        effects: &Arc<dyn DecisionEffects>,
        row: &Row,
    ) -> Result<(String, Option<String>)> {
        let attempts = row.attempts + 1;
        let sending = DeliveryChange::Sending { attempts };
        effects.set_delivery(&row.id, sending).await?;
        let delivery = Redelivery {
            delivery_id: row.id.clone(),
            run_id: row.run_id.clone(),
            artifact_id: row.artifact_id.clone(),
            target: row.target.clone(),
            generation: row.attempts as f64,
        };
        let Ok(receipt) = effects.execute_delivery(delivery).await else {
            effects.set_delivery(&row.id, DeliveryChange::Cut).await?;
            return Ok(("uncertain".to_owned(), Some("retry_failed".to_owned())));
        };
        let told = (receipt.state.clone(), receipt.error_code.clone());
        let done = DeliveryChange::Done(receipt);
        effects.set_delivery(&row.id, done).await?;
        Ok(told)
    }

    /// What was sent of a run goes again, with the code of its new request. A channel that fails
    /// does not stop the others.
    async fn redeliver(&self, run_id: &str) -> Result<JsValue> {
        let mut results = Vec::new();
        let effects = self.effects.filter(|_| self.automations());
        if let Some(effects) = effects {
            let rows = self.rows("run_id", run_id.to_owned()).await;
            for row in rows.unwrap_or_default() {
                if !CHANNEL_TARGETS.contains(&row.target.as_str()) || row.state != "sent" {
                    continue;
                }
                let (state, code) = self.send_again(effects, &row).await?;
                let mut result = vec![("target", js(row.target.as_str())), ("state", js(state))];
                if let Some(code) = code.filter(|code| !code.is_empty()) {
                    result.push(("error_code", js(code)));
                }
                results.push(listed(result));
            }
        }
        Ok(JsValue::Array(results))
    }

    async fn retry(&self, request: &Request) -> Result<JsValue> {
        let delivery = param(request, &DELIVERY, "id")?;
        nothing(request)?;
        let Some(effects) = self.effects else {
            let message = "Las entregas no están disponibles en este servicio.";
            return Err(refused(503, message, "deliveries_unavailable"));
        };
        if !self.automations() {
            return Err(coded(409, "automations_off"));
        }
        let rows = self.rows("id", delivery).await?;
        let Some(row) = rows.into_iter().next() else {
            return Err(coded(404, "delivery_not_found"));
        };
        let failed = row.state == "failed" || row.state == "uncertain";
        if !CHANNEL_TARGETS.contains(&row.target.as_str()) || !failed {
            return Err(coded(409, "not_retryable"));
        }
        // An uncertain one may have arrived.
        let may_duplicate = row.state == "uncertain";
        let released = effects.release_delivery(&row.run_id, integration(&row.target));
        released.await.map_err(translated)?;
        let (state, code) = self.send_again(effects, &row).await?;
        let mut result = vec![("delivery_id", js(row.id.as_str())), ("state", js(state))];
        if let Some(code) = code.filter(|code| !code.is_empty()) {
            result.push(("error_code", js(code)));
        }
        result.push(("may_duplicate", JsValue::Bool(may_duplicate)));
        Ok(listed(result))
    }

    async fn channels(&self) -> Result<JsValue> {
        let available = match self.effects {
            Some(effects) => Some(effects.available().await?),
            None => None,
        };
        let app = answered([("channel", js("app")), ("available", JsValue::Bool(true))]);
        let gmail = channel(available.as_ref().map(|found| &found.gmail_self));
        let items = JsValue::Array(vec![app, listed(gmail)]);
        Ok(answered([("items", items)]))
    }

    async fn answer(&self, route: &Route, request: &Request) -> Result<JsValue> {
        match route.path {
            VIEW => {
                let effects = self.reviewing()?;
                let run = param(request, &RUN, "runId")?;
                let view = effects.view(&run).await.map_err(translated)?;
                view.ok_or_else(|| coded(404, "no_decision"))
            }
            APPROVE | REJECT => {
                let approve = route.path == APPROVE;
                let schema = if approve { &APPROVAL } else { &REJECTION };
                let input = body(request, schema)?;
                let effects = self.reviewing()?;
                let run = param(request, &RUN, "runId")?;
                let digest = input["digest"].as_str().map(str::to_owned);
                let done = effects.decide(&run, approve, selection(&input), digest);
                done.await.map_err(translated)
            }
            REVISE => {
                let input = body(request, &REVISION)?;
                let effects = self.reviewing()?;
                let run = param(request, &RUN, "runId")?;
                let ordinal = input["ordinal"].as_i64().unwrap_or_default();
                let seconds = input["seconds"].as_f64().unwrap_or_default();
                let done = effects.revise(&run, ordinal, seconds);
                done.await.map_err(translated)
            }
            REPROPOSE => {
                nothing(request)?;
                let run = param(request, &RUN, "runId")?;
                let effects = self.reviewing()?;
                let proposed = effects.repropose(&run).await.map_err(translated)?;
                let redelivered = self.redeliver(&run).await?;
                let JsValue::Object(mut entries) = proposed else {
                    return Err(ContractError::internal().into());
                };
                entries.push(("redelivered".into(), redelivered));
                Ok(JsValue::Object(entries))
            }
            RETRY => self.retry(request).await,
            RECONCILE => {
                let intent = param(request, &INTENT, "intentId")?;
                let Some(effects) = self.effects else {
                    let message = "Las acciones no están disponibles en este servicio.";
                    return Err(refused(503, message, "actions_unavailable"));
                };
                Ok(effects.reconcile(&intent).await?)
            }
            CHANNELS => self.channels().await,
            _ => Err(ContractError::internal().into()),
        }
    }

    /// `route` is one of those [`serves`] knows.
    pub async fn serve(&self, route: &Route, request: &Request) -> Result<Response> {
        Ok(Response::json(200, self.answer(route, request).await?))
    }
}
