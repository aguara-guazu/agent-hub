//! The teams as a module of the memory: their tools, what the interface shows of them and the
//! session of Claude Code.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::memory::id;
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, coerced_number, object, one_of, string};
use hub_fleet::Later;
use hub_fleet::fleet::Timing;
use hub_fleet::launch::{Environment, Launcher};
use hub_fleet::login::{Limits, Listener, Notice};
use hub_js::JsValue;
use serde_json::{Value, json};

use super::super::chat::Chat;
use super::super::quota::TeamNotice;
use super::super::runtime::Programs;
use super::commands::Commands;
use super::runtime::{Parts, Residents, Runtime};
use super::{Catalog, Priority, Teams};
use crate::ai::CLAUDE_LOGIN_EXPIRED;
use crate::cancel::Cancel;
use crate::data::js;
use crate::error::Result;
use crate::module::{
    Access, Busy, Call, Module, Operation, Reply, Request, Response, Route, uncached,
};
use crate::service::Wiring;

const OPERATIONS: &[Operation] = &[
    Operation::write("team_answer"),
    Operation::read("team_catalog"),
    Operation::write("team_close"),
    Operation::write("team_control"),
    Operation::write("team_join"),
    Operation::write("team_launch"),
    Operation::write("team_prepare"),
    Operation::read("team_status"),
];

const SESSION: &str = "/api/memory/teams/claude-session";
const LOGIN: &str = "/api/memory/teams/claude-session/login";
const CANCEL: &str = "/api/memory/teams/claude-session/cancel";
const CODE: &str = "/api/memory/teams/claude-session/code";
const PREFERENCES: &str = "/api/memory/teams/preferences";
const PLAN: &str = "/api/memory/teams/:planId";
const ACTIVITY: &str = "/api/memory/chat/agents/:sessionId/activity";

const ROUTES: &[Route] = &[
    Route::new("GET", SESSION, Access::Session),
    Route::new("POST", LOGIN, Access::Session).body_limit(256),
    Route::new("POST", CANCEL, Access::Session).body_limit(256),
    Route::new("POST", CODE, Access::Session).body_limit(4096),
    Route::new("GET", PREFERENCES, Access::Session),
    Route::new("PUT", PREFERENCES, Access::Session),
    Route::new("GET", PLAN, Access::Session),
    Route::new("GET", ACTIVITY, Access::Session),
];

static GIVEN: LazyLock<Schema> = LazyLock::new(|| {
    let code = string().trim().min(1).max(2048);
    object(vec![("code", code.regex(r"^[^\x00-\x1f\x7f]+$"))]).strict()
});
static PREFERRED: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("preferred_backend", one_of(&["hub", "native"]))]).strict());
static OF_PLAN: LazyLock<Schema> = LazyLock::new(|| object(vec![("planId", id())]));
static OF_SESSION: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("sessionId", string().min(1).max(300))]));
static AFTER: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("after", coerced_number().int().min(0).default(0))]));

/// Who has to know of the session of Claude Code.
struct News(Chat);

impl News {
    async fn tell(&self, notice: Notice) -> Result<()> {
        let left = self.0.write(move |room| {
            let team = TeamNotice {
                key: notice.key,
                team: notice.team,
                observed_at: notice.observed_at,
            };
            room.tell_session(&team, !notice.restored, &notice.members)
        });
        if left.await? {
            self.0.changed();
        }
        Ok(())
    }
}

impl Listener for News {
    fn enabled(&self) -> bool {
        let switches = &self.0.store.context.switches;
        switches.enabled(ModuleId::Agents)
    }

    fn changed(&self) {
        self.0.store.context.signals.changed("memory");
    }

    fn notify(&self, notice: Notice) -> Later<'_, ()> {
        Box::pin(async move {
            if self.tell(notice).await.is_err() {
                let line = "[fleet] no se pudo avisar de la sesión de Claude Code";
                self.0.store.context.signals.log(line);
            }
        })
    }

    fn restored(&self) -> Later<'_, ()> {
        Box::pin(async move {
            let again = self.0.store.change(|sql| {
                // A newer job that does the same keeps its place.
                let query = "UPDATE OR IGNORE jobs SET state='queued',attempts=0,error=NULL,\
                             available_at=now(),updated_at=now() WHERE state='failed' AND error=$1";
                sql.query(query, &[CLAUDE_LOGIN_EXPIRED.into()])?;
                Ok(())
            });
            let _ = again.await;
            self.0.store.context.signals.wake_jobs();
        })
    }
}

/// What the teams use of the computer.
pub struct Ground {
    /// What starts the process that holds each program.
    pub launcher: Launcher,
    /// The one of the hub. Not everything in it reaches the programs.
    pub environment: Environment,
    pub home: PathBuf,
    pub directory: PathBuf,
    pub programs: Arc<dyn Programs>,
    pub catalog: Arc<dyn Catalog>,
    pub priority: Priority,
    pub residents: Option<Arc<dyn Residents>>,
}

pub struct Fleet {
    teams: Teams,
    /// Whoever looks for the processes of a previous start says what became of each one.
    settled: Cancel,
}

fn body(request: &Request) -> Option<Value> {
    request.body.as_ref().map(JsValue::to_serde)
}

