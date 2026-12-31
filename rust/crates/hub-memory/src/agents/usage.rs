//! What the agents use and what is left to them, as a module of the memory: the tools they read it
//! with, what the programs of this computer tell, and what the interface shows. No model may tell
//! an observation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, coerced_number, number, object, one_of, string, variants};
use hub_js::{JsValue, parse_date};
use serde_json::{Value, json};
use tokio::time::{MissedTickBehavior, interval};

use super::allowance::{Allowance, Ingested, Transition, observation};
use super::chat::Chat;
use super::consumption::{self, BATCH, Batch, PROGRAMS};
use super::operations::Clients;
use super::quota::QuotaChange;
use super::room::{Asker, Room, id_of, open};
use super::spending::{self, Group, RANGES, Range, Scope};
use super::teams::Teams;
use crate::caller::AgentContext;
use crate::cancel::{Cancel, CancelHandle};
use crate::data::{Data, js, object as value};
use crate::error::Result;
use crate::module::{Access, Call, Module, Operation, Reply, Request, Response, Route, uncached};
use crate::sql::exists;

const CLIS: &[&str] = &[
    "claude_code",
    "codex_cli",
    "gemini_cli",
    "kiro",
    "claude_desktop",
    "opencode",
    "antigravity",
];
const HASH: &str = r"^[a-f0-9]{64}$";
const DAY: Duration = Duration::from_secs(86_400);
/// How far ahead of the hub the clock of a program of the same computer may be.
const AHEAD_MS: i64 = 5000;

const GUIDANCE: &str = "Shared quotas do not multiply per agent. Report window percentages and \
                        resets even if the aggregate state is unknown; tell unverified specific \
                        scope apart from no reading. Unknown or stale data does not prove \
                        availability. Keep progress; agree composition changes within current \
                        authorization.";

fn looked_at(more: super::Fields) -> Schema {
    let mut fields = vec![
        ("session_key", super::key().optional()),
        ("range", one_of(RANGES).optional()),
    ];
    fields.extend(more);
    fields.push(("detail", one_of(&["series", "breakdown"]).optional()));
    object(fields).strict()
}

static STATUS: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("session_key", super::key().optional()),
        ("cli", one_of(CLIS).optional()),
        ("model", string().max(300).optional()),
    ])
    .strict()
});
static SELF: LazyLock<Schema> = LazyLock::new(|| looked_at(Vec::new()));
static TEAM: LazyLock<Schema> =
    LazyLock::new(|| looked_at(vec![("agent", string().min(1).max(200).optional())]));

const OPERATIONS: &[Operation] = &[
    Operation::read("usage_status").input(&STATUS),
    Operation::read("usage_self").input(&SELF),
    Operation::read("usage_team").input(&TEAM),
];

const OF_SESSION: &str = "/api/memory/usage/native";
const OF_PROGRAM: &str = "/api/memory/usage/installed";
const LINKS: &str = "/api/memory/usage/consumption/links";
const INGEST: &str = "/api/memory/usage/consumption/ingest";
const SUMMARY: &str = "/api/memory/usage/consumption/summary";
const SERIES: &str = "/api/memory/usage/consumption/series";
const AGENT: &str = "/api/memory/usage/consumption/agent/:hubSessionId";

const ROUTES: &[Route] = &[
    Route::new("POST", OF_SESSION, Access::Handler).body_limit(32_768),
    Route::new("POST", OF_PROGRAM, Access::Handler).body_limit(32_768),
    Route::new("GET", LINKS, Access::Handler),
    Route::new("POST", INGEST, Access::Handler).body_limit(2_000_000),
    Route::new("GET", SUMMARY, Access::Session),
    Route::new("GET", SERIES, Access::Session),
    Route::new("GET", AGENT, Access::Session),
];

