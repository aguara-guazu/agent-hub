//! The schedules of this crate and of 1.0.3 over the same steps, each on a memory of its own.
//! Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::schedules::activation::{Activations, Session, Sessions};
use hub_memory::schedules::admin::{Admin, Waker};
use hub_memory::schedules::contract::{
    Availabilities, Availability, DecisionRequest, DeliveryReceipt, Effects, Refusal, Teams,
    Templates,
};
use hub_memory::schedules::git::{Git, Probe};
use hub_memory::schedules::operations::Schedules;
use hub_memory::schedules::templates::{CustomSynthesis, Reminder};
use hub_memory::sql::{json as row_json, read, write};
use hub_memory::store::Store;
use hub_memory::{
    AgentContext, Body, Call, Caller, Cancel, Clock, Doors, Error, Module, Registry, Reply,
    Request, Response, Scope, Signals, Switches,
};
use regress::Regex;
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    automations_off: AtomicBool,
    availability: Mutex<Value>,
    woken: Mutex<Vec<String>>,
    git: Mutex<serde_json::Map<String, Value>>,
    sessions: Mutex<serde_json::Map<String, Value>>,
    teams: Mutex<Vec<String>>,
    teams_fail: AtomicBool,
}

/// Replies of a scripted git: by directory and arguments, or by arguments alone.
impl Git for World {
    fn run<'a>(&'a self, args: &'a [&'a str], directory: &'a Path) -> Reply<'a, Probe, Error> {
        let table = self.git.lock().unwrap();
        let line = args.join(" ");
        let reply = table
            .get(&format!("{}|{line}", directory.display()))
            .or_else(|| table.get(&line));
        let probe = reply.map_or_else(
            || Probe {
                code: Some(1),
                stdout: String::new(),
            },
            |reply| Probe {
                code: reply["code"].as_i64().map(|code| code as i32),
                stdout: reply["stdout"].as_str().unwrap_or_default().to_owned(),
            },
        );
        Box::pin(async { Ok(probe) })
    }
}

impl Sessions for World {
    fn session<'a>(
        &'a self,
        agent: &'a AgentContext,
        _: Option<&'a str>,
    ) -> Reply<'a, Option<Session>, Error> {
        let table = self.sessions.lock().unwrap();
        let session = table.get(&agent.agent_id).map(|row| Session {
            id: row["id"].as_str().unwrap().to_owned(),
            channel_id: row["channel_id"].as_str().unwrap().to_owned(),
            left: !row["closed_at"].is_null(),
        });
        Box::pin(async { Ok(session) })
    }
}

impl World {
    fn team(&self, line: String) -> Result<(), ContractError> {
        self.teams.lock().unwrap().push(line);
        match self.teams_fail.load(Ordering::SeqCst) {
            true => Err(ContractError::internal()),
            false => Ok(()),
        }
    }
}

impl Teams for World {
    fn lead<'a>(&'a self, project: &'a str) -> Reply<'a, ()> {
        let answer = self.team(format!("lead {project}"));
        Box::pin(async { answer })
    }
    fn stop_leading<'a>(&'a self, project: &'a str) -> Reply<'a, ()> {
        self.teams.lock().unwrap().push(format!("stop {project}"));
        Box::pin(async { Ok(()) })
    }
    fn close_derived<'a>(
        &'a self,
        project: Option<&'a str>,
        reason: &'a str,
    ) -> Reply<'a, JsValue> {
        let project = project.unwrap_or("all");
        self.teams
            .lock()
            .unwrap()
            .push(format!("close {project} {reason}"));
        let none = JsValue::from(&json!({ "closed": [], "failed": [] }));
        Box::pin(async { Ok(none) })
    }
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl Switches for World {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Schedules || !self.automations_off.load(Ordering::SeqCst)
    }
    fn collaboration(&self) -> bool {
        true
    }
}

impl Signals for World {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

impl Waker for World {
    fn wake(&self) {
        self.woken.lock().unwrap().push("wake".into());
    }
    fn stop_run<'a>(&'a self, schedule: &'a str) -> Reply<'a, (), Error> {
        self.woken.lock().unwrap().push(format!("stop {schedule}"));
        Box::pin(async { Ok(()) })
    }
}

impl Effects for World {
    fn available(&self) -> Reply<'_, Availabilities, Error> {
        let said = self.availability.lock().unwrap().clone();
        let one = |value: &Value| Availability {
            available: value["available"] == true,
            reason: value["reason"].as_str().map(str::to_owned),
            destination: value["destination"].as_str().map(str::to_owned),
        };
        let answer = match said {
            Value::Null => Availabilities::not_connected(),
            said => Availabilities {
                gmail_self: one(&said["gmail_self"]),
                slack_self: one(&said["slack_self"]),
            },
        };
        Box::pin(async { Ok(answer) })
    }
    fn deliver<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: f64,
    ) -> Reply<'a, DeliveryReceipt, Error> {
        unreachable!("no run is executed")
    }
    fn prepare_decision(&self, _: DecisionRequest) -> Reply<'_, String, Refusal> {
        unreachable!("no run is executed")
    }
    fn revoke_all(&self) -> Reply<'_, usize, Error> {
        unreachable!("no run is executed")
    }
    fn reply_tick(&self) -> Reply<'_, Option<JsValue>, Error> {
        unreachable!("no run is executed")
    }
    fn action_tick(&self) -> Reply<'_, Option<JsValue>, Error> {
        unreachable!("no run is executed")
    }
    fn pending_responses(
        &self,
    ) -> Reply<'_, Vec<hub_memory::schedules::contract::AttentionLine>, Error> {
        unreachable!("no run is executed")
    }
    fn carryover_items(
        &self,
    ) -> Reply<'_, Vec<hub_memory::schedules::contract::AttentionLine>, Error> {
        unreachable!("no run is executed")
    }
}