fn told(value: Value) -> Response {
    Response::json(200, js(value))
}

fn private(value: Value) -> Response {
    told(value).header("Cache-Control", "no-store")
}

impl Fleet {
    pub fn new(chat: Chat, wiring: &Wiring, ground: Ground) -> Self {
        let runtime = Runtime::new(Parts {
            chat: chat.clone(),
            admission: wiring.admission.clone(),
            launcher: ground.launcher,
            commands: Commands::new(ground.environment, &ground.home),
            programs: ground.programs,
            directory: ground.directory,
            timing: Timing::default(),
            login: Limits::default(),
            listener: Arc::new(News(chat.clone())),
            residents: ground.residents,
        });
        Self {
            teams: Teams::new(chat, runtime, ground.catalog, ground.priority),
            settled: Cancel::never(),
        }
    }

    /// Its members go on only once `settled` resolves.
    pub fn once(mut self, settled: Cancel) -> Self {
        self.settled = settled;
        self
    }

    pub fn teams(&self) -> Teams {
        self.teams.clone()
    }

    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.teams.0.runtime
    }

    async fn claude(&self, path: &str, request: &Request) -> Result<Response> {
        let login = &self.runtime().login;
        let view = match path {
            LOGIN => login.start(),
            CANCEL => login.cancel(),
            CODE => {
                let input: Value = parse(&GIVEN, body(request).as_ref())?;
                let given = login.code(input["code"].as_str().unwrap_or_default());
                let message = "No hay un inicio de sesión esperando un código.";
                check(given, message, 409)?;
                return Ok(told(json!({ "accepted": true })));
            }
            _ => {
                if request.query.get("check") == Some(&js("1")) {
                    login.refresh().await;
                }
                login.view()
            }
        };
        let view = serde_json::to_value(view).map_err(|_| ContractError::internal())?;
        Ok(match path {
            SESSION => private(view),
            _ => told(view),
        })
    }

    async fn preferences(&self, method: &str, request: &Request) -> Result<Response> {
        let preferred = match method {
            "PUT" => {
                let input: Value = parse(&PREFERRED, body(request).as_ref())?;
                let preferred = match input["preferred_backend"].as_str() {
                    Some("native") => "native",
                    _ => "hub",
                };
                self.teams.prefer(preferred).await?;
                preferred
            }
            _ => self.teams.preferred().await?,
        };
        Ok(told(json!({ "preferred_backend": preferred })))
    }

    async fn activity(&self, request: &Request) -> Result<Response> {
        let session = json!({ "sessionId": request.param("sessionId") });
        let session: Value = parse(&OF_SESSION, Some(&session))?;
        let after: Value = parse(&AFTER, Some(&request.query.to_serde()))?;
        let session = session["sessionId"].as_str().unwrap_or_default().to_owned();
        let id = session.clone();
        let there = self.teams.read(move |_, room| room.session(&id));
        let there = there.await?.is_some();
        let after = after["after"].as_f64().unwrap_or_default();
        let answer = async {
            check(there, "Sesión inexistente.", 404)?;
            let activity = self.runtime().activity(&session, after as u64).await?;
            Ok(told(Value::Object(activity)))
        };
        uncached(answer.await)
    }

    /// The quota may have come back while the hub was not there.
    async fn go_on(teams: Teams, settled: Cancel) {
        settled.cancelled().await;
        if let Err(error) = teams.recover_all().await {
            teams.log(&format!("[fleet-recovery] {error}"));
        }
    }
}

impl Module for Fleet {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["team_"]
    }

    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async move {
            let (raw, agent) = (call.raw.as_ref(), call.caller.agent.as_ref());
            Ok(self.teams.call(&call.operation, raw, agent).await?)
        })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move {
            Ok(match route.path {
                PREFERENCES => self.preferences(route.method, &request).await?,
                PLAN => {
                    let plan = json!({ "planId": request.param("planId") });
                    let plan: Value = parse(&OF_PLAN, Some(&plan))?;
                    let plan = plan["planId"].as_str().unwrap_or_default();
                    Response::json(200, self.teams.plan_for_person(plan).await?)
                }
                ACTIVITY => self.activity(&request).await?,
                path => self.claude(path, &request).await?,
            })
        })
    }

    fn prepare(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(self.teams.initialize().await?) })
    }

    fn start(&self) {
        let switches = &self.teams.0.chat.store.context.switches;
        if switches.enabled(ModuleId::Agents) {
            tokio::spawn(Self::go_on(self.teams.clone(), self.settled.clone()));
        }
    }

    fn busy(&self) -> Reply<'_, Busy> {
        Box::pin(async {
            let fleet = self.runtime().live().len();
            Ok(Busy { fleet, work: 0 })
        })
    }

    fn modules_changed(&self, changed: ModuleId) -> Reply<'_, ()> {
        Box::pin(async move {
            if changed == ModuleId::Agents && !self.runtime().is_enabled() {
                self.runtime().suspend().await;
            }
            Ok(())
        })
    }

    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async {
            let left = self.runtime().close().await;
            let message = "Quedaron agentes de la flota sin confirmar su salida.";
            check(left.is_empty(), message, 500)
        })
    }
}
