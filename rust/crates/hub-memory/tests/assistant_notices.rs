//! The notices of the assistants against 1.0.3: what is due, how it is grouped, what is counted as
//! shown and the reminders of the brief. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashSet;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::assistants::agenda::ReadCalendar;
use hub_memory::assistants::notifications::{NotificationQueue, brief_email_reminders};
use hub_memory::connectors::calendar_window::CalendarWindow;
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{Clock, Error, Reply};
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    off: Mutex<HashSet<String>>,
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

impl ReadCalendar for World {
    fn read(&self, _: i64) -> Reply<'_, CalendarWindow, Error> {
        let given = self.calendar.lock().unwrap().clone();
        Box::pin(async move {
            if given == "fail" {
                let refused = hub_contracts::ContractError::new(500, "sin calendario".to_owned());
                return Err(refused.into());
            }
            let list = |name: &str| given[name].as_array().cloned().unwrap_or_default();
            Ok(CalendarWindow {
                slots: list("slots").iter().map(JsValue::from).collect(),
                calendars: list("calendars")
                    .iter()
                    .map(|c| c.as_str().unwrap().to_owned())
                    .collect(),
                unverified: given["unverified"] == true,
            })
        })
    }
}

const ALFA: &str = "11111111-1111-4111-8111-111111111111";
const BETA: &str = "22222222-1111-4111-8111-111111111111";

fn case_id(n: u32) -> String {
    format!("c{n:07}-1111-4111-8111-111111111111")
}

fn sql(query: impl Into<String>) -> Value {
    json!({ "sql": query.into() })
}

fn clock(at: &str) -> Value {
    json!({ "clock": at })
}

fn next(consumer: Option<&str>) -> Value {
    json!({ "next": consumer })
}

fn policy(notifications: Value) -> Value {
    let value =
        json!({ "version": 1, "config": { "timezone": "UTC", "notifications": notifications } });
    sql(format!(
        "INSERT INTO assistant_portfolio_policy(singleton,value) VALUES(1,'{value}') ON CONFLICT(singleton) DO UPDATE SET value=excluded.value"
    ))
}

#[allow(clippy::too_many_arguments)]
fn case(
    n: u32,
    project: &str,
    kind: &str,
    state: &str,
    score: u32,
    title: &str,
    source: Value,
) -> Value {
    sql(format!(
        "INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,fingerprint,draft,notify_after,updated_at) VALUES('{}','{project}','{kind}/{n}','{kind}','{title}',{score},'Motivo {n}','{state}','{source}','f{n}','Borrador\n  de {n}','2026-09-07T10:00:00.000Z','2026-09-07T10:00:00.000Z')",
        case_id(n)
    ))
}

fn dumps() -> Vec<Value> {
    [
        "SELECT id,notice_id,revision,members,created_at,consumer,lease_until,presented_at FROM assistant_notice_batches ORDER BY created_at,id",
        "SELECT * FROM assistant_notice_days ORDER BY item_id,local_day",
        "SELECT id,revision,notified_revision FROM assistant_cases ORDER BY id",
        "SELECT id,attempts,notified_attempt FROM assistant_work ORDER BY id",
    ]
    .map(|query| json!({ "dump": query }))
    .to_vec()
}