/// The switches the registry reads: without agents, so that no call records its session.
struct Admitted;

impl Switches for Admitted {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Agents
    }
    fn collaboration(&self) -> bool {
        true
    }
}

struct Owner;

impl Doors for Owner {
    fn session<'a>(&'a self, _: &'a Request) -> Reply<'a, String> {
        Box::pin(async { Ok("owner-user".into()) })
    }
    fn update<'a>(&'a self, _: &'a Request) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn agent(value: &Value) -> Option<AgentContext> {
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    Some(AgentContext {
        agent_id: text("agent_id")?,
        cli_kind: text("cli_kind")?,
        client: text("client")?,
        session_id: text("session_id")?,
        cwd: text("cwd"),
        orca_workspace_id: None,
    })
}

/// Replaces `@step.path` and `{@step.path}` with what a previous step answered.
fn fill(answers: &[Value], value: &Value) -> Value {
    let of = |reference: &str| {
        let mut parts = reference.trim_start_matches('@').split('.');
        let step: usize = parts.next().unwrap().parse().unwrap();
        parts.fold(answers[step].clone(), |found, key| {
            match key.parse::<usize>() {
                Ok(index) => found[index].clone(),
                Err(_) => found[key].clone(),
            }
        })
    };
    match value {
        Value::String(text) if text.starts_with('@') => of(text),
        Value::String(text) => {
            let pattern = Regex::new(r"\{(@[^}]+)\}").unwrap();
            let mut filled = text.clone();
            for found in pattern.find_iter(text) {
                let part = &text[found.range()];
                let value = of(part.trim_matches(['{', '}']));
                filled = filled.replace(part, value.as_str().unwrap_or("missing"));
            }
            Value::String(filled)
        }
        Value::Array(items) => items.iter().map(|item| fill(answers, item)).collect(),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), fill(answers, item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn failure(error: &ContractError) -> Value {
    let mut answer = json!({ "status": error.status, "detail": error.message });
    for (name, value) in [
        ("code", &error.code),
        ("field", &error.field),
        ("reason", &error.reason),
    ] {
        if let Some(value) = value {
            answer[name] = json!(value);
        }
    }
    answer
}

fn request(url: &str, template: &str, body: Option<&Value>) -> Request {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let params = template
        .split('/')
        .zip(path.split('/'))
        .filter_map(|(name, value)| Some((name.strip_prefix(':')?.to_owned(), value.to_owned())))
        .collect();
    let query = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.into(), JsValue::String(value.into())))
        .collect();
    Request {
        params,
        query: JsValue::Object(query),
        headers: Vec::new(),
        body: body.map(JsValue::from),
        actor: None,
        cancel: Cancel::never(),
    }
}

fn matches(template: &str, url: &str) -> bool {
    let path = url.split('?').next().unwrap_or(url);
    template.split('/').count() == path.split('/').count()
        && template
            .split('/')
            .zip(path.split('/'))
            .all(|(name, value)| name.starts_with(':') || name == value)
}

