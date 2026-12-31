//! The sources the assistants read, of this crate and of 1.0.3, over the same memory rows and the
//! same scripted answers. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_contracts::assistants::PROFILE;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::assistants::agenda::{self, ReadCalendar, proximity};
use hub_memory::assistants::jira::AssistantJira;
use hub_memory::assistants::signals::{Gh, project_signals, pull_requests};
use hub_memory::assistants::slack::{Channel, Slack, SlackRead, Watched, inspect_thread};
use hub_memory::connectors::calendar_window::CalendarWindow;
use hub_memory::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
use hub_memory::projects::tasks::jira::{JiraPages, JiraReader, JiraRequest};
use hub_memory::sql::write;
use hub_memory::store::Store;
use hub_memory::{Cancel, Clock, Error, JobFailure, Reply};
use hub_store::Secret;
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    closed: AtomicBool,
    answers: Mutex<VecDeque<Value>>,
    requests: Mutex<Vec<Value>>,
    calendar: Mutex<Value>,
    off: Mutex<Value>,
    script: Mutex<Value>,
    database: Mutex<Option<hub_store::Database>>,
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl hub_memory::Switches for World {
    fn enabled(&self, module: ModuleId) -> bool {
        let name = serde_json::to_value(module).unwrap();
        let off = self.off.lock().unwrap();
        !off.as_array().is_some_and(|off| off.contains(&name))
    }
    fn collaboration(&self) -> bool {
        true
    }
}

impl hub_memory::Signals for World {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

impl Web for World {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        let authorization = request
            .headers
            .iter()
            .find(|(name, _)| *name == "Authorization")
            .map(|(_, value)| value.clone());
        let body = match request.body {
            Some(WebBody::Json(body)) => Some(stringify(&body)),
            _ => None,
        };
        self.requests.lock().unwrap().push(json!({ "method": request.method, "url": request.url, "authorization": authorization, "body": body }));
        let next = self.answers.lock().unwrap().pop_front();
        Box::pin(async move {
            let Some(next) = next.filter(|n| *n != "network") else {
                return Err(JobFailure::default());
            };
            let headers = next["headers"].as_object().into_iter().flatten();
            Ok(WebAnswer {
                status: next["status"].as_u64().unwrap_or(200) as u16,
                headers: headers
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                    .collect(),
                body: match &next["body"] {
                    Value::Null => b"{}".to_vec(),
                    body => serde_json::to_vec(body).unwrap(),
                },
            })
        })
    }
}

impl ReadCalendar for World {
    fn read(&self, _: i64) -> Reply<'_, CalendarWindow, Error> {
        let window = self.calendar.lock().unwrap().clone();
        Box::pin(async move {
            if window == "error" {
                return Err(Error::Refused(hub_contracts::ContractError::internal()));
            }
            let list = |key: &str| window[key].as_array().cloned().unwrap_or_default();
            Ok(CalendarWindow {
                slots: list("slots").iter().map(JsValue::from).collect(),
                calendars: list("calendars")
                    .iter()
                    .map(|c| c.as_str().unwrap().to_owned())
                    .collect(),
                unverified: window["unverified"] == true,
            })
        })
    }
}

impl JiraReader for World {
    fn read<'a>(
        &'a self,
        request: JiraRequest,
        pages: &'a dyn JiraPages,
    ) -> Reply<'a, (), JobFailure> {
        let mut asked = json!({ "key": request.key, "site": request.site });
        if !request.issues.is_empty() {
            asked["issueKeys"] = json!(request.issues);
        }
        if let Some(company) = request.company {
            asked["company"] = json!(company);
        }
        self.requests.lock().unwrap().push(sorted(&asked));
        let script = self.script.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(query) = script["sql"].as_str() {
                let (query, db) = (query.to_owned(), self.database.lock().unwrap().clone());
                write(&db.unwrap(), move |sql| {
                    Ok(sql.query(&query, &[]).map(drop)?)
                })
                .await
                .unwrap();
            }
            if let Some(message) = script["fail"].as_str() {
                let error = hub_contracts::ContractError::new(502, message);
                return Err(error.into());
            }
            for page in script["pages"].as_array().into_iter().flatten() {
                let issues = page["issues"].as_array().unwrap();
                let issues = issues.iter().map(JsValue::from).collect();
                pages.page(issues, page["site"].as_str().unwrap()).await?;
            }
            Ok(())
        })
    }
}

struct Scripted<'a> {
    world: &'a World,
    asked: &'a Value,
}

impl Gh for Scripted<'_> {
    fn run<'a>(&'a self, args: &'a [&'a str]) -> Reply<'a, String, Error> {
        self.world.requests.lock().unwrap().push(json!(args));
        let answer = if args[0] == "api" {
            self.asked["login"].as_str().unwrap().to_owned()
        } else if args.contains(&"--author") {
            self.asked["own"].to_string()
        } else {
            self.asked["review"].to_string()
        };
        Box::pin(async { Ok(answer) })
    }
}

/// The same value with the keys of every object in order.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(sorted).collect(),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let entry = |key: &String| (key.clone(), sorted(&map[key]));
            Value::Object(keys.into_iter().map(entry).collect())
        }
        value => value.clone(),
    }
}

fn ordered(value: &JsValue) -> JsValue {
    JsValue::from(&sorted(&value.to_serde()))
}

fn jira_of(store: &Store, world: &Arc<World>, script: &Value) -> AssistantJira {
    *world.script.lock().unwrap() = script.clone();
    let reader = (!script.is_null()).then(|| world.clone() as Arc<dyn JiraReader>);
    AssistantJira::new(store.clone(), reader)
}

