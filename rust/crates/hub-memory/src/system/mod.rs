//! The jobs of the memory as a person or an agent follows them, and the reports of problems.

mod diagnostics;

use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, number, object, one_of, string};
use hub_js::JsValue;
use hub_store::{Param, Transaction};
use serde_json::Value;

use crate::AgentContext;
use crate::data::{Data, list, object as value};
use crate::error::Result;
use crate::module::{Call, Module, Operation, Reply};
use crate::sql::{count, json, jsons, one, text, write};
use crate::store::Store;
use diagnostics::Drafts;

static NOTHING: LazyLock<Schema> = LazyLock::new(|| object(vec![]).strict());
static ONLY_ID: LazyLock<Schema> = LazyLock::new(|| object(vec![("id", id())]).strict());
static LIST_JOBS: LazyLock<Schema> = LazyLock::new(|| {
    let states = one_of(&[
        "active",
        "queued",
        "running",
        "waiting",
        "completed",
        "failed",
        "cancelled",
    ]);
    object(vec![
        ("limit", number().int().min(1).max(200).default(50)),
        ("offset", number().int().min(0).default(0)),
        ("kind", string().max(100).optional()),
        ("state", states.optional()),
    ])
    .strict()
});

static HUB_STOP_CONFIRM: LazyLock<Schema> = LazyLock::new(|| {
    let key = string().min(32).max(200);
    object(vec![("session_key", key), ("stop_id", id())]).strict()
});

const OPERATIONS: &[Operation] = &[
    Operation::write("hub_stop_confirm").input(&HUB_STOP_CONFIRM),
    Operation::read("diagnostic_report").input(&diagnostics::INPUT),
    Operation::read("list_jobs").input(&LIST_JOBS),
    Operation::read("processing_status").input(&NOTHING),
    Operation::write("retry_job").input(&ONLY_ID).wakes_jobs(),
    Operation::write("cancel_job").input(&ONLY_ID).wakes_jobs(),
];

/// Whoever stops the hub once the coordinators say that their agents stopped.
pub trait StopConfirmation: Send + Sync {
    fn confirm<'a>(
        &'a self,
        agent: &'a AgentContext,
        session_key: &'a str,
        stop: &'a str,
    ) -> Reply<'a, JsValue>;
}

pub struct System {
    store: Store,
    /// Absent where the service runs outside the hub.
    stop: Option<Arc<dyn StopConfirmation>>,
    drafts: Arc<Drafts>,
}

fn jobs(sql: &Transaction<'_>, input: &Value) -> Result<JsValue> {
    const WHERE: &str = "($1 IS NULL OR j.kind IN (SELECT value FROM json_each($1))) AND ($2 IS \
                         NULL OR j.state=$2 OR ($2='active' AND j.state IN \
                         ('queued','running','waiting')))";
    let kinds = input["kind"].as_str().filter(|kinds| !kinds.is_empty());
    let mut params = vec![
        kinds.map_or(Param::Null, |kinds| list(kinds.split(','))),
        input["state"].as_str().into(),
    ];
    let query = format!("SELECT count(*) AS total FROM jobs j WHERE {WHERE}");
    let total = count(one(sql, &query, &params)?.as_ref(), "total");
    params.extend([
        Param::Number(input["limit"].as_f64().unwrap_or(50.0)),
        Param::Number(input["offset"].as_f64().unwrap_or(0.0)),
    ]);
    let query = format!(
        "SELECT j.*,COALESCE(e.id,j.progress->>'entity_id') AS entity_id,\
         COALESCE(e.title,j.progress->>'source_title',c.name) AS source_title,c.name AS \
         connector_name,s.entity_id IS NOT NULL AND s.current_version_id=v.id AS \
         \"current_version:bool\" FROM jobs j LEFT JOIN versions v ON \
         v.id=j.payload->>'version_id' LEFT JOIN sources s ON s.id=v.source_id LEFT JOIN entities \
         e ON e.id=s.entity_id LEFT JOIN connectors c ON c.id=j.payload->>'connector_id' WHERE \
         {WHERE} ORDER BY CASE j.state WHEN 'running' THEN 0 WHEN 'waiting' THEN 1 WHEN 'queued' \
         THEN 2 ELSE 3 END,j.created_at DESC LIMIT $3 OFFSET $4"
    );
    let items = jsons(&sql.query(&query, &params)?)?;
    Ok(value([("items", items), ("total", JsValue::Number(total))]))
}

