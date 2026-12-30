//! The daily templates of this crate and of 1.0.3 over the same memory rows. Needs `node` and the
//! compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::schedules::contract::{
    AttentionLine, Availabilities, DecisionRequest, DeliveryReceipt, Effects, Refusal, RunContext,
    Template,
};
use hub_memory::schedules::daily::JiraGuard;
use hub_memory::schedules::daily::brief::DailyBrief;
use hub_memory::sql::write;
use hub_memory::store::Store;
use hub_memory::{Cancel, Clock, Error, Reply};
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    account: Mutex<Value>,
    pending: Mutex<Value>,
    carryover: Mutex<Value>,
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl hub_memory::Switches for World {
    fn enabled(&self, _: hub_contracts::modules::ModuleId) -> bool {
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

fn lines(value: &Value) -> Vec<AttentionLine> {
    let line = |line: &Value| {
        let text = |key: &str| line[key].as_str().map(str::to_owned);
        AttentionLine {
            reference: text("ref").unwrap(),
            summary: text("summary").unwrap(),
            at: text("at").unwrap(),
            project_id: text("project_id"),
            effect: line.get("effect").map(JsValue::from),
            kind: match line["kind"].as_str() {
                Some("git_push") => Some("git_push"),
                Some("jira_comment") => Some("jira_comment"),
                _ => None,
            },
        }
    };
    value.as_array().unwrap().iter().map(line).collect()
}

impl Effects for World {
    fn available(&self) -> Reply<'_, Availabilities, Error> {
        unreachable!("nothing is delivered")
    }
    fn deliver<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: f64,
    ) -> Reply<'a, DeliveryReceipt, Error> {
        unreachable!("nothing is delivered")
    }
    fn prepare_decision(&self, _: DecisionRequest) -> Reply<'_, String, Refusal> {
        unreachable!("nothing is delivered")
    }
    fn revoke_all(&self) -> Reply<'_, usize, Error> {
        unreachable!("nothing is delivered")
    }
    fn reply_tick(&self) -> Reply<'_, Option<JsValue>, Error> {
        unreachable!("nothing is delivered")
    }
    fn action_tick(&self) -> Reply<'_, Option<JsValue>, Error> {
        unreachable!("nothing is delivered")
    }
    fn pending_responses(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        let lines = lines(&self.pending.lock().unwrap());
        Box::pin(async { Ok(lines) })
    }
    fn carryover_items(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        let lines = lines(&self.carryover.lock().unwrap());
        Box::pin(async { Ok(lines) })
    }
}

impl JiraGuard for World {
    fn owner_account_id(&self) -> Reply<'_, Option<String>, Error> {
        let account = self.account.lock().unwrap().as_str().map(str::to_owned);
        Box::pin(async { Ok(account) })
    }
    fn assignee_of<'a>(&'a self, _: &'a str) -> Reply<'a, (Option<String>, bool), Error> {
        Box::pin(async { Ok((None, false)) })
    }
}