fn read_of(read: SlackRead) -> JsValue {
    let field = |key: &str, value: JsValue| (key.into(), value);
    let signal = match &read.signal {
        Some(signal) => signal.to_js(),
        None => JsValue::Null,
    };
    JsValue::Object(vec![
        field("messages", JsValue::Array(read.messages)),
        field("fingerprint", JsValue::from(&json!(read.fingerprint))),
        field("handled", JsValue::Bool(read.handled)),
        field("signal", signal),
    ])
}

async fn run(
    store: &Store,
    world: &Arc<World>,
    slack: &Arc<Slack>,
    access: &mut Option<hub_memory::assistants::slack::Access>,
    step: &Value,
) -> Result<JsValue, Error> {
    let db = &store.context.db;
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let said = |value: Value| JsValue::from(&value);
    if let Some(time) = step["clock"].as_str() {
        world.now.store(parse_date(time).unwrap(), Ordering::SeqCst);
    } else if let Some(query) = step["sql"].as_str() {
        let query = query.to_owned();
        write(db, move |sql| Ok(sql.query(&query, &[]).map(drop)?)).await?;
    } else if let Some(token) = step.get("token") {
        let value = JsValue::from(&json!({ "token": token["value"] }));
        let vault = &store.context.vault;
        vault.save(&text(&token["id"]), &Secret::new(value))?;
    } else if let Some(enabled) = step["enabled"].as_bool() {
        world.closed.store(!enabled, Ordering::SeqCst);
    } else if let Some(asked) = step.get("inspect") {
        let messages: Vec<JsValue> = asked["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(JsValue::from)
            .collect();
        let watch = Watched::new(&asked["watch"]);
        let assistant = asked["assistant"].as_str();
        let read = inspect_thread(&watch, &text(&asked["root"]), &messages, assistant);
        return Ok(read_of(read));
    } else if let Some(asked) = step.get("open") {
        *access = None;
        let gate = world.clone();
        let enabled = Arc::new(move || !gate.closed.load(Ordering::SeqCst));
        let watch = Watched::new(&asked["watch"]);
        let project = text(&asked["project"]);
        *access = Some(
            slack
                .access(&project, watch, enabled, Cancel::never())
                .await?,
        );
    } else if let Some(since) = step["roots"].as_i64() {
        let roots = access.as_mut().unwrap().roots(since).await?;
        return Ok(said(json!(roots)));
    } else if let Some(asked) = step.get("thread") {
        let access = access.as_mut().unwrap();
        let refresh = asked["refresh"] == true;
        return Ok(read_of(access.thread(&text(&asked["ts"]), refresh).await?));
    } else if let Some(asked) = step.get("send") {
        let access = access.as_mut().unwrap();
        let (ts, body) = (text(&asked["ts"]), text(&asked["text"]));
        let posted = access.send(&ts, &body, &text(&asked["request"])).await?;
        return Ok(said(json!(posted)));
    } else if let Some(asked) = step.get("name") {
        let (id, channel) = (text(&asked["id"]), text(&asked["channel"]));
        let name = slack.channel_name(&id, &channel, &Cancel::never()).await?;
        return Ok(said(json!(name)));
    } else if let Some(connector) = step["identity"].as_str() {
        let account = slack.identity(connector).await?;
        return Ok(said(match account {
            Some(a) => json!({ "team": a.team, "owner": a.owner }),
            None => Value::Null,
        }));
    } else if let Some(off) = step.get("off") {
        *world.off.lock().unwrap() = off.clone();
    } else if let Some(asked) = step.get("issues") {
        let jira = jira_of(store, world, &asked["reader"]);
        let project = text(&asked["project"]);
        let issues = jira.project_issues(&project, &Cancel::never()).await?;
        let Some(issues) = issues else {
            return Ok(JsValue::Null);
        };
        let issue = |live: &hub_memory::assistants::jira::LiveIssue| {
            let i = &live.issue;
            sorted(&json!({
                "key": i.key, "summary": i.summary, "status": i.status, "category": i.category,
                "issue_type": i.issue_type, "priority": i.priority, "assignee": i.assignee,
                "assignee_account_id": i.assignee_account_id, "due_at": i.due_at, "updated": i.updated,
                "description": i.description, "site": i.site, "url": i.url,
                "links": i.links.iter().map(JsValue::to_serde).collect::<Vec<_>>(),
                "remote": live.remote,
            }))
        };
        return Ok(said(issues.iter().map(issue).collect()));
    } else if let Some(asked) = step.get("evidence") {
        let jira = jira_of(store, world, &asked["reader"]);
        let row = (!asked["row"].is_null()).then(|| JsValue::from(&asked["row"]));
        let (project, question) = (text(&asked["project"]), text(&asked["question"]));
        let found = jira
            .evidence(&project, row.as_ref(), &question, &Cancel::never())
            .await?;
        return Ok(ordered(&found.to_js()));
    } else if let Some(asked) = step.get("signals") {
        let project = text(&asked["project"]);
        let config = PROFILE.parse(Some(&asked["config"]))?;
        let at = parse_date(&text(&asked["at"])).unwrap();
        let issues = if asked["reader"].is_null() {
            Vec::new()
        } else {
            let jira = jira_of(store, world, &asked["reader"]);
            jira.project_issues(&project, &Cancel::never())
                .await?
                .unwrap_or_default()
        };
        let signals = write(db, move |sql| {
            project_signals(sql, &project, &config, at, &issues)
        })
        .await?;
        let signals = JsValue::Array(signals.iter().map(|s| s.to_js()).collect());
        return Ok(ordered(&signals));
    } else if let Some(asked) = step.get("prs") {
        let gh = Scripted { world, asked };
        let signals = pull_requests(&text(&asked["repo"]), &gh, &Cancel::never()).await?;
        let signals = JsValue::Array(signals.iter().map(|s| s.to_js()).collect());
        return Ok(ordered(&signals));
    } else {
        let asked = &step["agenda"];
        *world.calendar.lock().unwrap() = asked["calendar"].clone();
        let live = (!asked["calendar"].is_null()).then(|| world.clone() as Arc<dyn ReadCalendar>);
        let at = parse_date(&text(&asked["at"])).unwrap();
        let evaluated = parse_date(&text(&asked["evaluated"])).unwrap();
        let connections = asked["connections"] == true;
        let agenda =
            agenda::notification_agenda(store, at, connections, live, move || evaluated).await?;
        let mut upcoming: Vec<_> = agenda.upcoming.iter().collect();
        upcoming.sort_by(|a, b| a.0.cmp(b.0));
        let upcoming: Vec<Value> = upcoming
            .into_iter()
            .map(|(project, event)| {
                json!([
                    project,
                    event.title,
                    event.minutes,
                    proximity(Some(event)) as i64
                ])
            })
            .collect();
        return Ok(said(
            json!({ "busy": agenda.busy, "upcoming": upcoming, "unverified": agenda.unverified }),
        ));
    }
    Ok(JsValue::Null)
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    *world.database.lock().unwrap() = Some(db.clone());
    let slack = Arc::new(Slack::new(store.clone(), world.clone()));
    let mut access = None;
    let mut answers = Vec::new();
    for step in steps {
        *world.answers.lock().unwrap() = step["answers"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into();
        world.requests.lock().unwrap().clear();
        let answer = match run(&store, &world, &slack, &mut access, step).await {
            Ok(value) => value,
            Err(Error::Refused(error)) => JsValue::from(
                &json!({ "error": error.message, "status": error.status, "code": error.code }),
            ),
            Err(error) => panic!("{error}"),
        };
        let requests = Value::Array(world.requests.lock().unwrap().clone());
        answers.push(stringify(&JsValue::Object(vec![
            ("answer".into(), answer),
            ("requests".into(), JsValue::from(&requests)),
        ])));
    }
    db.close();
    answers
}

async fn compare(steps: &[Value], zone: &str) {
    let folder = std::env::temp_dir().join(format!("hub-sources-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-sources-reference.mjs"))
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
    let ours = ours(&mine, steps).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(ours, expected, "{zone}, line {at}: {}", steps[at]);
    }
    assert_eq!(ours.len(), expected.len());
}

const PROJECT: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-1111-4111-8111-111111111111";
const CONNECTOR: &str = "aaaaaaaa-1111-4111-8111-111111111111";

fn sql(query: String) -> Value {
    json!({ "sql": query })
}

fn entity(id: &str, kind: &str, title: &str, data: Value) -> Value {
    sql(format!(
        "INSERT INTO entities(id,kind,title,data) VALUES('{id}','{kind}','{title}','{data}')"
    ))
}

fn message(ts: &str, user: &str, text: &str) -> Value {
    json!({ "ts": ts, "user": user, "text": text })
}

fn with(mut base: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        base[key] = value.clone();
    }
    base
}