/// `z.discriminatedUnion("action", …)` of what a program tells, with who tells it.
fn told(session: bool) -> Schema {
    let who = || {
        let mut who = vec![("agent_id", string().min(1).max(200))];
        if session {
            who.extend([
                ("native_id", string().min(1).max(300)),
                ("session_key", super::key()),
            ]);
        }
        who
    };
    let hash = || string().regex(HASH).optional();
    let binding = object(vec![
        ("binding_id", string().min(1).max(200)),
        ("binding_version", number().int().positive()),
        ("cli", string().max(60)),
        ("provider", string().max(60)),
        ("account_ref", hash()),
    ]);
    let (mut bind, mut observe) = (who(), who());
    bind.extend([
        ("action", one_of(&["bind"])),
        ("provider", string().max(60)),
        ("account_ref", hash()),
        ("profile_ref", hash()),
        ("sample_started_at", string().datetime(false)),
    ]);
    observe.extend([
        ("action", one_of(&["observe"])),
        ("binding", binding.strict()),
        ("observation", observation()),
    ]);
    variants(
        "action",
        vec![object(bind).strict(), object(observe).strict()],
    )
}

static BY_SESSION: LazyLock<Schema> = LazyLock::new(|| told(true));
static BY_PROGRAM: LazyLock<Schema> = LazyLock::new(|| told(false));
static WHOSE: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("agent_id", string().min(1).max(200))]).strict());
static ONE: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("hubSessionId", string().min(1).max(200))]).strict());
static SINCE: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("range", one_of(RANGES).optional())]).strict());
static SUMMED: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("range", one_of(RANGES).optional()),
        ("group", one_of(&["agent", "cli", "origin"]).optional()),
        ("project_id", string().min(1).max(200).optional()),
    ])
    .strict()
});
static CHARTED: LazyLock<Schema> = LazyLock::new(|| {
    let offset = coerced_number().int().min(-840).max(840);
    object(vec![
        ("range", one_of(RANGES).optional()),
        ("project_id", string().min(1).max(200).optional()),
        ("tz_offset_minutes", offset.optional()),
    ])
    .strict()
});

/// Who makes the models of a program, and where it reads its quota from.
fn adapter(cli: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match cli {
        "codex_cli" => ("openai", &["codex-app-server"]),
        "claude_code" => ("anthropic", &["claude-statusline", "claude-control"]),
        "kiro" => ("kiro", &["kiro-acp"]),
        "gemini_cli" => ("google", &["gemini-quota"]),
        "opencode" => ("opencode", &["opencode-go"]),
        "antigravity" => ("google-antigravity", &["antigravity-statusline"]),
        _ => return None,
    })
}

fn is_hash(text: &str) -> bool {
    let hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
    text.len() == 64 && text.bytes().all(hex)
}

fn private(value: JsValue) -> Response {
    Response::json(200, value).header("Cache-Control", "no-store")
}

fn body(request: &Request) -> Option<Value> {
    request.body.as_ref().map(JsValue::to_serde)
}

fn items(items: Vec<JsValue>) -> JsValue {
    value([("items", JsValue::Array(items))])
}

/// A message of a program, once it is known who sends it.
struct Report {
    input: Value,
    cli: String,
    agent: String,
    session: bool,
}

impl Report {
    fn of(&self, key: &str) -> &str {
        self.input[key].as_str().unwrap_or_default()
    }

    /// The session that tells it is open and of that program.
    fn own_session(&self, room: &Room<'_, '_>) -> Result<()> {
        let agent = AgentContext::native(&self.agent, &self.cli, self.of("native_id"), "");
        let who = room.identity(Some(Asker {
            agent: &agent,
            key: Some(self.of("session_key")),
        }))?;
        let own = open(&who)
            && who.text("native_id") == Some(self.of("native_id"))
            && who.text("cli_kind") == Some(self.cli.as_str());
        let message = "La observación no pertenece a esta sesión activa";
        Ok(check(own, message, 403)?)
    }

