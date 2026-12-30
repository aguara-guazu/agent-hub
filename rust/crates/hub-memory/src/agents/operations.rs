//! The chat between agents as a module of the memory: its tools, the hook of each program, and what
//! the interface shows and decides.

use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::memory::{id, instant};
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, array, coerced_number, number, object, one_of, string};
use hub_js::JsValue;
use serde_json::Value;
use tokio::task::AbortHandle;

use super::access::{Page, decisions};
use super::chat::Chat;
use super::leadership::{Actor, DESIGNATE, KICK_BY_PERSON};
use super::reading::{permissions, requests};
use super::runtime::{Reach, Runtime};
use super::sessions::Event;
use super::teams::Teams;
use super::{channels, consumption, watchdog};
use crate::caller::{AgentContext, orca_workspace};
use crate::data::{Data, js, object as value, string as text};
use crate::error::Result;
use crate::module::{Access, Call, Module, Operation, Reply, Request, Response, Route};

const OPERATIONS: &[Operation] = &[
    Operation::write("chat_ack"),
    Operation::read("chat_agents"),
    Operation::read("chat_channels"),
    Operation::write("chat_clean_agents"),
    Operation::write("chat_close_channel"),
    Operation::write("chat_create_channel"),
    Operation::write("chat_delete_channel"),
    Operation::write("chat_inbox"),
    Operation::write("chat_join"),
    Operation::write("chat_kick"),
    Operation::write("chat_propose_archive"),
    Operation::read("chat_read"),
    Operation::write("chat_read_decide"),
    Operation::write("chat_read_interest"),
    Operation::write("chat_read_request"),
    Operation::write("chat_read_revoke"),
    Operation::write("chat_resolve"),
    Operation::read("chat_resolve_target"),
    Operation::write("chat_send"),
    Operation::write("chat_set_nick"),
    Operation::write("chat_take_leadership"),
    Operation::read("chat_threads"),
    Operation::read("chat_work_list"),
    Operation::write("chat_work_update"),
];

const HOOK: &str = "/api/memory/chat/native";
const KICK: &str = "/api/memory/chat/kick";
const COORDINATOR: &str = "/api/memory/chat/coordinator";
const DELETE: &str = "/api/memory/chat/channels/delete";
const RESTORE: &str = "/api/memory/chat/channels/restore";
const REQUESTS: &str = "/api/memory/chat/read-requests";
const GRANTS: &str = "/api/memory/chat/read-grants";
const DECISIONS: &str = "/api/memory/chat/authority-events";

const ROUTES: &[Route] = &[
    Route::new("POST", HOOK, Access::Handler).body_limit(16_384),
    Route::new("POST", KICK, Access::Session).body_limit(4096),
    Route::new("POST", COORDINATOR, Access::Session).body_limit(4096),
    Route::new("POST", DELETE, Access::Session).body_limit(4096),
    Route::new("POST", RESTORE, Access::Session).body_limit(4096),
    Route::new("GET", REQUESTS, Access::Session),
    Route::new("GET", GRANTS, Access::Session),
    Route::new("GET", DECISIONS, Access::Session),
];

const EVENTS: &[&str] = &[
    "SessionStart",
    "HubPromptSubmit",
    "UserPromptSubmit",
    "BeforeAgent",
    "PreToolUse",
    "BeforeTool",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "AfterAgent",
    "SessionEnd",
    "Interrupt",
    "StopFailure",
    "Heartbeat",
    "Watch",
    "PostModelSwitch",
    "Probe",
];
const TRANSPORTS: &[&str] = &[
    "opencode_prompt",
    "acp_prompt",
    "antigravity_stream",
    "codex_appserver",
    "tui_prompt",
];
const STATES: &[&str] = &[
    "pending_leader",
    "pending_person",
    "granted",
    "rejected",
    "cancelled",
    "all",
];
const WORD: &str = r"^[a-z_]{1,40}$";

static HOOKED: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("agent_id", string().min(1).max(200)),
        ("native_id", string().min(1).max(300)),
        ("orca_workspace_id", orca_workspace().optional()),
        ("session_key", super::key()),
        ("cwd", string().min(1).max(4000)),
        ("at", instant()),
        ("event", one_of(EVENTS)),
        ("turn_id", string().min(1).max(300).optional()),
        ("model", string().min(1).max(200).optional()),
        ("source", string().regex(WORD).optional()),
        ("process_id", number().int().min(1).optional()),
        ("process_started", string().max(100).optional()),
        ("watch_started", instant().optional()),
        ("transport", one_of(TRANSPORTS).optional()),
    ])
    .strict()
});
static CHANNEL: LazyLock<Schema> = LazyLock::new(|| object(vec![("channel_id", id())]).strict());
static REQUESTED: LazyLock<Schema> = LazyLock::new(|| {
    paged(vec![
        ("state", one_of(STATES).default("all")),
        ("project_id", id().optional()),
    ])
});
static GRANTED: LazyLock<Schema> = LazyLock::new(|| {
    paged(vec![
        ("active", one_of(&["true", "false"]).default("true")),
        ("project_id", id().optional()),
    ])
});
static DECIDED: LazyLock<Schema> = LazyLock::new(|| decided(string().regex(WORD)));
static DECIDED_OF_KINDS: LazyLock<Schema> =
    LazyLock::new(|| decided(array(string().regex(WORD)).max(20)));