fn watch() -> Value {
    json!({ "connector_id": CONNECTOR, "channel": "C0CANAL", "owner": "U0DUENO", "team": "T0EQUIPO", "colleagues": ["U0COLEGA"] })
}

fn inspections() -> Vec<Value> {
    let root = "1757000000.000100";
    let reply = |ts: &str, user: &str, text: &str| {
        with(message(ts, user, text), json!({ "thread_ts": root }))
    };
    let threads = [
        vec![],
        vec![message(root, "U0CLIENTE", "Hola, ¿pueden revisar la demo?")],
        vec![message(root, "U0CLIENTE", "buenos días")],
        vec![
            message(root, "U0CLIENTE", "necesito ayuda"),
            reply("1757000100.000200", "U0DUENO", "lo miro"),
        ],
        vec![
            message(root, "U0CLIENTE", "primero"),
            reply("1757000100.000200", "U0COLEGA", "respondido"),
            reply("1757000300.000400", "U0CLIENTE", "gracias <@U0DUENO>"),
            reply(
                "1757000200.000300",
                "U0CLIENTE",
                "sigue CAÍDO el sitio, OPS-12",
            ),
        ],
        vec![
            message(root, "U0CLIENTE", &"á😀 ".repeat(1500)),
            reply("1757000100.000200", "U0CLIENTE", &"z".repeat(2500)),
        ],
        vec![message(root, "U0CLIENTE", &"q".repeat(5000))],
        vec![
            message(root, "U0CLIENTE", "incidente"),
            with(
                reply("1757000100.000200", "U0BOT", "del asistente"),
                json!({ "bot_id": "B1", "client_msg_id": "c1", "subtype": "bot_message" }),
            ),
        ],
        vec![
            message(root, "U0CLIENTE", "urgente"),
            with(
                reply("1757000100.000200", "U0OTRO", "de un bot"),
                json!({ "bot_id": "B2" }),
            ),
            with(
                reply("1757000200.000200", "U0DUENO", "entró al canal"),
                json!({ "subtype": "channel_join" }),
            ),
            with(
                reply("1757000300.000200", "U0CLIENTE", "a todos"),
                json!({ "subtype": "thread_broadcast", "edited": { "ts": "1757000301.000000" } }),
            ),
            reply("1757000400.000200", "U0DUENO", "   "),
            reply("sin-marca", "U0DUENO", "no cuenta"),
            with(
                message("1757000500.000200", "U0DUENO", "otro hilo"),
                json!({ "thread_ts": "1757000000.999999" }),
            ),
        ],
        vec![
            message(root, "U0CLIENTE", "hola"),
            reply(
                "1757000100.000200",
                "U0DUENO",
                "¿reviso la demo urgente? <@U0DUENO>",
            ),
            reply("1757000200.000200", "U0CLIENTE", "gracias"),
        ],
    ];
    let mut steps = Vec::new();
    for messages in threads {
        for assistant in [Value::Null, json!("U0BOT")] {
            steps.push(json!({ "inspect": { "watch": watch(), "root": root, "messages": messages, "assistant": assistant } }));
        }
    }
    steps
}