    fn bind(&self, room: &Room<'_, '_>, provider: &str) -> Result<JsValue> {
        let message = "Proveedor incompatible con la CLI autenticada";
        check(self.of("provider") == provider, message, 400)?;
        let started = parse_date(self.of("sample_started_at"));
        let fits = started.is_some_and(|started| started <= room.now + AHEAD_MS);
        check(fits, "Fecha de observación futura", 400)?;
        let agent = &self.agent;
        let id = match self.input["profile_ref"].as_str() {
            Some(profile) => format!("{agent}:profile:{profile}"),
            None => agent.clone(),
        };
        let mut binding = json!({ "binding_id": id, "cli": self.cli, "provider": provider });
        for key in ["account_ref", "sample_started_at"] {
            if let Some(given) = self.input[key].as_str() {
                binding[key] = given.into();
            }
        }
        let bound = allowance(room).bind(&binding)?;
        Ok(value([("binding", bound)]))
    }

    /// The observation and who has to know of it, or neither.
    fn observe(
        &self,
        room: &Room<'_, '_>,
        provider: &str,
        sources: &[&str],
    ) -> Result<(JsValue, Vec<Transition>)> {
        let (binding, seen) = (&self.input["binding"], &self.input["observation"]);
        let of = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().to_owned();
        let id = of(binding, "binding_id");
        let profile = id
            .strip_prefix(&self.agent)
            .and_then(|rest| rest.strip_prefix(":profile:"));
        let own = id == self.agent || profile.is_some_and(is_hash);
        let same =
            |value: &Value| of(value, "cli") == self.cli && of(value, "provider") == provider;
        let message = "El ticket no pertenece al cliente autenticado";
        check(own && same(binding), message, 403)?;
        let source = of(&seen["source"], "adapter");
        let message = "Fuente incompatible con la CLI autenticada";
        let fits = same(seen) && sources.contains(&source.as_str());
        check(fits, message, 400)?;
        let done = allowance(room).ingest(seen, binding)?;
        for change in changes(&done) {
            room.tell_quota(&change)?;
        }
        Ok((done.told(), done.transitions))
    }
}

fn allowance<'a, 't>(room: &Room<'a, 't>) -> Allowance<'a, 't> {
    Allowance {
        sql: room.sql,
        now: room.now,
    }
}

/// What to tell of each change, unless nobody knows which models it is for.
fn changes(done: &Ingested) -> Vec<QuotaChange> {
    let Some(pool) = done.snapshot.as_ref().filter(|pool| pool.models_known) else {
        return Vec::new();
    };
    let mut changes = Vec::new();
    for moved in &done.transitions {
        for cli in &moved.clis {
            let mut told = Data::default();
            told.set("key", moved.id.as_str());
            told.set("cli", cli.as_str());
            told.set("provider", pool.provider.as_str());
            told.set("pool_id", pool.pool.as_str());
            told.set("state", moved.after.as_str());
            told.set("previous_state", moved.before.as_str());
            told.set("observed_at", moved.observed_at.as_str());
            told.set("binding_ids", moved.bindings.clone());
            told.set("model_ids", pool.models.clone());
            if let Some(account) = &pool.account {
                told.set("account_ref", account.as_str());
            }
            changes.push(QuotaChange {
                key: moved.id.clone(),
                cli: cli.clone(),
                state: moved.after.as_str().to_owned(),
                previous: moved.before.as_str().to_owned(),
                bindings: moved.bindings.clone(),
                models: pool.models.clone(),
                told: told.into_value(),
            });
        }
    }
    changes
}

pub struct Usage {
    chat: Chat,
    clients: Arc<dyn Clients>,
    teams: Teams,
    cleaning: Mutex<Option<CancelHandle>>,
}

impl Usage {
    pub fn new(chat: Chat, clients: Arc<dyn Clients>, teams: Teams) -> Self {
        Self {
            chat,
            clients,
            teams,
            cleaning: Mutex::default(),
        }
    }