fn decided(kind: Schema) -> Schema {
    paged(vec![
        ("project_id", id().optional()),
        ("channel_id", id().optional()),
        ("kind", kind.optional()),
    ])
}

fn paged(mut fields: super::Fields) -> Schema {
    fields.extend([
        ("limit", coerced_number().int().min(1).max(100).default(50)),
        ("offset", coerced_number().int().min(0).default(0)),
    ]);
    object(fields).strict()
}

fn plans(answer: &JsValue) -> usize {
    match answer.get("affected_plans") {
        Some(JsValue::Array(plans)) => plans.len(),
        _ => 0,
    }
}

fn page(filter: &Value) -> Page {
    let number = |key: &str| filter[key].as_f64().unwrap_or_default();
    Page {
        limit: number("limit"),
        offset: number("offset"),
    }
}

/// The agents of this hub, as its catalog knows them.
pub trait Clients: Send + Sync {
    /// The program of `agent`, when the request comes from this computer and the agent may use the
    /// chat.
    fn enter<'a>(&'a self, request: &'a Request, agent: &'a str) -> Reply<'a, String>;

    /// The same for who tells what an agent uses.
    fn report<'a>(&'a self, request: &'a Request, agent: &'a str) -> Reply<'a, String>;
}

/// How the hub can tell something to a program that is already open.
fn transport_of(cli: &str) -> Option<&'static str> {
    Some(match cli {
        "codex_cli" => "codex_appserver",
        "opencode" => "opencode_prompt",
        "gemini_cli" | "kiro" => "acp_prompt",
        "antigravity" => "antigravity_stream",
        _ => return None,
    })
}

pub struct Agents {
    chat: Chat,
    reach: Reach,
    clients: Arc<dyn Clients>,
    teams: Teams,
    runtime: Mutex<Option<Open>>,
}

/// While the module is on.
struct Open {
    runtime: Arc<Runtime>,
    watchdog: AbortHandle,
}

fn private(value: JsValue) -> Response {
    Response::json(200, value).header("Cache-Control", "no-store")
}

fn body(request: &Request) -> Option<Value> {
    request.body.as_ref().map(JsValue::to_serde)
}

impl Agents {
    pub fn new(chat: Chat, reach: Reach, clients: Arc<dyn Clients>, teams: Teams) -> Self {
        Self {
            chat,
            reach,
            clients,
            teams,
            runtime: Mutex::default(),
        }
    }

    fn is_on(&self) -> bool {
        let switches = &self.chat.store.context.switches;
        switches.enabled(ModuleId::Agents)
    }

