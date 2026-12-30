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
use hub_memory::schedules::admin::{Admin, Waker};
use hub_memory::schedules::contract::{
    Availabilities, Availability, DecisionRequest, DeliveryReceipt, Effects, Refusal, Templates,
};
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
    if let Some(code) = &error.code {
        answer["code"] = json!(code);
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
    let schedules = Arc::new(Schedules::new(Admin {
        store: store.clone(),
        templates: Arc::new(templates),
        effects: Some(world.clone()),
        zone: Arc::new(move || zone.to_owned()),
        waker: world.clone(),
    }));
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
        numbered(&ours(&mine, steps, zone).await),
        numbered(&expected),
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

#[tokio::test]
async fn schedules_match_the_reference() {
    for zone in ["America/Argentina/Buenos_Aires", "America/Santiago"] {
        compare(&steps(), zone).await;
    }
}