fn slack_steps() -> Vec<Value> {
    let ok = |extra: Value| json!({ "body": with(json!({ "ok": true }), extra) });
    let person = ok(json!({ "team_id": "T0EQUIPO", "user_id": "U0DUENO" }));
    let bot = ok(json!({ "team_id": "T0EQUIPO", "user_id": "U0BOT", "bot_id": "B1" }));
    let open = |answers: Value| json!({ "open": { "project": PROJECT, "watch": watch() }, "answers": answers });
    let root = "1757000000.000100";
    let quoted = format!(
        "ya lo respondí en https://x.slack.com/archives/C0CANAL/p{}",
        root.replace('.', "")
    );
    let history = json!([
        message(root, "U0CLIENTE", "¿está lista la demo?"),
        with(
            message("1757000050.000100", "U0CLIENTE", "con respuestas"),
            json!({ "reply_count": 2 })
        ),
        with(
            message("1757000060.000100", "U0CLIENTE", "respuesta"),
            json!({ "thread_ts": "1757000050.000100" })
        ),
        with(
            message("1757000070.000100", "U0CLIENTE", "entró"),
            json!({ "subtype": "channel_join" })
        ),
        message("mala", "U0CLIENTE", "x"),
    ]);
    let mut steps = vec![
        json!({ "clock": "2026-09-06T15:00:00.000Z" }),
        entity(PROJECT, "project", "Norte", json!({})),
        entity(OTHER, "project", "Sur", json!({})),
        sql(format!("INSERT INTO connectors(id,provider,name,config,project_ids,enabled) VALUES('{CONNECTOR}','slack','s','{{\"channel_ids\":[\"C0CANAL\"]}}','[]',1)")),
        open(json!([])),
        json!({ "name": { "id": CONNECTOR, "channel": "C0CANAL" } }),
        json!({ "identity": CONNECTOR }),
        json!({ "token": { "id": CONNECTOR, "value": "fixture-a" } }),
        // Two projects and no link: the name of the channel decides.
        open(json!([ok(json!({ "channel": { "name": "cliente-sur" } }))])),
        open(json!([{ "status": 500 }])),
        open(json!([ok(json!({ "channel": { "name": "ext-norte" } })), person])),
        open(json!([ok(json!({ "channel": { "name": "ext-norte" } })), ok(json!({ "team_id": "T0OTRO", "user_id": "U0DUENO" }))])),
        open(json!([ok(json!({ "channel": { "name": "ext-norte" } })), ok(json!({ "team_id": "T0EQUIPO", "user_id": "U0AJENO" }))])),
        sql(format!("UPDATE connectors SET project_ids='[\"{PROJECT}\"]'")),
        open(json!(["network"])),
        open(json!([{ "body": { "ok": false, "error": "invalid_auth" } }])),
        open(json!([bot])),
        json!({ "enabled": false }),
        open(json!([person])),
        json!({ "enabled": true }),
        sql("INSERT INTO decision_exclusions(integration,account,kind,native_id) VALUES('slack','','conversation','C0CANAL')".to_owned()),
        open(json!([person])),
        sql("DELETE FROM decision_exclusions".to_owned()),
        open(json!([person])),
        json!({ "roots": 1_757_000_000_500_i64, "answers": [
            ok(json!({ "messages": history, "has_more": true, "response_metadata": { "next_cursor": "c1" } })),
            ok(json!({ "messages": [message("1757000080.000100", "U0DUENO", &quoted)] })),
        ] }),
        json!({ "thread": { "ts": root, "refresh": false }, "answers": [ok(json!({ "channel": { "name": "" } }))] }),
        json!({ "thread": { "ts": root, "refresh": true }, "answers": [ok(json!({ "messages": [message(root, "U0CLIENTE", "¿está lista la demo?")] }))] }),
        json!({ "thread": { "ts": "1757000050.000100", "refresh": false }, "answers": [ok(json!({ "messages": [message("1757000050.000100", "U0CLIENTE", "urgente")] }))] }),
        json!({ "thread": { "ts": "no", "refresh": false } }),
        json!({ "thread": { "ts": "1757000050.000100", "refresh": false }, "answers": [{ "body": { "ok": false, "error": "thread_not_found" } }] }),
        json!({ "thread": { "ts": "1757000050.000100", "refresh": false }, "answers": [ok(json!({ "messages": [], "has_more": true }))] }),
        json!({ "thread": { "ts": "1757000050.000100", "refresh": false }, "answers": [
            ok(json!({ "messages": [], "response_metadata": { "next_cursor": "c" } })),
            ok(json!({ "messages": [], "response_metadata": { "next_cursor": "c" } })),
        ] }),
        json!({ "send": { "ts": root, "text": "va en camino", "request": "r1" }, "answers": [ok(json!({ "ts": "1757000900.000100" }))] }),
        json!({ "send": { "ts": root, "text": "x", "request": "r2" }, "answers": [ok(json!({}))] }),
        json!({ "send": { "ts": root, "text": "x", "request": "r3" }, "answers": [{ "body": { "ok": false, "error": "not_in_channel" } }] }),
        json!({ "thread": { "ts": root, "refresh": true }, "answers": [{ "body": { "ok": false, "error": "otro <x> codigo_1" } }] }),
        json!({ "send": { "ts": root, "text": "x", "request": "r4" }, "answers": [{ "body": { "ok": false, "error": "fatal_error" } }] }),
        json!({ "send": { "ts": "no", "text": "x", "request": "r5" } }),
        json!({ "token": { "id": CONNECTOR, "value": "fixture-b" } }),
        json!({ "send": { "ts": root, "text": "x", "request": "r6" } }),
        open(json!([person])),
        json!({ "send": { "ts": root, "text": "x", "request": "r7" }, "answers": [{ "status": 429, "headers": { "retry-after": "5" } }] }),
        json!({ "send": { "ts": root, "text": "x", "request": "r8" } }),
        json!({ "clock": "2026-09-06T15:00:04.000Z" }),
        json!({ "send": { "ts": root, "text": "x", "request": "r9" } }),
        json!({ "clock": "2026-09-06T15:00:06.000Z" }),
        json!({ "send": { "ts": root, "text": "x", "request": "r10" }, "answers": [ok(json!({ "ts": "1757000901.000100" }))] }),
        json!({ "roots": 0, "answers": [{ "status": 429 }] }),
        json!({ "roots": 0 }),
        json!({ "clock": "2026-09-06T15:00:50.000Z" }),
        json!({ "roots": 0 }),
        json!({ "clock": "2026-09-06T15:01:07.000Z" }),
        json!({ "roots": 0, "answers": [{ "status": 503 }] }),
        open(json!([bot])),
        json!({ "thread": { "ts": root, "refresh": true }, "answers": [
            ok(json!({ "messages": [message(root, "U0CLIENTE", "bloqueados")] })),
            ok(json!({ "messages": [] })),
            "network",
        ] }),
        json!({ "name": { "id": CONNECTOR, "channel": "C0CANAL" }, "answers": [ok(json!({ "channel": { "name": "general" } }))] }),
        json!({ "name": { "id": CONNECTOR, "channel": "C0CANAL" }, "answers": [{ "body": { "ok": false } }] }),
        json!({ "name": { "id": CONNECTOR, "channel": "C0CANAL" }, "answers": [{ "status": 500 }] }),
        json!({ "identity": CONNECTOR, "answers": [person] }),
        json!({ "identity": CONNECTOR }),
        json!({ "clock": "2026-09-06T15:07:00.000Z" }),
        json!({ "identity": CONNECTOR, "answers": [bot] }),
        json!({ "identity": CONNECTOR }),
        json!({ "clock": "2026-09-06T15:08:30.000Z" }),
        json!({ "identity": CONNECTOR, "answers": [{ "status": 500 }] }),
        json!({ "token": { "id": CONNECTOR, "value": "fixture-c" } }),
        json!({ "identity": CONNECTOR, "answers": [person] }),
    ];
    steps.extend(inspections());
    steps
}