async fn ours(memory: &Path, steps: &[Value], zone: &'static str) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    let mut answers = Vec::new();
    for step in steps {
        let mut answer = JsValue::Null;
        if let Some(at) = step["clock"].as_str() {
            world.now.store(parse_date(at).unwrap(), Ordering::SeqCst);
        } else if let Some(query) = step["sql"].as_str() {
            let query = query.to_owned();
            write(&db, move |sql| Ok(sql.query(&query, &[]).map(drop)?))
                .await
                .unwrap();
        } else {
            let asked = &step["brief"];
            let text = |key: &str| asked[key].as_str().map(str::to_owned);
            *world.account.lock().unwrap() = asked["account"].clone();
            *world.pending.lock().unwrap() = asked["pending"].clone();
            *world.carryover.lock().unwrap() = asked["carryover"].clone();
            let effects = (!asked["pending"].is_null()).then(|| world.clone() as Arc<dyn Effects>);
            let jira = asked
                .get("account")
                .map(|_| world.clone() as Arc<dyn JiraGuard>);
            let template = DailyBrief {
                store: store.clone(),
                zone: Arc::new(move || zone.to_owned()),
                effects,
                jira,
            };
            let run = RunContext {
                run_id: text("run_id").unwrap(),
                schedule_id: "schedule".into(),
                generation: 1.0,
                scheduled_for: text("scheduled_for").unwrap(),
                scope: "owner".into(),
                project_id: None,
                title: "Brief diario".into(),
                params: JsValue::Object(Vec::new()),
                instructions: String::new(),
                covered_since: text("covered_since"),
                trigger: text("trigger").unwrap(),
                deferred_until: text("deferred_until"),
                extend_from: None,
                cancel: Cancel::never(),
            };
            let package = template.collect(&run).await.unwrap();
            let draft = template.render(&run, &package, None);
            let ids: Vec<Value> = package.project_ids.iter().map(|id| json!(id)).collect();
            let field = |key: &str, value: JsValue| (key.into(), value);
            let text = |value: &str| JsValue::from(&json!(value));
            answer = JsValue::Object(vec![
                field("project_ids", JsValue::from(&Value::Array(ids))),
                field("data", package.sections[0].data.clone()),
                field(
                    "draft",
                    JsValue::Object(vec![
                        field("kind", text(draft.kind)),
                        field("title", text(&draft.title)),
                        field("body_md", text(&draft.body_md)),
                        field("items", JsValue::Array(draft.items)),
                        field("proposed_effects", JsValue::Array(draft.proposed_effects)),
                        field("snapshot_refs", JsValue::Array(draft.snapshot_refs)),
                    ]),
                ),
            ]);
        }
        answers.push(stringify(&answer));
    }
    db.close();
    answers
}