fn steps() -> Vec<Value> {
    let profile = json!({ "active": true, "timezone": "UTC", "start": "09:00", "end": "18:00", "weekdays": [1, 2, 3, 4, 5], "threshold": 5, "jira_assignee_scope": "project" });
    let mut steps = vec![clock("2026-09-07T15:00:00.000Z"), next(None)];
    for (id, title) in [(ALFA, "Alfa"), (BETA, "Proyecto Beta")] {
        steps.push(sql(format!(
            "INSERT INTO entities(id,kind,title,data) VALUES('{id}','project','{title}','{{}}')"
        )));
        steps.push(sql(format!(
            "INSERT INTO assistant_profiles(project_id,config,version) VALUES('{id}','{profile}',1)"
        )));
        steps.push(sql(format!(
            "INSERT INTO assistant_source_cursors(project_id,source_key,scanned_at) VALUES('{id}','jira/verified','2026-09-07T14:55:00.000Z')"
        )));
    }
    let long = "palabra ".repeat(40);
    steps.extend([
        case(1, ALFA, "slack", "open", 8, "Pregunta del hilo", json!({ "channel_name": "soporte", "at": "2026-09-07T12:00:00.000Z", "question": true, "text": "Sobre ABC-1 y ABC-1 y XY-2", "url": "https://slack.example/a", "downstream": ["b"] })),
        case(2, ALFA, "jira", "open", 7, "ABC-1 [bloqueada] *ya*", json!({ "jira_verification": "verified", "issue_key": "ABC-1", "status": "blocked", "assignee_account_id": "u1", "url": "https://jira.example/ABC-1" })),
        case(3, BETA, "meeting", "open", 6, &long, json!({ "url": "" })),
        case(4, BETA, "pr", "open", 3, "Bajo el umbral", json!({})),
        case(5, BETA, "slack", "sent", 9, "Ya respondido", json!({ "channel": "C9", "at": "2026-09-07T14:00:00.000Z" })),
        case(6, BETA, "slack", "uncertain", 5, "Sin confirmar", json!({ "at": "2026-09-07T14:20:00.000Z" })),
        case(7, ALFA, "meeting", "open", 9, "Descartado", json!({ "dismissed": 1 })),
        case(8, ALFA, "meeting", "open", 9, "Postergado", json!({ "deferred": true })),
        case(9, ALFA, "jira", "open", 9, "Sin verificar", json!({})),
        case(10, ALFA, "slack", "open", 5, "Vence pronto", json!({ "at": "2026-09-07T14:25:00.000Z", "text": "nada" })),
        sql(format!("INSERT INTO assistant_work(id,project_id,case_id,request_key,role,objective,state,scope,result,attempts,updated_at) VALUES('w0000001-1111-4111-8111-111111111111','{ALFA}',NULL,'k1','dev','Tarea lista','done','{{}}','{{\"summary\":\"Resumen listo\"}}',1,'2026-09-07T11:00:00.000Z')")),
        sql(format!("INSERT INTO assistant_work(id,project_id,case_id,request_key,role,objective,state,scope,attempts,updated_at) VALUES('w0000002-1111-4111-8111-111111111111','{BETA}','{}','k2','dev','Tarea trabada','blocked','{{}}',2,'2026-09-07T11:00:00.000Z')", case_id(3))),
    ]);
    // Everything off but the queue itself, one module at a time.
    for off in [
        json!(["assistants"]),
        json!(["memory"]),
        json!(["connections", "agents"]),
        json!(["mcp"]),
    ] {
        steps.push(json!({ "off": off }));
        steps.push(next(None));
    }
    steps.push(json!({ "off": [] }));
    steps.push(next(Some("uno")));
    steps.push(next(Some("otro")));
    steps.push(next(Some("uno")));
    steps.push(next(None));
    steps.push(json!({ "detail": "last" }));
    steps.push(json!({ "detail": "no-existe" }));
    steps.push(json!({ "brief": true }));
    steps.extend(dumps());
    steps.push(json!({ "seen": "delivery" }));
    steps.push(json!({ "seen": "notice" }));
    steps.extend(dumps());
    steps.push(next(Some("uno")));
    // The cooldown, the reminders and the limit of the day.
    for at in [
        "15:04", "15:06", "15:31", "16:01", "16:40", "17:59", "18:00",
    ] {
        steps.push(clock(&format!("2026-09-07T{at}:00.000Z")));
        steps.push(sql("UPDATE assistant_source_cursors SET scanned_at=strftime('%Y-%m-%dT%H:%M:%fZ','2026-09-07 14:55')".to_owned()));
        steps.push(next(None));
    }
    steps.push(policy(json!({ "daily_limit": 1, "cooldown_minutes": 10, "reminder_minutes": 15, "adaptive_cooldown": false, "interrupt_severity": 8, "pause_in_meetings": true })));
    steps.push(clock("2026-09-08T10:00:00.000Z"));
    steps.push(sql(
        "UPDATE assistant_source_cursors SET scanned_at='2026-09-08T09:59:00.000Z'",
    ));
    let meeting = json!({ "slots": [{ "key": "m1", "title": "Semanal Proyecto Beta", "start": "2026-09-08T10:20:00.000Z", "end": "2026-09-08T11:00:00.000Z", "projects": [], "mine": true }, { "key": "m2", "title": "Ahora", "start": "2026-09-08T09:30:00.000Z", "end": "2026-09-08T10:30:00.000Z", "projects": [ALFA], "mine": true }], "calendars": [] });
    steps.push(json!({ "calendar": meeting }));
    steps.push(next(None));
    steps.push(json!({ "detail": "last" }));
    steps.push(json!({ "seen": "delivery" }));
    steps.push(clock("2026-09-08T10:06:00.000Z"));
    steps.push(next(None));
    steps.push(json!({ "calendar": "fail" }));
    steps.push(next(None));
    steps.push(clock("2026-09-08T10:12:00.000Z"));
    steps.push(json!({ "calendar": { "slots": [], "calendars": [] } }));
    steps.push(next(Some("uno")));
    steps.push(json!({ "seen": "delivery" }));
    steps.push(json!({ "brief": true }));
    steps.push(json!({ "off": ["connections"] }));
    steps.push(json!({ "brief": true }));
    steps.push(json!({ "off": ["mcp"] }));
    steps.push(json!({ "brief": true }));
    steps.push(json!({ "off": [] }));
    steps.extend(dumps());
    // A batch whose lease ran out and whose members changed.
    steps.push(policy(json!({ "daily_limit": 4, "cooldown_minutes": 5, "reminder_minutes": 5, "adaptive_cooldown": true })));
    steps.push(clock("2026-09-09T10:00:00.000Z"));
    steps.push(sql(
        "UPDATE assistant_source_cursors SET scanned_at='2026-09-09T09:59:00.000Z'",
    ));
    steps.push(next(Some("uno")));
    steps.push(sql(format!(
        "UPDATE assistant_cases SET revision=2 WHERE id='{}'",
        case_id(1)
    )));
    steps.push(next(Some("uno")));
    steps.push(next(Some("otro")));
    steps.push(clock("2026-09-09T10:02:00.000Z"));
    steps.push(next(Some("otro")));
    steps.push(json!({ "seen": "delivery" }));
    steps.push(clock("2026-09-09T10:05:00.000Z"));
    steps.push(next(None));
    steps.extend(dumps());
    boundaries(&mut steps);
    steps
}