fn agenda_steps() -> Vec<Value> {
    let mut steps = vec![
        entity(PROJECT, "project", "Álamo Norte", json!({})),
        entity(OTHER, "project", "Sur", json!({})),
        entity(
            "33333333-1111-4111-8111-111111111111",
            "project",
            "ab",
            json!({}),
        ),
        sql(format!(
            "INSERT INTO connectors(id,provider,name,config,project_ids,enabled) VALUES('{CONNECTOR}','google','g','{{}}','[]',1),('off','google','o','{{}}','[]',0)"
        )),
    ];
    let events = [
        (
            "e1",
            "Revisión ALAMO norte",
            json!({ "occurred_at": "2026-09-06T15:20:00.000Z", "ended_at": "2026-09-06T16:00:00.000Z" }),
            "manual",
            "NULL",
        ),
        (
            "e2",
            "Semanal",
            json!({ "calendar": "primary", "event_id": "g2", "occurred_at": "2026-09-06T18:00:00.000Z", "scheduled_start": { "dateTime": "2026-09-06T17:00:00Z" }, "scheduled_end": { "dateTime": "2026-09-06T17:30:00Z" } }),
            "google",
            CONNECTOR,
        ),
        (
            "e3",
            "En curso",
            json!({ "occurred_at": "2026-09-06T14:30:00.000Z", "ended_at": "2026-09-06T15:30:00.000Z" }),
            "manual",
            "NULL",
        ),
        (
            "e4",
            "ab sur",
            json!({ "occurred_at": "2026-09-06T19:00:00.000Z" }),
            "manual",
            "NULL",
        ),
        (
            "e5",
            "Cancelada sur",
            json!({ "occurred_at": "2026-09-06T15:05:00.000Z", "status": "cancelled" }),
            "manual",
            "NULL",
        ),
        (
            "e6",
            "Ajena",
            json!({ "calendar": "equipo@x", "event_id": "g6", "occurred_at": "2026-09-06T15:10:00.000Z", "attendees": [{ "email": "a" }] }),
            "google",
            CONNECTOR,
        ),
        (
            "e7",
            "Apagada sur",
            json!({ "calendar": "primary", "event_id": "g7", "occurred_at": "2026-09-06T15:02:00.000Z" }),
            "google",
            "off",
        ),
        (
            "e8",
            "Sin fuente sur",
            json!({ "occurred_at": "2026-09-07T14:00:00.000Z" }),
            "google",
            "NULL",
        ),
        (
            "e9",
            "Sur y Álamo Norte",
            json!({ "occurred_at": "2026-09-06T15:01:00.000Z" }),
            "manual",
            "NULL",
        ),
    ];
    for (id, title, data, provider, connector) in events {
        steps.push(entity(id, "event", title, data));
        let connector = match connector {
            "NULL" => "NULL".to_owned(),
            id => format!("'{id}'"),
        };
        steps.push(sql(format!("INSERT INTO sources(id,entity_id,provider,account,external_id,connector_id) VALUES('s{id}','{id}','{provider}','a','{id}',{connector})")));
    }
    steps.push(sql(format!(
        "INSERT INTO links(id,from_id,to_id,type) VALUES('l2','e2','{OTHER}','project')"
    )));
    let slot = |event: &str, start: &str, projects: Value, mine: bool| json!({ "key": json!([CONNECTOR, "primary", event]).to_string(), "title": "En vivo", "start": start, "end": "2026-09-06T23:00:00Z", "projects": projects, "mine": mine });
    let windows = [
        Value::Null,
        json!("error"),
        json!({ "slots": [], "calendars": [json!([CONNECTOR, "primary"]).to_string(), json!([CONNECTOR, "equipo@x"]).to_string()] }),
        json!({ "slots": [slot("g2", "2026-09-06T15:45:00Z", json!([PROJECT]), true)], "calendars": [json!([CONNECTOR, "primary"]).to_string()] }),
        json!({ "slots": [slot("g9", "2026-09-06T15:03:00Z", json!([PROJECT]), true), slot("g8", "2026-09-06T14:00:00Z", json!([]), false)], "calendars": [], "unverified": true }),
    ];
    for calendar in windows {
        for connections in [false, true] {
            for evaluated in [
                "2026-09-06T15:00:00.000Z",
                "2026-09-06T15:00:30.000Z",
                "2026-09-06T16:59:00.000Z",
            ] {
                steps.push(json!({ "agenda": { "at": "2026-09-06T15:00:00.000Z", "connections": connections, "calendar": calendar, "evaluated": evaluated } }));
            }
        }
    }
    steps
}

