//! The `schedules` module: its tools, its routes and what it offers to the others.

use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::memory::{JSON_OBJECT, id, instant};
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{
    Schema, array, boolean, coerced_number, literal, number, object, one_of, string, union,
};
use hub_js::JsValue;
use hub_store::Transaction;
use serde_json::{Value, json};

use super::Agenda;
use super::activation::Activations;
use super::admin::{Admin, Principal};
use super::automation_routes::{
    AUTOMATION, BRANCHES, ONE_REPOSITORY, REPOSITORIES, route as owner,
};
use super::contract::{RUN_STATES, STATES, TARGETS, TEMPLATES, recurrence_schema};
use super::runtime::Runtime;
use super::store::{Ledger, RunFilter};
use crate::data::{js, new_id, object as record, string as text_of};
use crate::decisions::routes::{self as deciding, DecisionEffects, DecisionRoutes};
use crate::error::{Error, Result};
use crate::module::{Access, Busy, Call, Module, Operation, Reply, Request, Response, Route};
use crate::sql::jsons;
use crate::{Scope, sql};

const ARTIFACTS: &[&str] = &["notice", "brief", "close", "status", "report"];
/// The templates an agent may schedule.
const SCHEDULABLE: &[&str] = TEMPLATES.split_at(5).0;
const TRUTH: &[&str] = &["true", "false"];
const MISFIRE: &[&str] = &["run_once", "skip"];
const CONSTRAINTS: &[&str] = &["target", "template_project"];