/// The finished jobs are deleted after a time: the history keeps their totals.
fn processing(sql: &Transaction<'_>) -> Result<JsValue> {
    const KINDS: &str = "('process','describe_source','index_entities','dedupe_people',\
                         'tidy_memory','media','recording')";
    let query = format!(
        "SELECT state,sum(n) AS count FROM (SELECT state,count(*) AS n FROM jobs WHERE kind IN \
         {KINDS} GROUP BY state UNION ALL SELECT 'completed',completed FROM job_history WHERE kind \
         IN {KINDS}) GROUP BY state"
    );
    let mut states = Data::default();
    for row in &sql.query(&query, &[])? {
        let total = JsValue::Number(count(Some(row), "count"));
        states.put(text(row, "state").as_str().into(), total);
    }
    let usage = one(
        sql,
        "SELECT CAST(coalesce(sum(input_tokens),0) AS REAL) AS input_tokens,\
         CAST(coalesce(sum(output_tokens),0) AS REAL) AS output_tokens FROM (SELECT \
         CAST(progress->>'input_tokens' AS INTEGER) AS input_tokens,\
         CAST(progress->>'output_tokens' AS INTEGER) AS output_tokens FROM jobs WHERE kind IN \
         ('process','describe_source') UNION ALL SELECT input_tokens,output_tokens FROM \
         job_history WHERE kind IN ('process','describe_source'))",
        &[],
    )?;
    let coverage = one(
        sql,
        "SELECT count(*) AS sources,count(*) FILTER(WHERE \
         json_type(v.metadata,'$.extraction_key') IS NOT NULL) AS extracted FROM sources s JOIN \
         versions v ON v.id=s.current_version_id WHERE s.status='active'",
        &[],
    )?;
    let row = |row: Option<hub_store::Row>| row.as_ref().map_or(Ok(JsValue::Null), json);
    Ok(value([
        ("states", states.into_value()),
        ("usage", row(usage)?),
        ("coverage", row(coverage)?),
    ]))
}

fn retry(sql: &Transaction<'_>, job: &str) -> Result<JsValue> {
    let row = one(
        sql,
        "UPDATE jobs SET state='queued',attempts=0,error=NULL,available_at=now(),updated_at=now() \
         WHERE id=$1 AND state IN ('failed','cancelled','waiting') RETURNING *",
        &[job.into()],
    )?;
    let message = "El trabajo no está disponible para reintentar";
    check(row.is_some(), message, 409)?;
    row.as_ref().map_or(Ok(JsValue::Null), json)
}

fn cancel(sql: &Transaction<'_>, job: &str) -> Result<JsValue> {
    let rows = sql.query(
        "UPDATE jobs SET state='cancelled',lease_owner=NULL,lease_until=NULL,updated_at=now() \
         WHERE id=$1 AND state IN ('queued','running','waiting') RETURNING id,state",
        &[job.into()],
    )?;
    jsons(&rows)
}

impl System {
    pub fn new(store: Store, stop: Option<Arc<dyn StopConfirmation>>) -> Self {
        let drafts = Arc::new(Drafts::new(&store.context.directory));
        Self {
            store,
            stop,
            drafts,
        }
    }

    fn sweep_drafts(&self) {
        let drafts = Arc::clone(&self.drafts);
        tokio::spawn(async move { drafts.watch().await });
    }

    async fn confirm_stop(&self, call: &Call) -> Result<JsValue> {
        let (Some(agent), Some(stop)) = (&call.caller.agent, &self.stop) else {
            let message =
                "La parada coordinada requiere una sesión de agente registrada en el core.";
            return Err(ContractError::new(403, message).into());
        };
        let text = |key: &str| call.input[key].as_str().unwrap_or_default();
        Ok(stop
            .confirm(agent, text("session_key"), text("stop_id"))
            .await?)
    }

    async fn run(&self, call: Call) -> Result<JsValue> {
        if call.operation == "hub_stop_confirm" {
            return self.confirm_stop(&call).await;
        }
        let input = call.input;
        if call.operation == "diagnostic_report" {
            let report = diagnostics::report(&self.store.context, &self.drafts, &input).await;
            self.sweep_drafts();
            return report;
        }
        let job = input["id"].as_str().unwrap_or_default().to_owned();
        let db = &self.store.context.db;
        match call.operation.as_str() {
            "list_jobs" => self.store.read(move |sql| jobs(sql, &input)).await,
            "processing_status" => self.store.read(processing).await,
            "retry_job" => write(db, move |sql| retry(sql, &job)).await,
            "cancel_job" => write(db, move |sql| cancel(sql, &job)).await,
            _ => Err(ContractError::internal().into()),
        }
    }
}

impl Module for System {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(self.run(call).await?) })
    }

    /// The drafts a closed hub left.
    fn tidy(&self) -> Reply<'_, ()> {
        Box::pin(async {
            self.sweep_drafts();
            Ok(())
        })
    }
}