async fn compare(steps: &[Value], zone: &'static str) {
    let folder = std::env::temp_dir().join(format!("hub-daily-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("schedule-daily-reference.mjs"))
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
    let ours = ours(&mine, steps, zone).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(ours, expected, "{zone}, line {at}: {}", steps[at]);
    }
    assert_eq!(ours.len(), expected.len());
}

fn project(number: u32) -> String {
    format!(
        "{number}{number}{number}{number}{number}{number}{number}{number}-1111-4111-8111-111111111111"
    )
}

fn entity(id: &str, kind: &str, title: &str, data: Value) -> Value {
    json!({ "sql": format!("INSERT INTO entities(id,kind,title,data) VALUES('{id}','{kind}','{title}','{data}')") })
}

fn follow(number: u32, template: &str) -> Value {
    let (scope, owner) = match template {
        "project_status" => ("project", format!("'{}'", project(number))),
        _ => ("owner", "NULL".to_owned()),
    };
    json!({ "sql": format!("INSERT INTO schedules(id,scope,project_id,template,template_version,kind,title,recurrence,delivery,misfire,grace_minutes,target_key,state,created_by_kind) VALUES('s{number}-{template}','{scope}',{owner},'{template}',1,'notice','T','{{}}','[]','skip',0,'k{number}{template}','active','human')") })
}

fn snapshot(number: u32, version: u32, freshness: &str, reason: Value, synthesis: Value) -> Value {
    let coverage = json!({ "narrative_reason": reason, "notes": number % 3, "facts": 0, "sources": [{ "source": "jira", "failed": number == 2 }, { "source": "slack", "failed": false }] });
    let deterministic = json!({ "state": (["on_track", "at_risk", "blocked", "unknown"])[number as usize % 4], "numbers": { "open": number, "blocked": 1, "stale_open": 2, "done_in_window": number % 2 } });
    let marks = json!({ "jira": format!("2026-09-0{number}T10:00:00.000Z"), "slack": if number == 3 { Value::Null } else { json!("2026-09-06T02:00:00.000Z") } });
    let synthesis = match synthesis {
        Value::Null => "NULL".to_owned(),
        synthesis => format!("'{synthesis}'"),
    };
    json!({ "sql": format!("INSERT INTO project_status_snapshots(id,project_id,version,as_of,coverage,pending,deterministic,synthesis,source_watermark,freshness) VALUES('v{number}-{version}','{}',{version},'2026-09-0{version}T11:30:00.000Z','{coverage}',NULL,'{deterministic}',{synthesis},'{marks}','{freshness}')", project(number)) })
}

fn task(id: &str, number: u32, status: &str, due: Option<&str>, account: &str) -> Value {
    let due = due.map_or_else(|| "NULL".to_owned(), |due| format!("'{due}'"));
    json!({ "sql": format!("INSERT INTO tasks(id,project_id,kind,title,status,external_key,due_at,assignee_account_id,created_by,updated_by,updated_at) VALUES('{id}','{}','jira','Tarea   {id} con  espacios','{status}','OPS-{id}',{due},'{account}','t','t','2026-09-04T09:00:00.000Z')", project(number)) })
}

fn brief(run: &str, scheduled: &str, extra: Value) -> Value {
    let mut asked = json!({ "id": "daily_brief", "run_id": run, "scheduled_for": scheduled, "covered_since": null, "trigger": "clock", "deferred_until": null, "account": "me", "pending": null, "carryover": null });
    for (key, value) in extra.as_object().unwrap() {
        match value.as_str() {
            Some("absent") => drop(asked.as_object_mut().unwrap().remove(key)),
            _ => asked[key] = value.clone(),
        }
    }
    json!({ "brief": asked })
}

fn steps() -> Vec<Value> {
    let scheduled = "2026-09-06T11:00:00.000Z";
    let mut steps = vec![
        json!({ "clock": "2026-09-06T11:02:00.000Z" }),
        // Without projects there is nothing new.
        brief("r0", scheduled, json!({})),
        brief(
            "r1",
            scheduled,
            json!({ "account": "absent", "pending": [], "carryover": [] }),
        ),
    ];
    for (number, title) in [
        (1, "Zeta"),
        (2, "alfa"),
        (3, "Álamo"),
        (4, "Sin estado"),
        (5, "Archivado"),
    ] {
        steps.push(entity(&project(number), "project", title, json!({})));
        steps.push(follow(number, "project_status"));
    }
    steps.push(json!({ "sql": format!("INSERT INTO project_archive_state(project_id,archived_at,version) VALUES('{}','2026-09-01T00:00:00.000Z',1)", project(5)) }));
    let long = json!({ "where": "d".repeat(1300), "changed": "c", "proposes": "p" });
    steps.extend([
        snapshot(1, 1, "current", json!(null), json!(null)),
        snapshot(
            1,
            2,
            "current",
            json!(null),
            json!({ "where": "en curso", "changed": "poco", "proposes": "seguir" }),
        ),
        snapshot(2, 1, "stale_no_report", json!("model_failed"), json!(null)),
        snapshot(3, 3, "excluded_remote", json!("no_activity"), json!(null)),
        snapshot(5, 1, "current", json!(null), json!(null)),
    ]);
    for (id, title, at, status) in [
        (
            "e1",
            "Reunión   temprana",
            "2026-09-06T04:30:00Z",
            "confirmed",
        ),
        ("e2", "Cancelada", "2026-09-06T12:00:00Z", "cancelled"),
        ("e3", "Víspera", "2026-09-06T02:30:00Z", "confirmed"),
        ("e4", "Noche", "2026-09-06T23:30:00-03:00", "confirmed"),
        ("e5", "Del archivado", "2026-09-06T13:00:00Z", "confirmed"),
        ("e6", "Sin proyecto", "2026-09-06T14:00:00Z", "confirmed"),
    ] {
        steps.push(entity(
            id,
            "event",
            title,
            json!({ "occurred_at": at, "status": status }),
        ));
    }
    for (from, to) in [("e1", 2), ("e1", 1), ("e5", 5), ("e2", 1)] {
        steps.push(json!({ "sql": format!("INSERT INTO links(from_id,to_id,type) VALUES('{from}','{}','project')", project(to)) }));
    }
    steps.extend([
        task("1", 1, "blocked", None, "me"),
        task("2", 2, "todo", Some("2026-09-06"), "me"),
        task("3", 2, "in_progress", Some("2026-09-02"), "me"),
        task("4", 2, "todo", Some("2026-09-09"), "me"),
        task("5", 2, "done", Some("2026-09-01"), "me"),
        task("6", 3, "blocked", None, "other"),
        task("7", 5, "blocked", None, "me"),
    ]);
    let pending = json!([
        { "ref": "p1", "summary": "Responder   al canal", "at": "2026-09-05T20:00:00.000Z", "project_id": project(2) },
        { "ref": "p2", "summary": "x".repeat(260), "at": "2026-09-06T09:00:00.000Z" },
        { "ref": "p3", "summary": "Del archivado", "at": "2026-09-06T09:00:00.000Z", "project_id": project(5) },
    ]);
    let worklog = json!({ "kind": "jira_worklog", "site": null, "issue_key": "OPS-1", "seconds": 3600, "started": "2026-09-05T03:00:00.000Z", "estimate_id": "est-1" });
    let push = json!({ "repo_id": "r", "ref": "refs/heads/x", "local_sha": "abc" });
    let carried = |reference: &str, project_id: Value, kind: Value, effect: &Value| {
        let mut line = json!({ "ref": reference, "summary": format!("Pendiente {reference}"), "at": "2026-09-05T20:00:00.000Z", "effect": effect });
        if !project_id.is_null() {
            line["project_id"] = project_id;
        }
        if !kind.is_null() {
            line["kind"] = kind;
        }
        line
    };
    let carryover = json!([
        carried("c1", json!(project(1)), json!(null), &worklog),
        carried("c2", json!(project(2)), json!("git_push"), &push),
        carried("c3", json!(null), json!(null), &worklog),
        carried("c4", json!(project(2)), json!("jira_comment"), &worklog),
        carried("c5", json!(project(2)), json!(null), &push),
        carried("c6", json!(project(5)), json!(null), &worklog),
    ]);
    steps.push(brief(
        "r2",
        scheduled,
        json!({ "pending": pending, "carryover": carryover }),
    ));
    steps.push(brief(
        "r3",
        scheduled,
        json!({ "account": null, "covered_since": "2026-09-05T11:00:00.000Z" }),
    ));
    steps.push(json!({ "clock": "2026-09-06T11:20:00.000Z" }));
    steps.push(brief(
        "r4",
        scheduled,
        json!({ "trigger": "misfire", "covered_since": "2026-08-20T11:00:00.000Z" }),
    ));
    steps.push(brief(
        "r5",
        scheduled,
        json!({ "deferred_until": "2026-09-06T11:15:00.000Z" }),
    ));
    // Uncertain deliveries, a close that never ran and enough lines to fold the list.
    steps.push(follow(9, "daily_close"));
    for run in 0..12 {
        steps.push(json!({ "sql": format!("INSERT INTO schedule_runs(id,schedule_id,scheduled_for,schedule_revision,definition,trigger,state,phase,skip_reason) VALUES('run-{run:02}','s9-daily_close','2026-09-05T{run:02}:00:00.000Z',1,'{{}}','clock','skipped','done','misfire_out_of_grace')") }));
    }
    steps.push(json!({ "sql": "INSERT INTO schedule_deliveries(id,run_id,target,state,updated_at) VALUES('d1','run-00','gmail_self','uncertain','2026-09-05T01:00:00.000Z')" }));
    steps.push(brief(
        "r6",
        scheduled,
        json!({ "pending": pending, "carryover": [] }),
    ));
    // Long blocks push the body over its limit.
    for number in [1, 2, 3, 4, 6, 7, 8] {
        if number > 5 {
            steps.push(entity(
                &project(number),
                "project",
                &format!("Extra {number}"),
                json!({}),
            ));
            steps.push(follow(number, "project_status"));
        }
        steps.push(snapshot(
            number,
            9,
            "current",
            json!("extraction_disabled"),
            long.clone(),
        ));
    }
    steps.push(brief("r7", scheduled, json!({})));
    steps
}

#[tokio::test]
async fn the_brief_matches_the_reference() {
    for zone in ["America/Argentina/Buenos_Aires", "America/Santiago"] {
        compare(&steps(), zone).await;
    }
}