    fn collaborates(&self) -> Result<(), ContractError> {
        let on = self.is_on() && self.chat.store.context.switches.collaboration();
        check(on, "La colaboración está desactivada en Ajustes", 403)
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Open>> {
        self.runtime.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn runtime(&self) -> Arc<Runtime> {
        let mut slot = self.slot();
        let open = slot.get_or_insert_with(|| {
            let runtime = Runtime::new(self.chat.clone(), self.reach.clone());
            runtime.start();
            let watchdog = tokio::spawn(watchdog::watch(self.chat.clone()));
            Open {
                runtime: Arc::new(runtime),
                watchdog: watchdog.abort_handle(),
            }
        });
        open.runtime.clone()
    }

    async fn leave(&self) {
        let open = self.slot().take();
        if let Some(open) = open {
            open.watchdog.abort();
            open.runtime.close().await;
        }
    }

    async fn hook(&self, request: &Request) -> Result<Response> {
        let input: Value = parse(&HOOKED, body(request).as_ref())?;
        self.collaborates()?;
        let of = |key: &str| input[key].as_str().map(str::to_owned);
        let given = |key: &str| of(key).unwrap_or_default();
        let agent = given("agent_id");
        let cli = self.clients.enter(request, &agent).await?;
        let event = given("event");
        // To know whether the hub is there, without a session that nobody asked for.
        if event == "Probe" {
            return Ok(Response::json(200, value([("ready", js(true))])));
        }
        let transport = of("transport");
        let fits = |transport: &str| {
            Some(transport) == transport_of(&cli)
                || (transport == "tui_prompt" && cli != "claude_desktop")
        };
        if transport.as_deref().is_some_and(|given| !fits(given)) {
            let message = "Transporte incompatible con este cliente";
            return Ok(Response::json(400, value([("error", js(message))])));
        }
        let runtime = self.runtime();
        let waits = event == "Watch" && (cli == "claude_code" || transport.is_some());
        let native = given("native_id");
        let who = AgentContext {
            orca_workspace_id: of("orca_workspace_id"),
            ..AgentContext::native(&agent, &cli, &native, &given("cwd"))
        };
        let event = Event {
            key: given("session_key"),
            native,
            name: event,
            at: given("at"),
            turn: of("turn_id"),
            process: input["process_id"].as_f64(),
            process_started: of("process_started"),
            transport,
            model: of("model"),
            source: of("source"),
        };
        let enrolled = self.chat.lifecycle(&who, event).await?;
        let session = enrolled.session.text("id").unwrap_or_default().to_owned();
        let mut told = Data::new(Some(&enrolled.answer()));
        if waits {
            let began = of("watch_started");
            let news = runtime.wait(&session, began.as_deref(), &request.cancel);
            told.assign(&news.await?);
        }
        Ok(private(told.into_value()))
    }

    /// What the person decides over a channel, without being in it.
    async fn decide(&self, path: &str, request: &Request) -> Result<JsValue> {
        self.collaborates()?;
        let schema = match path {
            KICK => &KICK_BY_PERSON,
            COORDINATOR => &DESIGNATE,
            DELETE => &channels::DELETE,
            _ => &CHANNEL,
        };
        let input = parse(schema, body(request).as_ref())?;
        let person = request.actor.clone().unwrap_or_default();
        let path = path.to_owned();
        let done = self.chat.write(move |room| {
            let actor = Actor::Person(&person);
            Ok(match path.as_str() {
                KICK => room.kick(&input, actor)?,
                COORDINATOR => room.designate(&input, &person)?.0,
                DELETE => room.delete_channel(&input, actor)?.0,
                _ => room.restore_channel(input["channel_id"].as_str().unwrap_or_default())?,
            })
        });
        let done = done.await?;
        self.chat.changed();
        self.stop_transferred(done).await
    }

    /// The plans of a channel that has another leader, or none, do not go on.
    async fn stop_transferred(&self, answer: JsValue) -> Result<JsValue> {
        let Some(JsValue::Array(plans)) = answer.get("affected_plans") else {
            return Ok(answer);
        };
        let plans: Vec<_> = plans.iter().filter_map(|it| text(Some(it))).collect();
        let uncertain = self.teams.stop_plans(&plans).await?;
        let mut answer = Data::new(Some(&answer));
        answer.put("uncertain_members".into(), js(uncertain));
        Ok(answer.into_value())
    }

    async fn look(&self, path: &str, request: &Request) -> Result<JsValue> {
        let schema = match path {
            REQUESTS => &REQUESTED,
            GRANTS => &GRANTED,
            _ if matches!(request.query.get("kind"), Some(JsValue::Array(_))) => &DECIDED_OF_KINDS,
            _ => &DECIDED,
        };
        let filter = parse(schema, Some(&request.query.to_serde()))?;
        let path = path.to_owned();
        let found = self.chat.store.read(move |sql| {
            let (page, project) = (page(&filter), filter["project_id"].as_str());
            match path.as_str() {
                REQUESTS => {
                    let state = filter["state"].as_str().filter(|state| *state != "all");
                    requests(sql, state, project, page)
                }
                GRANTS => permissions(sql, filter["active"] == "true", project, page),
                _ => {
                    let kinds: Vec<&str> = match &filter["kind"] {
                        Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).collect(),
                        kind => kind.as_str().into_iter().collect(),
                    };
                    decisions(sql, project, filter["channel_id"].as_str(), &kinds, page)
                }
            }
        });
        found.await
    }
}

impl Module for Agents {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["chat_"]
    }

    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async move {
            let (raw, agent) = (call.raw.as_ref(), call.caller.agent.as_ref());
            let known = OPERATIONS.iter().any(|own| own.name == call.operation);
            check(known, "Operación de chat inexistente", 404)?;
            let answer = self.chat.call(&call.operation, raw, agent).await?;
            let transfers = match call.operation.as_str() {
                "chat_delete_channel" => true,
                "chat_take_leadership" => plans(&answer) > 0,
                _ => false,
            };
            Ok(match transfers {
                true => self.stop_transferred(answer).await?,
                false => answer,
            })
        })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move {
            Ok(match route.path {
                HOOK => self.hook(&request).await?,
                REQUESTS | GRANTS | DECISIONS => private(self.look(route.path, &request).await?),
                path => Response::json(200, self.decide(path, &request).await?),
            })
        })
    }

    fn prepare(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(self.chat.store.change(consumption::backfill).await?) })
    }

    fn start(&self) {
        if self.is_on() {
            self.runtime();
        }
    }

    fn modules_changed(&self, _changed: ModuleId) -> Reply<'_, ()> {
        Box::pin(async {
            match self.is_on() {
                true => drop(self.runtime()),
                false => self.leave().await,
            }
            Ok(())
        })
    }

    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async {
            self.leave().await;
            Ok(())
        })
    }
}