    async fn status(&self, input: Value, agent: Option<AgentContext>) -> Result<JsValue> {
        let context = &self.chat.store.context;
        let together =
            context.switches.enabled(ModuleId::Agents) && context.switches.collaboration();
        let agent = agent.filter(|_| together);
        let looked = self.chat.read(move |room| {
            let who = match (agent.as_ref(), input["session_key"].as_str()) {
                (Some(agent), Some(key)) => {
                    let key = Some(key).filter(|key| !key.is_empty());
                    let who = room.identity(Some(Asker { agent, key }))?;
                    check(open(&who), "La sesión de colaboración está cerrada", 403)?;
                    Some(id_of(&who))
                }
                _ => None,
            };
            let asked = input["cli"].as_str();
            let mut clis = Vec::new();
            for cli in CLIS
                .iter()
                .filter(|cli| asked.is_none_or(|asked| asked == **cli))
            {
                let mut told = Data::default();
                told.set("cli", *cli);
                let model = input["model"].as_str().filter(|model| !model.is_empty());
                allowance(room).of_program(cli, model)?.add_to(&mut told);
                clis.push(told.into_value());
            }
            let notices = match &who {
                Some(who) => room.usage_notices(who, false)?,
                None => JsValue::Array(Vec::new()),
            };
            Ok((who, clis, notices))
        });
        let (who, clis, mut notices) = looked.await?;
        let some = matches!(&notices, JsValue::Array(notices) if !notices.is_empty());
        if let Some(who) = who.filter(|_| some) {
            let read = self.chat.write(move |room| room.usage_notices(&who, true));
            notices = read.await?;
        }
        Ok(value([
            (
                "generated_at",
                js(super::access::iso(context.clock.now_ms())),
            ),
            ("clis", JsValue::Array(clis)),
            ("notices", notices),
            ("guidance", js(GUIDANCE)),
        ]))
    }

    async fn look(&self, team: bool, input: Value, agent: Option<AgentContext>) -> Result<JsValue> {
        let message = "Estas herramientas son para agentes; la persona ve el consumo en Actividad \
                       › Consumo.";
        check(agent.is_some(), message, 403)?;
        let looked = self.chat.read(move |room| {
            let given = |key: &str| input[key].as_str();
            let asker = agent.as_ref().map(|agent| Asker {
                agent,
                key: given("session_key"),
            });
            let who = id_of(&room.identity(asker)?);
            let range = Range::named(given("range"));
            let name = js(given("range").unwrap_or("24h"));
            let one = given("agent");
            let sessions = match team {
                false => vec![who],
                true => {
                    let team = spending::team_of(room.sql, &who)?;
                    let message = "Solo el líder de un canal o equipo puede ver el consumo del \
                                   equipo.";
                    check(team.is_some(), message, 403)?;
                    let team = team.unwrap_or_default();
                    match one {
                        Some(one) => {
                            let within = team.iter().any(|session| session == one);
                            let message = "El agente no está en tu alcance de consumo.";
                            check(within, message, 404)?;
                            vec![one.to_owned()]
                        }
                        None => team,
                    }
                }
            };
            if given("detail") == Some("breakdown") {
                let message = "Indica agent para ver el desglose del equipo.";
                check(!team || one.is_some(), message, 400)?;
                let session = sessions.first().map_or("", String::as_str);
                let detail = spending::detail(room.sql, session, range, room.now)?;
                let line = detail.line.as_ref();
                return Ok(value([
                    ("range", name),
                    ("row", line.map_or(JsValue::Null, spending::Line::told)),
                    ("breakdown", detail.origins.clone()),
                    ("context_peak_pct", detail.peak()),
                    ("context_last_pct", detail.last_percent.clone()),
                    ("compactions", detail.compactions()),
                ]));
            }
            let scope = Scope {
                range,
                now: room.now,
                sessions: Some(sessions),
                project: None,
            };
            if given("detail") == Some("series") {
                let bars = spending::series(room.sql, &scope, None, 0)?;
                let bars = bars.iter().map(spending::Bar::told).collect();
                return Ok(value([("range", name), ("items", JsValue::Array(bars))]));
            }
            let lines = spending::summary(room.sql, &scope, Group::Agent)?;
            let lines = lines.iter().map(spending::Line::brief).collect();
            Ok(value([
                ("range", name),
                ("items", JsValue::Array(lines)),
                ("note", js("breakdown is estimated")),
            ]))
        });
        looked.await
    }