#[tokio::test(flavor = "multi_thread")]
async fn slack_matches() {
    compare(&slack_steps(), "America/Argentina/Buenos_Aires").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agenda_matches() {
    compare(&agenda_steps(), "America/Santiago").await;
}

fn jira_steps() -> Vec<Value> {
    let site = "https://acme.atlassian.net";
    let company = "cccccccc-1111-4111-8111-111111111111";
    let third = "33333333-1111-4111-8111-111111111111";
    let issue = |key: &str, extra: Value| {
        with(
            json!({ "key": key, "fields": { "summary": format!("Tarea {key}"), "status": { "name": "To Do", "statusCategory": { "key": "new" } } } }),
            extra,
        )
    };
    let fields = |key: &str, summary: &str, status: (&str, &str), extra: Value| json!({ "key": key, "fields": with(json!({ "summary": summary, "status": { "name": status.0, "statusCategory": { "key": status.1 } } }), extra) });
    let link = |side: &str, verb: &str, key: &str, category: &str| {
        let mut link = json!({ "type": {} });
        link["type"][if side == "outwardIssue" {
            "outward"
        } else {
            "inward"
        }] = json!(verb);
        link[side] = json!({ "key": key, "fields": { "status": { "statusCategory": { "key": category } } } });
        link
    };
    let mine = |account: &str| json!({ "accountId": account, "displayName": "Persona" });
    let board = json!([
        fields(
            "OPS-1",
            "Base de datos caída",
            ("Blocked", "indeterminate"),
            json!({ "assignee": mine("me"), "duedate": "2026-09-01", "priority": { "name": "Highest" }, "updated": "2026-08-20T10:00:00.000+0000", "description": "Acme reporta la demo frenada. ".repeat(80), "issuelinks": [link("inwardIssue", "is blocked by", "OPS-2", "new"), link("outwardIssue", "blocks", "OPS-9", "done")] })
        ),
        fields(
            "OPS-2",
            "Preparar demo",
            ("To Do", "new"),
            json!({ "assignee": mine("other"), "issuelinks": [link("outwardIssue", "Bloquea", "OPS-3", "new"), link("outwardIssue", "relates to", "OPS-3", "new")] })
        ),
        fields(
            "OPS-3",
            "Informe",
            ("In Progress", "indeterminate"),
            json!({ "assignee": mine("me"), "duedate": "2026-09-06", "priority": { "name": "Alta" }, "updated": "2026-09-05T10:00:00.000Z", "issuelinks": [link("inwardIssue", "está bloqueada por", "OPS-4", "new"), link("inwardIssue", "is blocked by", "OPS-50", "done")] })
        ),
        fields(
            "OPS-4",
            "Cerrada",
            ("Done", "done"),
            json!({ "assignee": mine("me"), "duedate": "2026-09-01" })
        ),
        fields(
            "OPS-5",
            "Sin motivos",
            ("To Do", "new"),
            json!({ "assignee": mine("me"), "duedate": "2026-10-01", "updated": "2026-09-05T10:00:00.000Z" })
        ),
        fields(
            "OPS-6",
            "Vieja ajena",
            ("To Do", "new"),
            json!({ "updated": "2026-09-01T15:00:00.000Z" })
        ),
    ]);
    let pages = |issues: Value| json!({ "pages": [{ "issues": issues, "site": site }] });
    let config = |scope: &str| json!({ "active": true, "timezone": "America/Argentina/Buenos_Aires", "jira_owner": "me", "jira_assignee_scope": scope });
    let ask = |project: &str, row: Value, question: &str, reader: Value| json!({ "evidence": { "project": project, "row": row, "question": question, "reader": reader } });
    let jira_row = |source: Value, key: &str| json!({ "kind": "jira", "title": "Asunto", "source": source, "source_key": key });
    let slack_row = |channel: &str, text: &str| json!({ "kind": "slack", "title": "Hilo", "source": { "channel_name": channel, "text": text }, "source_key": "slack/x" });
    let mut steps = vec![
        entity(
            PROJECT,
            "project",
            "Norte",
            json!({ "jira_project_key": "OPS", "jira_site_url": site }),
        ),
        entity(company, "company", "Acme Corp", json!({})),
        entity(OTHER, "project", "Ventas", json!({ "company_id": company })),
        entity(
            third,
            "project",
            "Otro",
            json!({ "jira_project_key": "PAY", "jira_site_url": site, "cliente": "  " }),
        ),
        sql(format!(
            "INSERT INTO tasks(id,project_id,kind,title,status,external_key,external_site,created_by,updated_by) VALUES('t1','{PROJECT}','jira','x','todo','OPS-1','{site}','t','t'),('t3','{PROJECT}','jira','x','todo','OPS-3','','t','t'),('t9','{PROJECT}','jira','x','todo','OPS-77','https://otro.atlassian.net','t','t')"
        )),
        sql(format!(
            "INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,revision,updated_at,notify_after) VALUES('c2','{PROJECT}','jira/guardado','jira','OPS-2 · x',1,'r','open','{{\"url\":\"{site}/browse/OPS-2\"}}','[]','f',1,'2026-09-01T00:00:00.000Z','2026-09-01T00:00:00.000Z'),('c6','{PROJECT}','jira/viejo','jira','OPS-6',1,'r','open','{{}}','[]','f',1,'2026-09-01T00:00:00.000Z','2026-09-01T00:00:00.000Z')"
        )),
        entity(
            "m1",
            "event",
            "Comité",
            json!({ "occurred_at": "2026-09-06T15:30:00.000Z" }),
        ),
        entity(
            "m2",
            "event",
            "Mañana",
            json!({ "occurred_at": "2026-09-07T12:05:09.000Z" }),
        ),
        entity(
            "m3",
            "event",
            "Libre",
            json!({ "occurred_at": "2026-09-06T17:00:00.000Z", "transparency": "transparent" }),
        ),
        entity(
            "m4",
            "event",
            "Todo el día",
            json!({ "occurred_at": "2026-09-06T18:00:00.000Z", "scheduled_start": { "date": "2026-09-06" } }),
        ),
    ];
    for (id, url) in [
        ("m1", "'https://cal/x'"),
        ("m2", "NULL"),
        ("m3", "NULL"),
        ("m4", "NULL"),
    ] {
        steps.push(sql(format!("INSERT INTO sources(id,entity_id,provider,account,external_id,url) VALUES('s{id}','{id}','manual','a','{id}',{url})")));
        steps.push(sql(format!(
            "INSERT INTO links(id,from_id,to_id,type) VALUES('l{id}','{id}','{PROJECT}','project')"
        )));
    }
    steps.push(sql(
        "UPDATE entities SET updated_at='2026-09-01T00:00:00.000Z' WHERE kind='event'".to_owned(),
    ));
    for scope in ["mine", "project"] {
        for at in ["2026-09-06T15:00:00.000Z", "2026-09-07T03:30:00.000Z"] {
            steps.push(json!({ "signals": { "project": PROJECT, "config": config(scope), "at": at, "reader": pages(board.clone()) } }));
        }
    }
    steps.push(json!({ "signals": { "project": PROJECT, "config": config("mine"), "at": "2026-09-06T15:00:00.000Z", "reader": null } }));
    let issues = |project: &str, reader: Value| json!({ "issues": { "project": project, "reader": reader } });
    steps.extend([
        issues(PROJECT, pages(board.clone())),
        issues(OTHER, pages(board.clone())),
        issues("99999999-1111-4111-8111-111111111111", json!({})),
        issues(PROJECT, Value::Null),
        issues(PROJECT, json!({ "fail": "Jira no responde" })),
        issues(PROJECT, json!({})),
        issues(PROJECT, json!({ "pages": [{ "issues": [], "site": "http://acme.atlassian.net" }] })),
        issues(PROJECT, json!({ "pages": [{ "issues": [], "site": "https://otro.atlassian.net" }] })),
        issues(PROJECT, json!({ "pages": [{ "issues": [], "site": site }] })),
        issues(PROJECT, pages(json!([{ "key": "OPS-1" }]))),
        issues(PROJECT, pages(json!([issue("PAY-1", json!({}))]))),
        issues(PROJECT, pages(json!([issue("OPS-1", json!({})), issue("OPS-1", json!({}))]))),
        issues(PROJECT, pages(json!([{ "key": "OPS-1", "fields": { "summary": "x", "status": "s", "project": { "key": "PAY" } } }]))),
        issues(PROJECT, with(pages(json!([])), json!({ "sql": format!("UPDATE entities SET data=json_set(data,'$.jira_project_key','NEW') WHERE id='{PROJECT}'") }))),
        sql(format!("UPDATE entities SET data=json_set(data,'$.jira_project_key','OPS') WHERE id='{PROJECT}'")),
    ]);
    for off in ["assistants", "memory", "connections", "mcp", "agents"] {
        steps.push(json!({ "off": [off] }));
        steps.push(issues(PROJECT, pages(board.clone())));
    }
    steps.push(json!({ "off": [] }));
    // Restrictions: a connector, an issue of the memory and the project itself.
    steps.push(entity(
        "i1",
        "issue",
        "OPS-3",
        json!({ "key": "OPS-3", "remote_processing": false }),
    ));
    steps.push(sql(format!(
        "INSERT INTO links(id,from_id,to_id,type) VALUES('li1','i1','{PROJECT}','project')"
    )));
    steps.push(issues(PROJECT, pages(board.clone())));
    steps.push(ask(
        PROJECT,
        Value::Null,
        "cómo va OPS-3",
        pages(board.clone()),
    ));
    steps.push(ask(
        PROJECT,
        Value::Null,
        "cómo va OPS-1",
        pages(board.clone()),
    ));
    let questions = [
        "hola",
        "¿cómo vienen las tareas?",
        "estado del backlog",
        "estado de la demo en jira",
        "OPS-1, ops-3 y PAY-4",
        "¿PAY-4?",
        "qué pasa con OPS-404",
        "OPS-4 y OPS-404",
        "tickets del cliente «Globex»",
        "OPS-1 del cliente «Globex»",
        "tickets para el Cliente Globex Latam, por favor",
    ];
    for question in questions {
        for project in [PROJECT, OTHER] {
            steps.push(ask(project, Value::Null, question, pages(board.clone())));
        }
    }
    let rows = [
        jira_row(json!({ "url": format!("{site}/browse/OPS-1") }), "jira/t1"),
        jira_row(
            json!({ "url": "https://otro.atlassian.net/browse/OPS-1" }),
            "jira/t1",
        ),
        jira_row(json!({ "issue_key": "OPS-4" }), "jira/x"),
        jira_row(json!({ "task_id": "t3" }), "jira/x"),
        jira_row(json!({}), "jira/t9"),
        jira_row(json!({}), "jira/nada"),
        jira_row(json!({ "issue_key": "PAY-9" }), "jira/x"),
        slack_row("ext-globex", "necesito el estado"),
        slack_row("norte", "novedades de Norte"),
        slack_row("general", "OPS-1"),
        json!({ "kind": "meeting", "title": "Reunión sobre tareas", "source": {}, "source_key": "m" }),
    ];
    for row in rows {
        for project in [PROJECT, OTHER] {
            steps.push(ask(project, row.clone(), "¿y esto?", pages(board.clone())));
        }
    }
    steps.extend([
        ask(PROJECT, Value::Null, "OPS-1", json!({ "fail": "x".repeat(400) })),
        ask(PROJECT, Value::Null, "OPS-3", json!({ "fail": "sin red" })),
        ask(PROJECT, Value::Null, "OPS-1", Value::Null),
        ask("99999999-1111-4111-8111-111111111111", Value::Null, "OPS-1", json!({})),
        sql(format!("INSERT INTO connectors(id,provider,name,config,project_ids,enabled) VALUES('j','jira','j','{{\"site_url\":\"{site}/\",\"remote_processing\":false}}','[]',1)")),
        ask(PROJECT, Value::Null, "OPS-1", pages(board.clone())),
        ask(PROJECT, Value::Null, "OPS-1", json!({ "fail": "sin red" })),
        sql("DELETE FROM connectors".to_owned()),
        sql(format!("UPDATE entities SET data=json_set(data,'$.remote_processing',json('false')) WHERE id='{PROJECT}'")),
        issues(PROJECT, pages(board.clone())),
        ask(PROJECT, Value::Null, "OPS-1", json!({ "fail": "sin red" })),
    ]);
    let check = |conclusion: &str| json!({ "conclusion": conclusion, "state": "" });
    let pr = |number: u32,
              author: &str,
              reviewers: Value,
              decision: &str,
              checks: Value,
              draft: bool| {
        json!({ "number": number, "title": format!("PR {number}"), "url": format!("https://github.com/a/b/pull/{number}"), "author": { "login": author }, "updatedAt": "2026-09-05T00:00:00Z", "headRefName": "rama", "headRefOid": "abc", "reviewRequests": reviewers, "reviewDecision": decision, "statusCheckRollup": checks, "isDraft": draft })
    };
    steps.push(json!({ "prs": { "repo": "a/b", "login": "Yo\n",
        "own": [pr(1, "yo", json!([]), "CHANGES_REQUESTED", json!([check("FAILURE")]), false), pr(2, "YO", json!([]), "", json!([{ "state": "ERROR" }]), true), pr(3, "yo", json!([]), "", json!([check("SUCCESS")]), false), pr(4, "yo", json!([]), "CHANGES_REQUESTED", json!([]), false)],
        "review": [pr(5, "otro", json!([{ "login": "YO" }]), "", json!([]), false), pr(6, "otro", json!([{ "login": "yo" }]), "", json!([]), true), pr(7, "otro", json!([{ "name": "equipo" }]), "", json!([check("FAILURE")]), false), pr(1, "yo", json!([{ "login": "yo" }]), "", json!([check("TIMED_OUT")]), false)] } }));
    steps
}

#[tokio::test(flavor = "multi_thread")]
async fn jira_signals_and_pull_requests_match() {
    compare(&jira_steps(), "America/Argentina/Buenos_Aires").await;
}