async fn ours(memory: &Path, steps: &[Value], zone: &'static str) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    let templates: Templates = vec![
        Arc::new(Reminder),
        Arc::new(CustomSynthesis {
            store: store.clone(),
        }),
    ];
    let admin = Admin {
        store: store.clone(),
        templates: Arc::new(templates),
        effects: Some(world.clone()),
        zone: Arc::new(move || zone.to_owned()),
        waker: world.clone(),
    };
    let activations = Activations {
        store: store.clone(),
        sessions: world.clone(),
        teams: Some(world.clone()),
        admin: admin.clone(),
        git: world.clone(),
    };
    let schedules = Arc::new(Schedules::new(admin, activations));
    let modules: Vec<Arc<dyn Module>> = vec![schedules];
    // The registry keeps the module on, so that the admission of the module itself is reached.
    let registry = Registry::new(modules, Arc::new(store), Arc::new(Admitted), || {}).unwrap();
    // The more specific templates first, as the router of the server chooses them.
    let mut routes: Vec<_> = registry.routes().collect();
    routes.sort_by_key(|(_, route)| route.path.matches(':').count());

    let (mut lines, mut answers) = (Vec::new(), Vec::new());
    for step in steps {
        let mut answer = JsValue::Null;
        if let Some(at) = step["clock"].as_str() {
            world.now.store(parse_date(at).unwrap(), Ordering::SeqCst);
        } else if let Some(query) = step["sql"].as_str() {
            let query = query.to_owned();
            write(&db, move |sql| Ok(sql.query(&query, &[]).map(drop)?))
                .await
                .unwrap();
        } else if let Some(on) = step["automations"].as_bool() {
            world.automations_off.store(!on, Ordering::SeqCst);
        } else if let Some(replies) = step["git"].as_object() {
            world.git.lock().unwrap().extend(replies.clone());
        } else if let Some(known) = step["sessions"].as_object() {
            world.sessions.lock().unwrap().extend(known.clone());
        } else if let Some(fail) = step["teams_fail"].as_bool() {
            world.teams_fail.store(fail, Ordering::SeqCst);
        } else if step["teams"] == true {
            let log = world.teams.lock().unwrap().drain(..).collect::<Vec<_>>();
            answer = JsValue::from(&json!({ "teams": log }));
        } else if let Some(said) = step.get("availability") {
            *world.availability.lock().unwrap() = said.clone();
        } else if let Some(tool) = step["tool"].as_str() {
            let call = Call {
                operation: tool.to_owned(),
                raw: Some(JsValue::from(&fill(&answers, &step["args"]))),
                input: Value::Null,
                caller: Caller {
                    actor: "mcp".into(),
                    agent: agent(&step["agent"]),
                },
                scope: Scope::default(),
                cancel: Cancel::never(),
            };
            answer = match registry.call(call).await {
                Ok(value) => JsValue::Object(vec![("ok".into(), value)]),
                Err(error) => JsValue::from(&json!({ "error": failure(&error) })),
            };
        } else {
            let http = fill(&answers, &step["http"]);
            let (method, url) = http.as_str().unwrap().split_once(' ').unwrap();
            let (id, route) = routes
                .iter()
                .find(|(_, route)| route.method == method && matches(route.path, url))
                .unwrap_or_else(|| panic!("no route for {method} {url}"));
            let body = step.get("body").map(|body| fill(&answers, body));
            let sent = request(url, route.path, body.as_ref());
            answer = match registry.handle(*id, sent, &Owner).await {
                Ok(Response {
                    status,
                    body: Body::Json(value),
                    ..
                }) => JsValue::Object(vec![
                    ("status".into(), JsValue::Number(f64::from(status))),
                    ("ok".into(), value),
                ]),
                Ok(other) => panic!("{other:?}"),
                Err(error) => JsValue::from(&json!({ "error": failure(&error) })),
            };
        }
        let seen = answer.to_serde();
        answers.push(seen.get("ok").cloned().unwrap_or(seen));
        lines.push(stringify(&answer));
    }
    for table in [
        "schedules",
        "schedule_runs",
        "schedule_events",
        "schedule_constraints",
        "schedule_artifacts",
        "schedule_deliveries",
        "project_automation",
        "project_delegations",
        "project_repositories",
        "push_candidates",
    ] {
        let rows = read(&db, move |sql| {
            let rows = sql.query(&format!("SELECT * FROM {table} ORDER BY rowid"), &[])?;
            rows.iter().map(row_json).collect::<Result<Vec<_>, _>>()
        })
        .await
        .unwrap();
        lines.push(stringify(&JsValue::Array(rows)));
    }
    db.close();
    lines
}

/// Ids and digests become their order of appearance.
fn numbered(lines: &[String]) -> Vec<String> {
    let pattern =
        Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}").unwrap();
    let mut seen: Vec<String> = Vec::new();
    lines
        .iter()
        .map(|line| {
            let mut out = line.clone();
            let found: Vec<String> = pattern
                .find_iter(line)
                .map(|found| line[found.range()].to_owned())
                .collect();
            for id in found {
                let at = seen
                    .iter()
                    .position(|known| *known == id)
                    .unwrap_or_else(|| {
                        seen.push(id.clone());
                        seen.len() - 1
                    });
                out = out.replace(&id, &format!("#{at}"));
            }
            out
        })
        .collect()
}

/// Replaces the instants `now()` of SQL writes, which follow the real clock on both sides.
fn unclocked(lines: Vec<String>) -> Vec<String> {
    const HOUR_MS: i64 = 3_600_000;
    let pattern = Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z").unwrap();
    let real = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    lines
        .into_iter()
        .map(|line| {
            let mut out = line.clone();
            for found in pattern.find_iter(&line) {
                let at = &line[found.range()];
                if parse_date(at).is_some_and(|at| (at - real).abs() < HOUR_MS) {
                    out = out.replace(at, "now");
                }
            }
            out
        })
        .collect()
}

async fn compare(steps: &[Value], zone: &'static str) {
    let folder = std::env::temp_dir().join(format!("hub-schedules-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("schedules-reference.mjs"))
        .arg(&theirs)
        .arg(&file)
        .env("REPOSITORY", repository())
        .env("TZ", zone)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| stringify(&parse(line).unwrap()))
        .collect();
    let (ours, expected) = (
        unclocked(numbered(&ours(&mine, steps, zone).await)),
        unclocked(numbered(&expected)),
    );
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        let step = steps
            .get(at)
            .map_or_else(|| "a table".to_owned(), Value::to_string);
        assert_eq!(ours, expected, "{zone}, line {at}: {step}");
    }
    assert_eq!(ours.len(), expected.len());
}

const PROJECT: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";
const NOTHING: &str = "99999999-9999-4999-8999-999999999999";