    async fn report(&self, session: bool, request: &Request) -> Result<Response> {
        let schema = match session {
            true => &BY_SESSION,
            false => &BY_PROGRAM,
        };
        let input: Value = parse(schema, body(request).as_ref())?;
        let agent = input["agent_id"].as_str().unwrap_or_default().to_owned();
        let cli = match session {
            true => self.clients.enter(request, &agent).await?,
            false => self.clients.report(request, &agent).await?,
        };
        let message = "La consulta de cuotas está deshabilitada para este cliente";
        check(self.chat.may_ask(&agent), message, 403)?;
        let adapter = adapter(&cli);
        let message = "Esta CLI no tiene un adaptador nativo de cuotas";
        check(adapter.is_some(), message, 400)?;
        let (provider, sources) = adapter.unwrap_or_default();
        let report = Report {
            input,
            cli,
            agent,
            session,
        };
        let identified = Arc::new(AtomicBool::new(false));
        let passed = identified.clone();
        let done = self.chat.write(move |room| {
            if report.session {
                report.own_session(room)?;
            }
            passed.store(true, Ordering::Release);
            match report.of("action") {
                "bind" => Ok((report.bind(room, provider)?, Vec::new())),
                _ => report.observe(room, provider, sources),
            }
        });
        let (answer, moved) = match done.await {
            Err(error) if identified.load(Ordering::Acquire) => return uncached(Err(error)),
            done => done?,
        };
        if !moved.is_empty() {
            self.chat.changed();
            // Whoever tells what it uses does not wait for the agents that go on because of it.
            let teams = self.teams.clone();
            tokio::spawn(async move {
                if let Err(error) = teams.quota_changed(&moved).await {
                    let line = format!("[fleet-recovery] {error}");
                    teams.log(&line);
                }
            });
        }
        Ok(private(answer))
    }

    /// The program that tells what its sessions used.
    async fn teller(&self, request: &Request, agent: &str) -> Result<String> {
        let cli = self.clients.report(request, agent).await?;
        let tells = PROGRAMS.contains(&cli.as_str());
        check(tells, "Esta CLI no reporta consumo", 403)?;
        Ok(cli)
    }

    async fn links(&self, request: &Request) -> Result<JsValue> {
        let query: Value = parse(&WHOSE, Some(&request.query.to_serde()))?;
        let agent = query["agent_id"].as_str().unwrap_or_default();
        let cli = self.teller(request, agent).await?;
        let found = self
            .chat
            .store
            .read(move |sql| consumption::links(sql, &cli));
        Ok(value([("items", found.await?)]))
    }

    async fn ingest(&self, request: &Request) -> Result<Response> {
        let batch: Batch = parse(&BATCH, body(request).as_ref())?;
        let cli = self.teller(request, &batch.agent_id).await?;
        let own = batch.events.iter().all(|event| event.cli_kind == cli);
        check(own, "El lote contiene consumo de otra CLI", 403)?;
        let inserted = self.chat.write(move |room| {
            consumption::ingest(room.sql, &cli, &batch.events, batch.cursor.as_ref())
        });
        let told = |inserted| value([("inserted", JsValue::Number(inserted))]);
        uncached(
            inserted
                .await
                .map(|inserted| Response::json(200, told(inserted))),
        )
    }