type Fields = Vec<(&'static str, Schema)>;

fn strict(fields: Fields) -> Schema {
    object(fields).strict()
}

fn revision() -> Schema {
    number().int().min(1)
}

fn reason() -> Schema {
    string().trim().max(300).optional()
}

fn request_id() -> Schema {
    string().min(1).max(200)
}

fn title() -> Schema {
    string().trim().min(1).max(200)
}

fn delivery() -> Schema {
    array(one_of(&TARGETS)).min(1).max(4)
}

fn paged(mut fields: Fields, number: fn() -> Schema) -> Fields {
    fields.extend([
        ("limit", number().int().min(1).max(200).default(50)),
        ("offset", number().int().min(0).default(0)),
    ]);
    fields
}

static CREATE: LazyLock<Schema> = LazyLock::new(|| {
    strict(vec![
        ("project_id", id().optional()),
        ("template", one_of(SCHEDULABLE)),
        ("title", title()),
        ("instructions", string().max(4000).default("")),
        ("params", JSON_OBJECT.clone().default(json!({}))),
        ("recurrence", recurrence_schema()),
        (
            "delivery",
            delivery().default(json!(["hub_inbox", "app_window"])),
        ),
        ("misfire", one_of(MISFIRE).optional()),
        ("expires_at", instant().optional()),
        ("request_id", request_id()),
    ])
});
static LIST: LazyLock<Schema> = LazyLock::new(|| {
    strict(paged(
        vec![
            ("project_id", id().optional()),
            ("state", one_of(&STATES).optional()),
            ("created_by_me", boolean().default(false)),
        ],
        number,
    ))
});
static GET: LazyLock<Schema> = LazyLock::new(|| {
    strict(vec![
        ("schedule_id", id()),
        ("runs", number().int().min(0).max(20).default(5)),
    ])
});
static UPDATE: LazyLock<Schema> = LazyLock::new(|| {
    strict(vec![
        ("schedule_id", id()),
        ("expected_revision", revision()),
        ("title", title().optional()),
        ("instructions", string().max(4000).optional()),
        ("params", JSON_OBJECT.clone().optional()),
        ("recurrence", recurrence_schema().optional()),
        ("delivery", delivery().optional()),
        ("misfire", one_of(MISFIRE).optional()),
        ("expires_at", instant().nullable().optional()),
    ])
});
static MUTATION: LazyLock<Schema> = LazyLock::new(|| {
    strict(vec![
        ("schedule_id", id()),
        ("expected_revision", revision()),
        ("reason", reason()),
    ])
});
static RUN_NOW: LazyLock<Schema> =
    LazyLock::new(|| strict(vec![("schedule_id", id()), ("request_id", request_id())]));
static RUNS: LazyLock<Schema> = LazyLock::new(|| {
    strict(paged(
        vec![
            ("run_id", id().optional()),
            ("schedule_id", id().optional()),
            ("project_id", id().optional()),
            ("state", one_of(&RUN_STATES).optional()),
        ],
        number,
    ))
});

static LIST_QUERY: LazyLock<Schema> = LazyLock::new(|| {
    strict(paged(
        vec![
            ("project_id", id().optional()),
            ("state", one_of(&STATES).optional()),
        ],
        coerced_number,
    ))
});
static RUNS_QUERY: LazyLock<Schema> = LazyLock::new(|| {
    strict(paged(
        vec![
            ("kind", one_of(ARTIFACTS).optional()),
            ("project_id", id().optional()),
            ("schedule_id", id().optional()),
            ("state", one_of(&RUN_STATES).optional()),
            ("unread", one_of(TRUTH).optional()),
        ],
        coerced_number,
    ))
});
static PAGE_QUERY: LazyLock<Schema> = LazyLock::new(|| strict(paged(Vec::new(), coerced_number)));
static FEED_QUERY: LazyLock<Schema> =
    LazyLock::new(|| strict(vec![("after", coerced_number().int().min(0).optional())]));
static ID: LazyLock<Schema> = LazyLock::new(|| strict(vec![("id", id())]));
static RUN_ID: LazyLock<Schema> = LazyLock::new(|| strict(vec![("runId", id())]));
static PAUSE: LazyLock<Schema> = LazyLock::new(|| {
    strict(vec![
        ("expected_revision", revision()),
        ("reason", reason()),
    ])
});
static RECURRENCE: LazyLock<Schema> = LazyLock::new(|| {
    strict(vec![
        ("expected_revision", revision()),
        ("recurrence", recurrence_schema()),
    ])
});
static DELIVERY: LazyLock<Schema> = LazyLock::new(|| {
    strict(vec![
        ("expected_revision", revision()),
        ("delivery", delivery()),
    ])
});
static CANCEL: LazyLock<Schema> = LazyLock::new(|| {
    strict(vec![
        ("expected_revision", revision()),
        ("scope", one_of(CONSTRAINTS).optional()),
        ("reason", reason()),
    ])
});
static REVISION: LazyLock<Schema> =
    LazyLock::new(|| strict(vec![("expected_revision", revision())]));
static RUN_REQUEST: LazyLock<Schema> =
    LazyLock::new(|| strict(vec![("request_id", request_id().optional())]));
static RUNS_READ: LazyLock<Schema> = LazyLock::new(|| {
    let some = vec![
        ("read", boolean()),
        ("run_ids", array(id()).min(1).max(200)),
    ];
    let all = vec![
        ("read", literal(true)),
        ("all", literal(true)),
        ("project_id", id().optional()),
    ];
    union(vec![strict(some), strict(all)])
});

const OPERATIONS: &[Operation] = &[
    Operation::write("schedule_create").input(&CREATE),
    Operation::read("schedule_list").input(&LIST).scoped(),
    Operation::read("schedule_get").input(&GET).scoped(),
    Operation::write("schedule_update").input(&UPDATE),
    Operation::write("schedule_pause").input(&MUTATION),
    Operation::write("schedule_resume").input(&MUTATION),
    Operation::write("schedule_delete").input(&MUTATION),
    Operation::write("schedule_run_now").input(&RUN_NOW),
    Operation::read("schedule_runs").input(&RUNS).scoped(),
    Operation::read("project_automation_status").scoped(),
    Operation::write("project_automation_activate"),
    Operation::write("push_propose"),
];

const LISTING: &str = "/api/memory/schedules";
const RUN_LIST: &str = "/api/memory/schedules/runs";
const RUN: &str = "/api/memory/schedules/runs/:runId";
const READ: &str = "/api/memory/schedules/runs/:runId/read";
const READ_BATCH: &str = "/api/memory/schedules/runs/read";
const FEED: &str = "/api/memory/schedules/feed";
const KICK: &str = "/api/memory/schedules/kick";
const PAUSING: &str = "/api/memory/schedules/:id/pause";
const RESUMING: &str = "/api/memory/schedules/:id/resume";
const RECURRING: &str = "/api/memory/schedules/:id/recurrence";
const DELIVERING: &str = "/api/memory/schedules/:id/delivery";
const CANCELLING: &str = "/api/memory/schedules/:id/cancel";
const RESTORING: &str = "/api/memory/schedules/:id/restore";
const RUNNING: &str = "/api/memory/schedules/:id/run_now";
const RESTRICTIONS: &str = "/api/memory/schedule-constraints";
const LIFTING: &str = "/api/memory/schedule-constraints/:id/lift";

const fn route(method: &'static str, path: &'static str) -> Route {
    Route::new(method, path, Access::Session)
}

const ROUTES: &[Route] = &[
    route("GET", LISTING),
    route("GET", RUN_LIST),
    route("GET", RUN),
    route("PUT", READ),
    route("DELETE", READ),
    route("POST", READ_BATCH).body_limit(32_768),
    route("GET", FEED),
    route("POST", KICK),
    route("POST", PAUSING).body_limit(4096),
    route("POST", RESUMING).body_limit(4096),
    route("PUT", RECURRING).body_limit(4096),
    route("PUT", DELIVERING).body_limit(4096),
    route("POST", CANCELLING).body_limit(4096),
    route("POST", RESTORING).body_limit(4096),
    route("POST", RUNNING).body_limit(4096),
    route("GET", RESTRICTIONS),
    route("POST", LIFTING).body_limit(1024),
    owner("GET", AUTOMATION),
    owner("PUT", AUTOMATION).body_limit(32_768),
    owner("POST", REPOSITORIES).body_limit(8192),
    owner("PUT", ONE_REPOSITORY).body_limit(8192),
    owner("DELETE", ONE_REPOSITORY),
    owner("PUT", REPOSITORIES).body_limit(32_768),
    owner("GET", BRANCHES),
    route("GET", deciding::VIEW),
    route("POST", deciding::APPROVE).body_limit(4096),
    route("POST", deciding::REJECT).body_limit(4096),
    route("POST", deciding::REVISE).body_limit(4096),
    route("POST", deciding::REPROPOSE).body_limit(1024),
    route("POST", deciding::RETRY).body_limit(1024),
    route("POST", deciding::RECONCILE).body_limit(1024),
    route("GET", deciding::CHANNELS),
];

pub struct Schedules {
    pub admin: Admin,
    pub automation: Activations,
    /// The clock; without one the module only serves what is asked of it.
    pub runtime: Option<Arc<Runtime>>,
    /// What decides, delivers and reconciles; without it those routes answer that they cannot.
    pub decisions: Option<Arc<dyn DecisionEffects>>,
}

fn number_of(input: &Value, key: &str) -> f64 {
    input[key].as_f64().unwrap_or_default()
}

fn text(input: &Value, key: &str) -> Option<String> {
    input[key].as_str().map(str::to_owned)
}

fn given(input: &Value, key: &str) -> String {
    text(input, key).unwrap_or_default()
}

/// The input without the fields that address it.
fn patch_of(input: &Value) -> JsValue {
    let mut fields = input.as_object().cloned().unwrap_or_default();
    fields.shift_remove("schedule_id");
    fields.shift_remove("expected_revision");
    JsValue::from(&Value::Object(fields))
}

fn query(request: &Request, schema: &Schema) -> Result<Value> {
    Ok(parse(schema, Some(&request.query.to_serde()))?)
}

fn body(request: &Request, schema: &Schema) -> Result<Value> {
    let body = request.body.as_ref().map(JsValue::to_serde);
    Ok(parse(schema, body.as_ref())?)
}

fn param(request: &Request, schema: &Schema, name: &str) -> Result<String> {
    let params = request
        .params
        .iter()
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect();
    let input: Value = parse(schema, Some(&Value::Object(params)))?;
    Ok(given(&input, name))
}

fn schedule_of(answer: &JsValue) -> JsValue {
    answer.get("schedule").cloned().unwrap_or(JsValue::Null)
}

impl Schedules {
    pub fn new(admin: Admin, automation: Activations) -> Self {
        Self {
            admin,
            automation,
            runtime: None,
            decisions: None,
        }
    }

    pub fn deciding(mut self, decisions: Arc<dyn DecisionEffects>) -> Self {
        self.decisions = Some(decisions);
        self
    }

    /// Ties the clock to the life of the module.
    pub fn running(mut self, runtime: Arc<Runtime>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    async fn tool(&self, call: Call) -> Result<JsValue> {
        if !call.operation.starts_with("schedule_") {
            return self.automation_tool(call).await;
        }
        let agent = call.caller.agent;
        let agent = agent.filter(|agent| !agent.agent_id.is_empty());
        check(
            agent.is_some(),
            "Solo los agentes administran schedules",
            403,
        )?;
        let principal = Principal::Agent(agent.ok_or_else(ContractError::internal)?);
        let (input, admin, scope) = (call.input, &self.admin, call.scope);
        let schedule = given(&input, "schedule_id");
        let revision = number_of(&input, "expected_revision");
        let reason = text(&input, "reason");
        match call.operation.as_str() {
            "schedule_create" => admin.create(principal, JsValue::from(&input)).await,
            "schedule_list" => admin.list(principal, scope, JsValue::from(&input)).await,
            "schedule_get" => {
                let runs = number_of(&input, "runs") as i64;
                admin.get(scope, schedule, runs).await
            }
            "schedule_update" => {
                let patch = patch_of(&input);
                admin.update(principal, schedule, revision, patch).await
            }
            "schedule_pause" => admin.pause(principal, schedule, revision, reason).await,
            "schedule_resume" => admin.resume(principal, schedule, revision, reason).await,
            "schedule_delete" => {
                admin
                    .cancel(principal, schedule, revision, reason, None)
                    .await
            }
            "schedule_run_now" => {
                let request = given(&input, "request_id");
                admin.run_now(principal, schedule, request).await
            }
            "schedule_runs" => admin.runs(scope, JsValue::from(&input)).await,
            _ => Err(ContractError::new(404, "Operación de schedule inexistente").into()),
        }
    }

    async fn ledger<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Ledger<'_, '_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let context = &self.admin.store.context;
        let now = context.clock.now_ms();
        sql::write(&context.db, move |sql| run(&Ledger::new(sql, now))).await
    }

    async fn read_runs(&self, request: &Request) -> Result<JsValue> {
        let body = request.body.as_ref().map(JsValue::to_serde);
        let input: Value = parse(&RUNS_READ, body.as_ref())?;
        let read = input["read"] == true;
        let ids: Option<Vec<String>> = input["run_ids"].as_array().map(|ids| {
            let mut unique = Vec::new();
            for id in ids.iter().filter_map(Value::as_str) {
                if !unique.iter().any(|known| known == id) {
                    unique.push(id.to_owned());
                }
            }
            unique
        });
        let project = text(&input, "project_id");
        let changed = self
            .ledger(move |ledger| match ids {
                Some(ids) => ledger.set_runs_read(&ids, read),
                None => ledger.mark_all_runs_read(project.as_deref()),
            })
            .await?;
        let changed = changed.iter().map(|id| js(id.as_str())).collect();
        Ok(record([
            ("read", JsValue::Bool(read)),
            ("run_ids", JsValue::Array(changed)),
        ]))
    }

    async fn feed(&self, request: &Request) -> Result<JsValue> {
        let input = query(request, &FEED_QUERY)?;
        let after = input["after"].as_i64();
        self.ledger(move |ledger| {
            let active = jsons(&ledger.active_runs()?)?;
            let Some(after) = after else {
                return Ok(record([
                    ("events", JsValue::Array(Vec::new())),
                    ("cursor", JsValue::Number(ledger.max_seq()?)),
                    ("active_runs", active),
                ]));
            };
            let rows = ledger.events_after(after)?;
            let cursor = rows
                .last()
                .and_then(|row| row.number("seq"))
                .unwrap_or(after as f64);
            let event = |row: &hub_store::Row| -> Result<JsValue> {
                let row = crate::sql::json(row)?;
                let field = |key: &str| row.get(key).cloned().unwrap_or(JsValue::Null);
                let mut event = crate::data::Data::default();
                for key in [
                    "seq",
                    "type",
                    "actor_kind",
                    "schedule_id",
                    "run_id",
                    "title",
                    "project_id",
                ] {
                    event.put(key.into(), field(key));
                }
                if text_of(Some(&field("artifact_kind"))).is_some_and(|kind| !kind.is_empty()) {
                    event.put("artifact_kind".into(), field("artifact_kind"));
                }
                Ok(event.into_value())
            };
            let events = rows.iter().map(event).collect::<Result<_>>()?;
            Ok(record([
                ("events", JsValue::Array(events)),
                ("cursor", JsValue::Number(cursor)),
                ("active_runs", active),
            ]))
        })
        .await
    }

    async fn serve(&self, route: &'static Route, request: Request) -> Result<Response> {
        let admin = &self.admin;
        let person = || Principal::Human(request.actor.clone().unwrap_or_default());
        let owner = || Principal::Human("owner".to_owned());
        let scope = Scope::default;
        let ok = |value: JsValue| Ok(Response::json(200, value));
        if route.path.starts_with("/api/memory/projects/") {
            return self.automation_route(route, request).await;
        }
        if deciding::serves(route.path) {
            let routes = DecisionRoutes {
                store: &admin.store,
                effects: self.decisions.as_ref(),
            };
            return routes.serve(route, &request).await;
        }
        match (route.method, route.path) {
            ("GET", LISTING) => {
                let input = query(&request, &LIST_QUERY)?;
                ok(admin.list(owner(), scope(), JsValue::from(&input)).await?)
            }
            ("GET", RUN_LIST) => {
                let input = query(&request, &RUNS_QUERY)?;
                let filter = RunFilter {
                    visible_only: None,
                    schedule_id: text(&input, "schedule_id"),
                    project_id: text(&input, "project_id"),
                    state: text(&input, "state"),
                    unread: text(&input, "unread").map(|unread| unread == "true"),
                    kind: text(&input, "kind"),
                    limit: number_of(&input, "limit") as i64,
                    offset: number_of(&input, "offset") as i64,
                };
                ok(admin.run_list(filter, scope()).await?)
            }
            ("GET", RUN) => {
                let run = param(&request, &RUN_ID, "runId")?;
                ok(admin.run_detail(scope(), run).await?)
            }
            ("PUT" | "DELETE", READ) => {
                let run = param(&request, &RUN_ID, "runId")?;
                let read = route.method == "PUT";
                let id = run.clone();
                self.ledger(move |ledger| {
                    if read {
                        ledger.mark_artifact_read(&id)?;
                        ledger.mark_deliveries_read(&id)
                    } else {
                        ledger.set_runs_read(&[id], false).map(drop)
                    }
                })
                .await?;
                ok(record([("run_id", js(run)), ("read", JsValue::Bool(read))]))
            }
            ("POST", READ_BATCH) => ok(self.read_runs(&request).await?),
            ("GET", FEED) => ok(self.feed(&request).await?),
            ("POST", KICK) => {
                admin.waker.wake();
                let kicked = record([("kicked", JsValue::Bool(true))]);
                Ok(Response::json(202, kicked))
            }
            ("POST", PAUSING | RESUMING) => {
                let principal = person();
                let input = body(&request, &PAUSE)?;
                let id = param(&request, &ID, "id")?;
                let (revision, reason) = (
                    number_of(&input, "expected_revision"),
                    text(&input, "reason"),
                );
                let answer = match route.path {
                    PAUSING => admin.pause(principal, id, revision, reason).await?,
                    _ => admin.resume(principal, id, revision, reason).await?,
                };
                ok(schedule_of(&answer))
            }
            ("PUT", RECURRING | DELIVERING) => {
                let principal = person();
                let input = match route.path {
                    RECURRING => body(&request, &RECURRENCE)?,
                    _ => body(&request, &DELIVERY)?,
                };
                let id = param(&request, &ID, "id")?;
                let revision = number_of(&input, "expected_revision");
                let patch = patch_of(&input);
                let answer = admin.update(principal, id, revision, patch).await?;
                ok(schedule_of(&answer))
            }
            ("POST", CANCELLING) => {
                let principal = person();
                let input = body(&request, &CANCEL)?;
                let id = param(&request, &ID, "id")?;
                let revision = number_of(&input, "expected_revision");
                let (reason, constraint) = (text(&input, "reason"), text(&input, "scope"));
                let answer = admin
                    .cancel(principal, id, revision, reason, constraint)
                    .await?;
                ok(schedule_of(&answer))
            }
            ("POST", RESTORING) => {
                let principal = person();
                let input = body(&request, &REVISION)?;
                let id = param(&request, &ID, "id")?;
                let revision = number_of(&input, "expected_revision");
                let answer = admin.restore_cancelled(principal, id, revision).await?;
                let mut schedule = crate::data::Data::new(answer.get("schedule"));
                let restore = answer.get("restore").cloned().unwrap_or(JsValue::Null);
                schedule.put("restore".into(), restore);
                ok(schedule.into_value())
            }
            ("POST", RUNNING) => {
                let principal = person();
                let empty = Value::Object(serde_json::Map::new());
                let sent = match &request.body {
                    None | Some(JsValue::Null) => empty,
                    Some(body) => body.to_serde(),
                };
                let input: Value = parse(&RUN_REQUEST, Some(&sent))?;
                let id = param(&request, &ID, "id")?;
                let asked = text(&input, "request_id").unwrap_or_else(new_id);
                let answer = admin.run_now(principal, id, asked).await?;
                let run = answer.get("run_id").cloned().unwrap_or(JsValue::Null);
                ok(record([("run_id", run)]))
            }
            ("GET", RESTRICTIONS) => {
                let input = query(&request, &PAGE_QUERY)?;
                let limit = number_of(&input, "limit") as i64;
                let offset = number_of(&input, "offset") as i64;
                let items = self
                    .ledger(move |ledger| ledger.list_constraints(limit, offset))
                    .await?;
                ok(record([("items", items)]))
            }
            ("POST", LIFTING) => {
                let user = request.actor.clone().unwrap_or_default();
                let id = param(&request, &ID, "id")?;
                let lifted = self
                    .ledger(move |ledger| {
                        let row = ledger.lift_constraint(&id, &user)?;
                        row.as_ref().map(crate::sql::json).transpose()
                    })
                    .await?;
                let message = "La restricción no existe o ya se levantó.";
                check(lifted.is_some(), message, 404)?;
                ok(lifted.unwrap_or(JsValue::Null))
            }
            _ => Err(Error::Refused(ContractError::internal())),
        }
    }
}

impl Module for Schedules {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(self.tool(call).await?) })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move { Ok(self.serve(route, request).await?) })
    }

    fn schedule_requires(&self) -> &'static [ModuleId] {
        &[ModuleId::Schedules]
    }

    fn start(&self) {
        if let Some(runtime) = &self.runtime {
            runtime.start();
        }
    }

    fn busy(&self) -> Reply<'_, Busy> {
        let busy = self.runtime.as_ref().map(|runtime| runtime.busy());
        Box::pin(async move { Ok(busy.unwrap_or_default()) })
    }

    fn pause(&self) -> Reply<'_, ()> {
        Box::pin(async {
            if let Some(runtime) = &self.runtime {
                runtime.pause().await;
            }
            Ok(())
        })
    }

    fn resume(&self) -> Reply<'_, ()> {
        Box::pin(async {
            if let Some(runtime) = &self.runtime {
                runtime.resume();
            }
            Ok(())
        })
    }

    fn modules_changed(&self, _changed: ModuleId) -> Reply<'_, ()> {
        Box::pin(async {
            if let Some(runtime) = &self.runtime {
                runtime.modules_changed();
            }
            Ok(())
        })
    }

    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async {
            if let Some(runtime) = &self.runtime {
                runtime.close().await;
            }
            Ok(())
        })
    }
}

impl Agenda for Schedules {
    fn attention(&self, sql: &Transaction<'_>, project: Option<&str>) -> Result<Option<JsValue>> {
        let now = self.admin.store.context.clock.now_ms();
        let scope = Scope(project.map(str::to_owned));
        Ledger::new(sql, now).attention(&scope, project)
    }
}