fn steps() -> Vec<Value> {
    let one = json!({ "agent_id": "agent-one", "cli_kind": "claude_code", "client": "claude", "session_id": "session-one", "cwd": "/synthetic/work" });
    let two = json!({ "agent_id": "agent-two", "cli_kind": "kiro", "client": "kiro", "session_id": "session-two" });
    let runner = json!({ "agent_id": "agent-run", "cli_kind": "hub_run_action", "client": "hub", "session_id": "session-run" });
    let mut steps: Vec<Value> = Vec::new();
    let mut step = |value: Value| {
        steps.push(value);
        format!("@{}", steps.len() - 1)
    };
    step(json!({ "clock": "2026-09-04T13:20:07.123Z" }));
    step(
        json!({ "sql": format!("INSERT INTO entities(id,kind,title) VALUES('{PROJECT}','project','Alfa'),('{OTHER}','company','Beta')") }),
    );
    step(
        json!({ "sql": "INSERT INTO agent_sessions(id,agent_id,agent_label,cli_kind) VALUES('session-one','agent-one','Agente uno','claude_code')" }),
    );
    let reminder = |request: &str, message: &str, recurrence: Value| json!({ "project_id": PROJECT, "template": "reminder", "title": "  Revisar  ", "params": { "message": message }, "recurrence": recurrence, "request_id": request });
    let daily = json!({ "type": "daily", "time": "00:30", "weekdays": [1, 6, 7] });
    let create = |agent: &Value, args: Value| json!({ "tool": "schedule_create", "agent": agent, "args": args });
    let first = step(create(
        &one,
        reminder("r1", " Mirar el <panel> ", daily.clone()),
    ));
    step(create(&one, reminder("r1", "otra cosa", daily.clone())));
    step(create(
        &one,
        reminder("r2", "MIRAR EL <PANEL>", daily.clone()),
    ));
    step(create(&runner, reminder("r3", "x", daily.clone())));
    step(json!({ "tool": "schedule_create", "args": reminder("r3", "x", daily.clone()) }));
    for (request, changes) in [
        ("e1", json!({ "params": { "message": "" } })),
        ("e2", json!({ "params": { "message": "a", "extra": 1 } })),
        ("e3", json!({ "project_id": null })),
        ("e4", json!({ "project_id": OTHER })),
        ("e5", json!({ "project_id": NOTHING })),
        (
            "e6",
            json!({ "recurrence": { "type": "interval", "minutes": 4 } }),
        ),
        (
            "e7",
            json!({ "recurrence": { "type": "once", "at": "2026-09-04T13:20:07.000Z" } }),
        ),
        (
            "e8",
            json!({ "recurrence": { "type": "once", "at": "2028-09-04T13:20:07Z" } }),
        ),
        ("e9", json!({ "expires_at": "2026-09-01T00:00:00Z" })),
        ("e10", json!({ "delivery": ["slack_self"] })),
        ("e11", json!({ "delivery": ["gmail_self"] })),
        ("e12", json!({ "template": "team_health" })),
        ("e13", json!({ "surplus": true })),
    ] {
        let mut args = reminder(request, "distinto", daily.clone());
        for (key, value) in changes.as_object().unwrap() {
            match value {
                Value::Null => drop(args.as_object_mut().unwrap().remove(key)),
                value => args[key] = value.clone(),
            }
        }
        step(create(&one, args));
    }
    let topic = |request: &str, topic: &str, recurrence: Value| json!({ "project_id": PROJECT, "template": "custom_synthesis", "title": "Estado", "instructions": "breve", "params": { "topic": topic }, "recurrence": recurrence, "request_id": request });
    step(create(
        &one,
        topic(
            "s0",
            "riesgos",
            json!({ "type": "interval", "minutes": 30 }),
        ),
    ));
    step(
        json!({ "availability": { "gmail_self": { "available": true, "destination": "persona@example.test" }, "slack_self": { "available": false, "reason": "tool_off" } } }),
    );
    let mut mailed = topic(
        "s1",
        "Riesgos",
        json!({ "type": "once", "at": "2026-09-05T09:00:00-03:00" }),
    );
    mailed["delivery"] = json!(["hub_inbox", "gmail_self"]);
    mailed["misfire"] = json!("skip");
    mailed["expires_at"] = json!("2026-12-01T00:00:00Z");
    let second = step(create(&two, mailed));
    step(json!({ "availability": null }));
    let id = |from: &str| format!("{from}.schedule.id");
    let act = |tool: &str, agent: &Value, schedule: &str, revision: u32, extra: Value| {
        let mut args = json!({ "schedule_id": id(schedule), "expected_revision": revision });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        json!({ "tool": tool, "agent": agent, "args": args })
    };
    step(json!({ "clock": "2026-09-04T13:25:00.000Z" }));
    step(act(
        "schedule_update",
        &one,
        &first,
        9,
        json!({ "title": "x" }),
    ));
    step(act(
        "schedule_update",
        &one,
        &first,
        1,
        json!({ "title": "Nuevo", "instructions": "i", "recurrence": { "type": "interval", "minutes": 45 }, "params": { "message": "otro" }, "misfire": "skip", "expires_at": null }),
    ));
    step(act(
        "schedule_pause",
        &one,
        &first,
        2,
        json!({ "reason": " descanso " }),
    ));
    step(act("schedule_pause", &one, &first, 3, json!({})));
    step(act("schedule_run_now", &one, &first, 3, json!({})));
    step(
        json!({ "tool": "schedule_run_now", "agent": &one, "args": { "schedule_id": id(&first), "request_id": "n1" } }),
    );
    step(act("schedule_resume", &two, &first, 3, json!({})));
    step(act("schedule_resume", &two, &first, 4, json!({})));
    let ran = step(
        json!({ "tool": "schedule_run_now", "agent": &one, "args": { "schedule_id": id(&first), "request_id": "n2" } }),
    );
    step(
        json!({ "tool": "schedule_run_now", "agent": &one, "args": { "schedule_id": id(&first), "request_id": "n2" } }),
    );
    step(
        json!({ "tool": "schedule_run_now", "agent": &one, "args": { "schedule_id": id(&first), "request_id": "n3" } }),
    );
    let human = |method: &str, path: String, body: Value| json!({ "http": format!("{method} /api/memory/{path}"), "body": body });
    let of = |schedule: &str, end: &str| format!("schedules/{{{}}}/{end}", id(schedule));
    step(human(
        "POST",
        of(&first, "pause"),
        json!({ "expected_revision": 4, "reason": "mía" }),
    ));
    step(act("schedule_resume", &one, &first, 5, json!({})));
    step(human(
        "POST",
        of(&first, "resume"),
        json!({ "expected_revision": 5 }),
    ));
    step(human(
        "PUT",
        of(&first, "recurrence"),
        json!({ "expected_revision": 6, "recurrence": { "type": "daily", "time": "23:45" } }),
    ));
    step(human(
        "PUT",
        of(&first, "delivery"),
        json!({ "expected_revision": 7, "delivery": ["app_window"] }),
    ));
    step(act(
        "schedule_update",
        &one,
        &first,
        8,
        json!({ "delivery": ["hub_inbox"] }),
    ));
    step(human(
        "PUT",
        of(&first, "delivery"),
        json!({ "expected_revision": 8, "delivery": ["hub_inbox", "slack_self"] }),
    ));
    step(human(
        "POST",
        of(&first, "run_now"),
        json!({ "request_id": "h1" }),
    ));
    step(human(
        "POST",
        of(&first, "cancel"),
        json!({ "expected_revision": 8, "scope": "target", "reason": "ya no" }),
    ));
    step(create(&one, reminder("r4", "otro", daily.clone())));
    step(act("schedule_delete", &one, &first, 9, json!({})));
    step(human(
        "POST",
        of(&first, "restore"),
        json!({ "expected_revision": 8 }),
    ));
    step(json!({ "clock": "2026-09-04T13:30:00.000Z" }));
    step(human(
        "POST",
        of(&first, "restore"),
        json!({ "expected_revision": 9 }),
    ));
    step(human(
        "POST",
        of(&first, "cancel"),
        json!({ "expected_revision": 10, "scope": "template_project" }),
    ));
    step(create(&two, reminder("r5", "uno más", daily.clone())));
    step(json!({ "clock": "2026-09-04T13:41:00.000Z" }));
    step(human(
        "POST",
        of(&first, "restore"),
        json!({ "expected_revision": 11 }),
    ));
    let constraints = step(json!({ "http": "GET /api/memory/schedule-constraints" }));
    step(
        json!({ "http": format!("POST /api/memory/schedule-constraints/{{{constraints}.items.0.id}}/lift") }),
    );
    step(
        json!({ "http": format!("POST /api/memory/schedule-constraints/{{{constraints}.items.0.id}}/lift") }),
    );
    let sixth = step(create(&two, reminder("r6", "uno más", daily.clone())));
    step(act(
        "schedule_delete",
        &two,
        &second,
        1,
        json!({ "reason": "listo" }),
    ));
    for revision in [1, 2] {
        step(human(
            "POST",
            of(&second, "restore"),
            json!({ "expected_revision": revision }),
        ));
    }
    step(act("schedule_pause", &two, &sixth, 1, json!({})));
    step(create(&one, reminder("r8", "uno más", daily.clone())));
    step(
        json!({ "sql": "UPDATE schedules SET next_run_at='2026-09-04T00:00:00.000Z' WHERE state='paused'" }),
    );
    step(create(&one, reminder("r9", "activo", daily.clone())));
    step(json!({ "tool": "schedule_list", "agent": &one, "args": {} }));
    step(json!({ "automations": false }));
    step(create(&two, reminder("r7", "apagadas", daily.clone())));
    step(json!({ "automations": true }));
    for args in [
        json!({}),
        json!({ "created_by_me": true }),
        json!({ "state": "cancelled", "limit": 1, "offset": 1 }),
        json!({ "project_id": PROJECT }),
        json!({ "limit": 0 }),
    ] {
        step(json!({ "tool": "schedule_list", "agent": &one, "args": args }));
    }
    step(json!({ "tool": "schedule_get", "agent": &one, "args": { "schedule_id": id(&first) } }));
    step(
        json!({ "tool": "schedule_get", "agent": &one, "args": { "schedule_id": id(&first), "runs": 0 } }),
    );
    step(json!({ "tool": "schedule_runs", "agent": &one, "args": {} }));
    step(
        json!({ "tool": "schedule_runs", "agent": &one, "args": { "run_id": format!("{ran}.run_id") } }),
    );
    for url in [
        "schedules".to_owned(),
        "schedules?state=cancelled&limit=2".to_owned(),
        "schedules?limit=201".to_owned(),
        "schedules/runs".to_owned(),
        format!("schedules/runs?project_id={PROJECT}&state=skipped&limit=1"),
        "schedules/runs?unread=true".to_owned(),
        format!("schedules/runs/{{{ran}.run_id}}"),
        "schedules/runs/nada".to_owned(),
        "schedules/feed".to_owned(),
        "schedules/feed?after=3".to_owned(),
        "schedules/feed?after=999".to_owned(),
        "schedule-constraints?limit=1".to_owned(),
    ] {
        step(json!({ "http": format!("GET /api/memory/{url}") }));
    }
    let run = format!("{ran}.run_id");
    step(
        json!({ "sql": "INSERT INTO schedule_artifacts(id,run_id,kind,title,body_md,items,snapshot_refs,effects,created_at) SELECT '33333333-3333-4333-8333-333333333333',id,'report','T','b','[{\"ordinal\":1}]','[]','[]','2026-09-04T13:41:00.000Z' FROM schedule_runs ORDER BY rowid LIMIT 2" }),
    );
    step(
        json!({ "sql": "INSERT INTO schedule_deliveries(id,run_id,target,state,created_at,updated_at) SELECT '44444444-4444-4444-8444-444444444444',run_id,'hub_inbox','sent',created_at,created_at FROM schedule_artifacts LIMIT 1" }),
    );
    step(json!({ "http": "GET /api/memory/schedules/runs?unread=true" }));
    step(json!({ "http": format!("PUT /api/memory/schedules/runs/{{{run}}}/read") }));
    step(json!({ "http": format!("DELETE /api/memory/schedules/runs/{{{run}}}/read") }));
    step(human(
        "POST",
        "schedules/runs/read".into(),
        json!({ "read": true, "run_ids": [&run, &run, NOTHING] }),
    ));
    step(human(
        "POST",
        "schedules/runs/read".into(),
        json!({ "read": false, "run_ids": [&run] }),
    ));
    step(human(
        "POST",
        "schedules/runs/read".into(),
        json!({ "read": true, "all": true, "project_id": PROJECT }),
    ));
    step(human(
        "POST",
        "schedules/runs/read".into(),
        json!({ "read": false, "all": true }),
    ));
    step(json!({ "http": "GET /api/memory/schedules/runs?unread=false" }));
    step(human("POST", "schedules/kick".into(), json!({})));
    let fill_up = |prefix: &str, agent: &str, missing: String| json!({ "sql": format!("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100) INSERT INTO schedules(id,scope,project_id,template,template_version,kind,title,instructions,params,recurrence,delivery,misfire,grace_minutes,target_key,state,revision,created_by_kind,created_by_agent,created_by_session,origin,created_at,updated_at) SELECT printf('{prefix}-aaaa-4aaa-8aaa-%012d',i),'project','{OTHER}','reminder',1,'notice','R','','{{}}','{{\"type\":\"daily\",\"time\":\"10:00\"}}','[]','skip',120,printf('{prefix}%d',i),'paused',1,'agent','{agent}','filler','{{}}','2026-09-01T00:00:00.000Z','2026-09-01T00:00:00.000Z' FROM n WHERE i<={missing}") });
    let live = "SELECT count(*) FROM schedules WHERE state IN ('active','paused')";
    step(fill_up(
        "aaaaaaaa",
        "agent-one",
        format!("20-({live} AND created_by_agent='agent-one')"),
    ));
    step(create(&one, reminder("q1", "cupo propio", daily.clone())));
    step(fill_up("bbbbbbbb", "agent-other", format!("100-({live})")));
    step(create(&two, reminder("q2", "cupo total", daily.clone())));
    steps
}