    async fn show(&self, path: &str, request: &Request) -> Result<Response> {
        let now = self.chat.store.context.clock.now_ms();
        let query = request.query.to_serde();
        let schema = match path {
            SUMMARY => &SUMMED,
            SERIES => &CHARTED,
            _ => &SINCE,
        };
        let one = request.param("hubSessionId").unwrap_or_default().to_owned();
        if path == AGENT {
            let _: Value = parse(&ONE, Some(&json!({ "hubSessionId": one })))?;
        }
        let query: Value = parse(schema, Some(&query))?;
        let range = Range::named(query["range"].as_str());
        let scope = Scope {
            range,
            now,
            sessions: None,
            project: query["project_id"].as_str().map(str::to_owned),
        };
        let path = path.to_owned();
        let shown = self.chat.store.read(move |sql| match path.as_str() {
            SUMMARY => {
                let group = match query["group"].as_str() {
                    Some("cli") => Group::Cli,
                    Some("origin") => Group::Origin,
                    _ => Group::Agent,
                };
                let lines = spending::summary(sql, &scope, group)?;
                Ok(items(lines.iter().map(spending::Line::told).collect()))
            }
            SERIES => {
                let offset = query["tz_offset_minutes"].as_f64().unwrap_or_default() as i64;
                let mut charts = Vec::new();
                let mut chart = |cli: &str, unit: &str, bars: &[(i64, Option<f64>)]| {
                    charts.push(value([
                        ("cli_kind", js(cli)),
                        ("unit", js(unit)),
                        ("points", spending::filled(&scope, bars, offset)),
                    ]));
                };
                for cli in PROGRAMS {
                    let bars = spending::series(sql, &scope, Some(cli), offset)?;
                    for unit in ["tokens", "credits"] {
                        let own = bars.iter().filter(|bar| bar.unit == unit);
                        let own: Vec<_> = own.map(spending::Bar::amount).collect();
                        if !own.is_empty() {
                            chart(cli, unit, &own);
                        }
                    }
                }
                let bars = spending::series(sql, &scope, None, offset)?;
                let paid = bars.iter().filter(|bar| bar.unit == "tokens");
                let paid: Vec<_> = paid.map(spending::Bar::price).collect();
                chart("cost", "usd", &paid);
                Ok(items(charts))
            }
            _ => {
                let query = "SELECT 1 AS ok FROM chat_sessions WHERE id=$1";
                let there = exists(sql, query, &[one.as_str().into()])?;
                check(there, "La sesión no existe", 404)?;
                let mut told = spending::detail(sql, &one, range, now)?.told();
                spending::facts(sql, &one, range, now, &mut told)?;
                Ok(told.into_value())
            }
        });
        uncached(shown.await.map(|shown| Response::json(200, shown)))
    }

    /// At the start and then once a day.
    fn clean(&self, stopped: Cancel) {
        let store = self.chat.store.clone();
        tokio::spawn(async move {
            let mut days = interval(DAY);
            days.set_missed_tick_behavior(MissedTickBehavior::Delay);
            while stopped.or(days.tick()).await.is_some() {
                let context = &store.context;
                if !context.switches.enabled(ModuleId::Agents) {
                    continue;
                }
                let now = context.clock.now_ms();
                let pruned = store.change(move |sql| consumption::prune(sql, now)).await;
                if let Err(error) = pruned {
                    context.signals.log(&format!("[usage] retention: {error}"));
                }
            }
        });
    }
}

impl Module for Usage {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async move {
            let agent = call.caller.agent;
            let answer = match call.operation.as_str() {
                "usage_status" => self.status(call.input, agent).await?,
                "usage_self" => self.look(false, call.input, agent).await?,
                "usage_team" => self.look(true, call.input, agent).await?,
                _ => return Err(ContractError::internal()),
            };
            Ok(answer)
        })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move {
            Ok(match route.path {
                OF_SESSION => self.report(true, &request).await?,
                OF_PROGRAM => self.report(false, &request).await?,
                LINKS => self.links(&request).await.map(private)?,
                INGEST => self.ingest(&request).await?,
                path => self.show(path, &request).await?,
            })
        })
    }

    fn start(&self) {
        let (stop, stopped) = Cancel::pair();
        let mut cleaning = self.cleaning.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(before) = cleaning.replace(stop) {
            before.cancel();
        }
        self.clean(stopped);
    }

    fn close(&self) -> Reply<'_, ()> {
        let cleaning = self
            .cleaning
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        Box::pin(async move {
            if let Some(cleaning) = cleaning {
                cleaning.cancel();
            }
            Ok(())
        })
    }
}
