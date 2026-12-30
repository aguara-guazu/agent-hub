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
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::assistants::agenda::{self, ReadCalendar, proximity};
use hub_memory::assistants::slack::{Channel, Slack, SlackRead, Watched, inspect_thread};
use hub_memory::connectors::calendar_window::CalendarWindow;
use hub_memory::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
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
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl hub_memory::Switches for World {
    fn enabled(&self, _: ModuleId) -> bool {
        true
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

fn read_of(read: SlackRead) -> JsValue {
    let field = |key: &str, value: JsValue| (key.into(), value);
    let signal = match &read.signal {
        Some(signal) => JsValue::from(&serde_json::to_value(signal).unwrap()),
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