const CHANNEL: &str = "55555555-5555-4555-8555-555555555555";
const ELSEWHERE: &str = "66666666-6666-4666-8666-666666666666";
const DELTA: &str = "77777777-7777-4777-8777-777777777777";
const REPOSITORY_ID: &str = "88888888-8888-4888-8888-888888888888";

/// Activation, repositories and push candidates over scripted git replies.
fn automation_steps(first: &str, second: &str) -> Vec<Value> {
    let one = json!({ "agent_id": "agent-one", "cli_kind": "claude_code", "client": "claude", "session_id": "session-one" });
    let two = json!({ "agent_id": "agent-two", "cli_kind": "kiro", "client": "kiro", "session_id": "session-two" });
    let run = json!({ "agent_id": "agent-run", "cli_kind": "schedule", "client": "claude", "session_id": "run" });
    let mut steps = vec![
        json!({ "clock": "2026-09-04T13:20:07.000Z" }),
        json!({ "sql": format!("INSERT INTO entities(id,kind,title) VALUES('{PROJECT}','project','Alfa'),('{OTHER}','company','Beta'),('{DELTA}','project','Delta')") }),
        json!({ "sql": format!("INSERT INTO chat_channels(id,project_id,scope_key,name) VALUES('{CHANNEL}','{PROJECT}','one','Canal'),('{ELSEWHERE}','{DELTA}','two','Ajeno')") }),
        json!({ "sessions": { "agent-one": { "id": "s-one", "channel_id": CHANNEL }, "agent-two": { "id": "s-two", "channel_id": ELSEWHERE } } }),
    ];
    let mut step = |value: Value| {
        steps.push(value);
        format!("@{}", steps.len() - 1)
    };
    let ok = |stdout: &str| json!({ "code": 0, "stdout": stdout });
    let url = "https://example.test/alfa.git";
    let sha = "a".repeat(40);
    let other = "b".repeat(40);
    let top = |path: &str| format!("{path}|rev-parse --show-toplevel");
    step(json!({ "git": {
        top(first): ok(&format!("{first}\n")),
        top(second): ok(&format!("{second}\n")),
        "remote get-url --all origin": ok(&format!("{url}\n")),
        "remote get-url --push --all origin": ok(&format!("{url}\n")),
        "remote get-url --all doble": ok("https://example.test/a.git\nhttps://example.test/b.git\n"),
        "remote get-url --push --all doble": ok("https://example.test/a.git\n"),
        "remote get-url --all claro": ok("http://example.test/a.git\n"),
        "remote get-url --push --all claro": ok("http://example.test/a.git\n"),
        "remote get-url --all secreto": ok("https://u:p@example.test/a.git\n"),
        "remote get-url --push --all secreto": ok("https://u:p@example.test/a.git\n"),
        "remote get-url --all corto": ok("git@example.test:grupo/alfa.git\n"),
        "remote get-url --push --all corto": ok("git@example.test:grupo/alfa.git\n"),
        "remote get-url --all mudo": ok("ssh://git@example.test/mudo.git\n"),
        "remote get-url --push --all mudo": ok("ssh://git@example.test/mudo.git\n"),
        format!("ls-remote --symref {url} HEAD"): ok(&format!("ref: refs/heads/main\tHEAD\n{sha}\tHEAD\n")),
        "ls-remote --symref git@example.test:grupo/alfa.git HEAD": ok(&format!("ref: refs/heads/trunk\tHEAD\n{sha}\tHEAD\n")),
        "for-each-ref --format=%(refname:short) refs/heads/": ok("main\nfeature/x\n\n"),
    } }));
    let http = |method: &str, path: String, body: Value| json!({ "http": format!("{method} /api/memory/projects/{path}"), "body": body });
    let get = |path: String| json!({ "http": format!("GET /api/memory/projects/{path}") });
    let repositories = format!("{PROJECT}/repositories");
    let entry = |path: &str, remote: Option<&str>, branches: Value| {
        let mut entry = json!({ "repo_path": path, "allowed_branches": branches });
        if let Some(remote) = remote {
            entry["remote_name"] = json!(remote);
        }
        entry
    };
    step(get(format!("{PROJECT}/automation")));
    step(get(format!("{NOTHING}/automation")));
    step(get(format!("{OTHER}/automation")));
    step(get("nada/automation".into()));
    for (path, remote, branches) in [
        ("relativo", None, json!(["feature/*"])),
        ("/no/existe/nunca", None, json!(["feature/*"])),
        (first, Some("-x"), json!(["feature/*"])),
        (first, Some("doble"), json!(["feature/*"])),
        (first, Some("claro"), json!(["feature/*"])),
        (first, Some("secreto"), json!(["feature/*"])),
        (first, Some("mudo"), json!(["feature/*"])),
        (first, Some("nadie"), json!(["feature/*"])),
        (first, None, json!([])),
        (first, None, json!(["main"])),
        (first, None, json!(["ma/*", "*"])),
        (first, None, json!(["ok", "a..b"])),
        (first, None, json!(["x.lock"])),
        (first, None, json!(["release/"])),
    ] {
        step(http(
            "POST",
            repositories.clone(),
            entry(path, remote, branches),
        ));
    }
    step(http(
        "POST",
        repositories.clone(),
        json!({ "repo_path": first }),
    ));
    step(http(
        "POST",
        format!("{NOTHING}/repositories"),
        entry(first, None, json!(["feature/*"])),
    ));
    step(http(
        "POST",
        repositories.clone(),
        entry(first, None, json!(["feature/*", "release", "release"])),
    ));
    step(
        json!({ "sql": format!("UPDATE project_repositories SET id='{REPOSITORY_ID}', created_at='2026-09-01T00:00:00.000Z'") }),
    );
    step(http(
        "PUT",
        format!("{repositories}/{REPOSITORY_ID}"),
        json!({ "allowed_branches": ["feature/*"] }),
    ));
    step(http(
        "PUT",
        format!("{repositories}/{REPOSITORY_ID}"),
        json!({ "allowed_branches": ["feature/*"], "remote_name": "corto" }),
    ));
    step(http(
        "PUT",
        format!("{repositories}/{REPOSITORY_ID}"),
        json!({ "allowed_branches": ["feature/*"], "remote_name": "origin" }),
    ));
    step(http(
        "PUT",
        format!("{repositories}/nada"),
        json!({ "allowed_branches": ["feature/*"] }),
    ));
    step(get(format!("{repositories}/branches?repo_path={first}")));
    step(get(format!("{repositories}/branches?repo_path={second}")));
    step(get(format!("{repositories}/branches")));

    let status = |agent: &Value, project: &str| json!({ "tool": "project_automation_status", "agent": agent, "args": { "project_id": project } });
    let spec = json!({ "cli": "claude_code", "model": "modelo", "effort": "high" });
    let document = json!({
        "schema_version": 1,
        "roster": { "coordinator": spec, "project_agent": { "cli": "kiro", "model": " otro " } },
        "item_kinds": ["jira_worklog", "git_push"],
        "repository_ids": [REPOSITORY_ID],
        "limits": { "max_concurrent_plans": 2, "max_runtime_minutes": 60 },
    });
    let activate = |agent: &Value, extra: Value| {
        let mut args = json!({ "project_id": PROJECT, "human_instruction": "Activa el proyecto", "expected_version": null, "delegation": document, "request_id": "r1" });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        json!({ "tool": "project_automation_activate", "agent": agent, "args": args })
    };
    let push = |agent: &Value, extra: Value| {
        let mut args = json!({ "project_id": PROJECT, "repo_path": first, "branch": "feature/x", "local_sha": sha, "reason": "listo\n para   subir", "request_id": "p1" });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        json!({ "tool": "push_propose", "agent": agent, "args": args })
    };
    step(status(&one, PROJECT));
    step(json!({ "tool": "project_automation_status", "args": {} }));
    step(push(&one, json!({})));
    step(activate(&run, json!({})));
    step(activate(&one, json!({ "human_instruction": "   " })));
    step(activate(&one, json!({ "expected_version": 3 })));
    step(activate(&one, json!({ "project_id": NOTHING })));
    step(activate(
        &one,
        json!({ "delegation": { "schema_version": "1" } }),
    ));
    step(activate(&one, json!({ "surplus": true })));
    step(activate(
        &one,
        json!({ "delegation": { "schema_version": 1, "roster": { "coordinator": spec, "project_agent": spec }, "item_kinds": ["git_push"], "repository_ids": [NOTHING], "limits": { "max_concurrent_plans": 1, "max_runtime_minutes": 5 } } }),
    ));
    step(activate(
        &one,
        json!({ "channel": { "name": "Auto", "objective": "Seguir" } }),
    ));
    step(json!({ "teams": true }));
    step(activate(
        &one,
        json!({ "expected_version": 1, "channel": { "name": "Auto", "objective": "Seguir" } }),
    ));
    step(json!({ "teams": true }));
    step(activate(&one, json!({ "expected_version": 1 })));
    step(json!({ "teams": true }));
    step(json!({ "teams_fail": true }));
    step(activate(
        &one,
        json!({ "expected_version": 2, "channel": { "name": "Auto", "objective": "Seguir" } }),
    ));
    step(json!({ "teams_fail": false }));
    step(json!({ "teams": true }));
    step(activate(
        &two,
        json!({ "expected_version": 2, "channel": { "name": "Auto", "objective": "Seguir" } }),
    ));
    step(json!({ "teams": true }));
    step(status(&two, PROJECT));
    step(http(
        "DELETE",
        format!("{repositories}/{REPOSITORY_ID}"),
        json!(null),
    ));
    step(push(&run, json!({})));
    step(push(&one, json!({ "repo_path": second })));
    step(push(&one, json!({ "branch": "main" })));
    step(push(&one, json!({ "branch": "otra" })));
    step(push(&one, json!({ "branch": "feature/" })));
    step(push(&one, json!({ "local_sha": "xyz" })));
    step(push(&one, json!({})));
    step(
        json!({ "git": { format!("{first}|rev-parse --verify --quiet refs/heads/feature/x^{{commit}}"): ok(&format!("{sha}\n")) } }),
    );
    step(push(&one, json!({ "local_sha": other })));
    step(push(&one, json!({})));
    step(push(&two, json!({})));
    step(
        json!({ "git": { format!("{first}|rev-parse --verify --quiet refs/heads/feature/x^{{commit}}"): ok(&format!("{other}\n")) } }),
    );
    step(push(&two, json!({ "local_sha": other })));
    step(status(&one, PROJECT));

    let replace = |entries: Value, digest: String| {
        http(
            "PUT",
            repositories.clone(),
            json!({ "repositories": entries, "expected_ids_digest": digest }),
        )
    };
    let seen = step(get(format!("{PROJECT}/automation")));
    let digest = format!("{seen}.repositories_digest");
    step(replace(json!([]), "0".repeat(64)));
    step(replace(json!([]), "0".repeat(63)));
    step(replace(json!([]), digest.clone()));
    step(replace(
        json!([
            entry(first, None, json!(["feature/*"])),
            entry(first, None, json!(["x"]))
        ]),
        digest.clone(),
    ));
    step(replace(
        json!([
            entry(first, None, json!(["feature/*"])),
            entry(second, None, json!(["x"]))
        ]),
        digest.clone(),
    ));
    step(
        json!({ "sql": format!("UPDATE project_repositories SET id='99999999-8888-4888-8888-888888888888' WHERE repo_path='{second}'") }),
    );
    step(get(format!("{PROJECT}/automation")));
    step(http(
        "DELETE",
        format!("{repositories}/99999999-8888-4888-8888-888888888888"),
        json!(null),
    ));
    step(http("DELETE", format!("{repositories}/nada"), json!(null)));

    let put = |body: Value| http("PUT", format!("{PROJECT}/automation"), body);
    let owner = |version: Value, channel: Value, extra: Value| {
        let mut body = json!({ "enabled": true, "expected_version": version, "channel_id": channel, "document": document });
        for (key, value) in extra.as_object().unwrap() {
            match value {
                Value::Null => drop(body.as_object_mut().unwrap().remove(key)),
                value => body[key] = value.clone(),
            }
        }
        put(body)
    };
    step(owner(json!(3), json!(ELSEWHERE), json!({})));
    step(owner(json!(3), json!(null), json!({ "document": null })));
    step(owner(
        json!(3),
        json!(null),
        json!({ "document": { "schema_version": 2, "item_kinds": [] } }),
    ));
    step(owner(json!(1), json!(null), json!({})));
    step(put(json!({ "enabled": true })));
    step(owner(json!(3), json!(CHANNEL), json!({})));
    step(json!({ "teams": true }));
    // Switched off without revoking the version.
    step(json!({ "sql": "UPDATE project_automation SET enabled=0" }));
    step(push(&one, json!({})));
    step(get(format!("{PROJECT}/automation")));
    step(json!({ "sql": "UPDATE project_automation SET enabled=1" }));
    step(put(
        json!({ "enabled": false, "expected_version": 4, "channel_id": null }),
    ));
    step(json!({ "teams": true }));
    step(put(
        json!({ "enabled": false, "expected_version": null, "channel_id": null }),
    ));
    step(json!({ "teams": true }));
    step(status(&one, PROJECT));
    step(push(&one, json!({})));
    step(activate(&one, json!({ "enabled": true })));
    step(get(format!("{PROJECT}/automation")));
    steps
}

#[tokio::test]
async fn activations_match_the_reference() {
    let folder = std::env::temp_dir().join(format!("hub-repositories-{}", uuid::Uuid::new_v4()));
    let real = |name: &str| {
        let path = folder.join(name);
        std::fs::create_dir_all(&path).unwrap();
        let path = std::fs::canonicalize(path).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let steps = automation_steps(&real("alfa"), &real("beta"));
    compare(&steps, "America/Argentina/Buenos_Aires").await;
    std::fs::remove_dir_all(&folder).unwrap();
}

#[tokio::test]
async fn schedules_match_the_reference() {
    for zone in ["America/Argentina/Buenos_Aires", "America/Santiago"] {
        compare(&steps(), zone).await;
    }
}