/// Empties the queue and sets the policy of one scenario.
fn scenario(steps: &mut Vec<Value>, day: u32, notifications: Value) {
    for table in [
        "assistant_notice_batches",
        "assistant_notice_days",
        "assistant_work",
        "assistant_cases",
    ] {
        steps.push(sql(format!("DELETE FROM {table}")));
    }
    steps.push(json!({ "off": [] }));
    steps.push(json!({ "calendar": { "slots": [], "calendars": [] } }));
    steps.push(policy(notifications));
    steps.push(clock(&format!("2026-09-{day}T10:00:00.000Z")));
}

fn waiting(n: u32, score: u32) -> Value {
    case(
        n,
        ALFA,
        "meeting",
        "open",
        score,
        &format!("Asunto {n}"),
        json!({}),
    )
}

/// The edges of the reminders, the limits, the cooldown and the pauses.
fn boundaries(steps: &mut Vec<Value>) {
    let seen = || json!({ "seen": "delivery" });
    let after = |day: u32, time: &str| clock(&format!("2026-09-{day}T{time}:00.000Z"));
    scenario(
        steps,
        10,
        json!({ "daily_limit": 3, "cooldown_minutes": 5, "reminder_minutes": 30, "adaptive_cooldown": false, "interrupt_severity": null, "pause_in_meetings": false }),
    );
    steps.extend([
        waiting(1, 8),
        next(None),
        seen(),
        after(10, "10:01"),
        seen(),
    ]);
    steps.extend(dumps());
    for time in ["10:29", "10:31"] {
        steps.extend([after(10, time), next(None)]);
    }
    steps.extend([json!({ "detail": "last" }), seen()]);
    for time in ["11:05", "11:32"] {
        steps.extend([after(10, time), next(None)]);
    }
    steps.push(seen());
    steps.extend([after(10, "15:00"), next(None)]);

    scenario(
        steps,
        11,
        json!({ "daily_limit": 4, "cooldown_minutes": 5, "reminder_minutes": 30, "adaptive_cooldown": false, "interrupt_severity": null }),
    );
    steps.push(case(2, ALFA, "pr", "open", 9, "Revisión", json!({})));
    steps.push(case(
        3,
        ALFA,
        "slack",
        "open",
        9,
        "Hilo",
        json!({ "at": "2026-09-11T09:00:00.000Z" }),
    ));
    steps.extend([
        waiting(4, 6),
        next(None),
        json!({ "off": ["connections"] }),
        json!({ "detail": "last" }),
        next(None),
    ]);

    scenario(
        steps,
        14,
        json!({ "daily_limit": 4, "cooldown_minutes": 30, "reminder_minutes": 240, "adaptive_cooldown": true, "interrupt_severity": null }),
    );
    steps.extend([waiting(5, 6), next(None), seen()]);
    steps.extend((100..116).map(|n| waiting(n, 6)));
    for time in ["11:10", "12:01"] {
        steps.extend([after(14, time), next(None)]);
    }

    scenario(
        steps,
        15,
        json!({ "daily_limit": 4, "cooldown_minutes": 10, "reminder_minutes": 240, "adaptive_cooldown": true, "interrupt_severity": null }),
    );
    steps.extend([waiting(6, 6), next(None), seen()]);
    steps.extend((200..208).map(|n| waiting(n, 6)));
    for time in ["10:15", "10:21"] {
        steps.extend([after(15, time), next(None)]);
    }

    scenario(
        steps,
        16,
        json!({ "daily_limit": 4, "cooldown_minutes": 30, "reminder_minutes": 240, "adaptive_cooldown": false, "interrupt_severity": 9 }),
    );
    steps.extend([waiting(7, 6), next(None), seen(), waiting(8, 10)]);
    for time in ["10:04", "10:10"] {
        steps.extend([after(16, time), next(None)]);
    }

    scenario(
        steps,
        17,
        json!({ "daily_limit": 4, "cooldown_minutes": 5, "reminder_minutes": 30, "adaptive_cooldown": false, "interrupt_severity": null, "pause_in_meetings": true }),
    );
    steps.push(json!({ "calendar": { "slots": [], "calendars": [], "unverified": true } }));
    steps.extend([waiting(9, 8), next(None)]);
}

async fn ours(memory: &std::path::Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    let switches = world.clone();
    let queue = NotificationQueue::new(
        store.clone(),
        Arc::new(move |id: &str| !switches.off.lock().unwrap().contains(id)),
        Some(world.clone()),
    );
    let mut answers = Vec::new();
    let mut last = JsValue::Null;
    let text = |value: &JsValue, key: &str| {
        value
            .get(key)
            .and_then(|v| v.to_serde().as_str().map(str::to_owned))
    };
    for step in steps {
        let answer: Result<JsValue, Error> = async {
            if let Some(time) = step["clock"].as_str() {
                world.now.store(parse_date(time).unwrap(), Ordering::SeqCst);
            } else if let Some(query) = step["sql"].as_str() {
                let query = query.to_owned();
                write(&store.context.db, move |sql| {
                    Ok(sql.query(&query, &[]).map(drop)?)
                })
                .await?;
            } else if let Some(query) = step["dump"].as_str() {
                let query = query.to_owned();
                return write(&store.context.db, move |sql| {
                    jsons(&sql.query(&query, &[])?)
                })
                .await;
            } else if let Some(off) = step["off"].as_array() {
                *world.off.lock().unwrap() =
                    off.iter().map(|v| v.as_str().unwrap().to_owned()).collect();
            } else if let Some(calendar) = step.get("calendar") {
                *world.calendar.lock().unwrap() = calendar.clone();
            } else if let Some(consumer) = step.get("next") {
                let notices = queue.next(consumer.as_str().map(str::to_owned)).await?;
                if let Some(first) = notices.first() {
                    last = first.clone();
                }
                return Ok(JsValue::Array(notices));
            } else if let Some(mode) = step["seen"].as_str() {
                let delivery = text(&last, "delivery_id").filter(|_| mode == "delivery");
                let revision = last.get("revision").and_then(|v| v.to_serde().as_f64());
                queue
                    .seen(text(&last, "id").unwrap(), revision.unwrap(), delivery)
                    .await?;
            } else if let Some(id) = step["detail"].as_str() {
                let id = match id {
                    "last" => text(&last, "delivery_id").unwrap(),
                    other => other.to_owned(),
                };
                return queue.detail(id).await;
            } else {
                let off = world.off.lock().unwrap().clone();
                let (now, connections, mcp) = (
                    world.now_ms(),
                    !off.contains("connections"),
                    !off.contains("mcp"),
                );
                let section = store
                    .read(move |sql| brief_email_reminders(sql, now, connections, mcp))
                    .await?;
                return Ok(JsValue::String(section.as_str().into()));
            }
            Ok(JsValue::Null)
        }
        .await;
        answers.push(match answer {
            Ok(value) => stringify(&value),
            Err(Error::Refused(error)) => json!({ "error": error.message }).to_string(),
            Err(error) => panic!("{error}"),
        });
    }
    db.close();
    answers
}

#[tokio::test(flavor = "multi_thread")]
async fn notices_of_the_assistants_match() {
    let folder = std::env::temp_dir().join(format!("hub-notices-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let steps = steps();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(&steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-notices-reference.mjs"))
        .arg(&theirs)
        .arg(&file)
        .env("REPOSITORY", repository())
        .env("TZ", "America/Argentina/Buenos_Aires")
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
    let ours = ours(&mine, &steps).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(ours, expected, "line {at}: {}", steps[at]);
    }
    assert_eq!(ours.len(), expected.len());
}
