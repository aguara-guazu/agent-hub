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
use hub_memory::schedules::daily::close::{Automation, DailyClose};
use hub_memory::schedules::daily::project::ProjectStatus;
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
    activated: Mutex<Value>,
    pushes: Mutex<Value>,
    assignees: Mutex<Value>,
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
    fn assignee_of<'a>(&'a self, key: &'a str) -> Reply<'a, (Option<String>, bool), Error> {
        let seen = self.assignees.lock().unwrap()[key].clone();
        Box::pin(async move {
            if seen == "error" {
                return Err(unreadable());
            }
            let account = seen[0].as_str().map(str::to_owned);
            Ok((account, seen[1] == true))
        })
    }
}

fn unreadable() -> Error {
    Error::Refused(hub_contracts::ContractError::internal())
}

fn reading<'a>(value: &Value) -> Reply<'a, Vec<AttentionLine>, Error> {
    let lines = (!value.is_null()).then(|| lines(value));
    Box::pin(async move { lines.ok_or_else(unreadable) })
}

impl Automation for World {
    fn activated(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        reading(&self.activated.lock().unwrap())
    }
    fn pushes(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        reading(&self.pushes.lock().unwrap())
    }
}

/// What a synthesis template collects, asks, renders from `asked.answer` and writes.
async fn narrated(template: &dyn Template, asked: &Value, db: &hub_store::Database) -> JsValue {
    let text = |key: &str| asked[key].as_str().map(str::to_owned);
    let run = RunContext {
        run_id: text("run_id").unwrap(),
        schedule_id: "schedule".into(),
        generation: 1.0,
        scheduled_for: text("scheduled_for").unwrap(),
        scope: template.spec().scope.into(),
        project_id: text("project_id"),
        title: "T".into(),
        params: JsValue::Object(Vec::new()),
        instructions: String::new(),
        covered_since: text("covered_since"),
        trigger: "clock".into(),
        deferred_until: None,
        extend_from: text("extend_from"),
        cancel: Cancel::never(),
    };
    let package = template.collect(&run).await.unwrap();
    let wanted = template.synthesis(&package);
    let answer = (!asked["answer"].is_null()).then(|| JsValue::from(&asked["answer"]));
    let accepted = answer
        .as_ref()
        .is_some_and(|answer| template.accepts(answer));
    let draft = template.render(&run, &package, answer.as_ref(), asked["model"].as_str());
    let field = |key: &str, value: JsValue| (key.into(), value);
    let said = |value: &str| JsValue::from(&json!(value));
    let sections = package.sections.iter().map(|section| {
        JsValue::Object(vec![
            field("id", said(&section.id)),
            field("title", said(&section.title)),
            field("data", section.data.clone()),
            field("sources", JsValue::Array(section.sources.clone())),
            field("model_visible", JsValue::Bool(section.model_visible)),
        ])
    });
    let sections = JsValue::Array(sections.collect());
    let wanted = wanted.map_or(JsValue::Null, |wanted| {
        JsValue::Object(vec![
            field("system", said(wanted.system)),
            field("output", wanted.output),
            field(
                "max_input_chars",
                JsValue::from(&json!(wanted.max_input_chars)),
            ),
        ])
    });
    let snapshots = draft.snapshots;
    let writers = draft.writers;
    let versions = write(db, move |sql| {
        for writer in writers {
            writer(sql)?;
        }
        snapshots
            .into_iter()
            .map(|(project, snapshot)| Ok(json!([project, snapshot(sql)? as i64])))
            .collect::<Result<Vec<Value>, Error>>()
    })
    .await
    .unwrap();
    JsValue::Object(vec![
        field("project_ids", JsValue::from(&json!(package.project_ids))),
        field("remote_allowed", JsValue::Bool(package.remote_allowed)),
        field("sections", sections),
        field("synthesis", wanted),
        field("accepted", JsValue::Bool(accepted)),
        field(
            "draft",
            JsValue::Object(vec![
                field("kind", said(draft.kind)),
                field("title", said(&draft.title)),
                field("body_md", said(&draft.body_md)),
                field("items", JsValue::Array(draft.items)),
                field("proposed_effects", JsValue::Array(draft.proposed_effects)),
            ]),
        ),
        field("versions", JsValue::from(&Value::Array(versions))),
    ])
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
        } else if let Some(query) = step["dump"].as_str() {
            let query = query.to_owned();
            answer = write(&db, move |sql| {
                hub_memory::sql::jsons(&sql.query(&query, &[])?)
            })
            .await
            .unwrap();
        } else if let Some(asked) = step.get("status") {
            let template = ProjectStatus {
                store: store.clone(),
                zone: Arc::new(move || zone.to_owned()),
            };
            answer = narrated(&template, asked, &db).await;
        } else if let Some(asked) = step.get("close") {
            *world.account.lock().unwrap() = asked["account"].clone();
            *world.activated.lock().unwrap() = asked["activated"].clone();
            *world.pushes.lock().unwrap() = asked["pushes"].clone();
            *world.assignees.lock().unwrap() = asked["assignees"].clone();
            let template = DailyClose {
                store: store.clone(),
                zone: Arc::new(move || zone.to_owned()),
                automation: (asked["automation"] != false)
                    .then(|| world.clone() as Arc<dyn Automation>),
                jira: asked
                    .get("account")
                    .map(|_| world.clone() as Arc<dyn JiraGuard>),
                workday_hours: {
                    let hours = asked["workday_hours"].as_f64();
                    Arc::new(move || hours)
                },
            };
            answer = narrated(&template, asked, &db).await;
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
            let draft = template.render(&run, &package, None, None);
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

fn sql(query: String) -> Value {
    json!({ "sql": query })
}

fn quoted(value: Option<&str>) -> String {
    value.map_or_else(|| "NULL".to_owned(), |value| format!("'{value}'"))
}

struct Seed<'a> {
    id: &'a str,
    status: &'a str,
    updated: &'a str,
    closed: Option<&'a str>,
    account: &'a str,
    kind: &'a str,
}

fn work(number: u32, seed: Seed<'_>) -> Value {
    let Seed {
        id,
        status,
        updated,
        closed,
        account,
        kind,
    } = seed;
    let closed = quoted(closed);
    let key = if kind == "jira" {
        format!("'OPS-{id}'")
    } else {
        "NULL".into()
    };
    sql(format!(
        "INSERT INTO tasks(id,project_id,kind,title,status,external_key,external_site,issue_type,assignee,assignee_account_id,created_by,updated_by,created_at,updated_at,closed_at) VALUES('{id}','{}','{kind}','Tarea {id}','{status}',{key},'{}','Task','Ana','{account}','t','t','2026-08-01T00:00:00.000Z','{updated}',{closed})",
        project(number),
        if id == "t1" {
            ""
        } else {
            "https://jira.example"
        }
    ))
}

fn note(id: &str, number: u32, task: Option<&str>, state: &str, at: &str, text: &str) -> Value {
    let task = quoted(task);
    sql(format!(
        "INSERT INTO agent_notes(id,agent_id,agent_label,project_id,task_id,text,state,created_at,updated_at) VALUES('{id}','a','A','{}',{task},'{text}','{state}','{at}','{at}')",
        project(number)
    ))
}

fn moved(task: &str, action: &str, at: &str) -> Value {
    sql(format!(
        "INSERT INTO task_events(task_id,action,actor,created_at) VALUES('{task}','{action}','t','{at}')"
    ))
}

fn linked(from: &str, to: &str, kind: &str, data: &str) -> Value {
    sql(format!(
        "INSERT INTO links(id,from_id,to_id,type,data) VALUES('{from}-{kind}-{to}','{from}','{to}','{kind}','{data}')"
    ))
}

fn daily_steps() -> Vec<Value> {
    let now = "2026-09-06T20:30:00.000Z";
    let today = "2026-09-06T14:00:00.000Z";
    let earlier = "2026-09-04T14:00:00.000Z";
    let old = "2026-07-01T00:00:00.000Z";
    let mut steps = vec![json!({ "clock": now })];
    for (number, title, data) in [
        (
            1,
            "Zeta",
            json!({ "jira_project_key": "OPS", "jira_synced_at": "2026-09-06T19:00:00.000Z", "jira_site_url": "https://site.example", "description": "d".repeat(1600) }),
        ),
        (2, "alfa", json!({ "remote_processing": false })),
        (3, "Vacío", json!({ "jira_project_key": "" })),
        (4, "Sin seguimiento", json!({})),
        (5, "Archivado", json!({})),
    ] {
        steps.push(entity(&project(number), "project", title, data));
        if number != 4 {
            steps.push(follow(number, "project_status"));
        }
    }
    steps.push(sql(format!("INSERT INTO project_archive_state(project_id,archived_at,version) VALUES('{}','2026-09-01T00:00:00.000Z',1)", project(5))));
    let status = |run: &str, number: u32, answer: Value| json!({ "status": { "id": "project_status", "run_id": run, "scheduled_for": now, "project_id": project(number), "covered_since": null, "answer": answer, "model": "m-1" } });
    steps.push(sql(
        "UPDATE entities SET created_at='2026-09-05T00:00:00.000Z'".into(),
    ));
    // Nothing recorded yet.
    steps.push(status("s0", 3, Value::Null));
    for (id, state, updated, closed, account) in [
        ("t1", "in_progress", today, None, "me"),
        ("t2", "blocked", earlier, None, "me"),
        ("t3", "todo", old, None, "me"),
        ("t4", "done", today, Some(today), "me"),
        ("t5", "done", old, Some(old), "me"),
        ("t6", "in_progress", today, None, "other"),
        ("t7", "dropped", today, Some(today), "me"),
        ("t8", "blocked", old, None, "me"),
    ] {
        steps.push(work(
            1,
            Seed {
                id,
                status: state,
                updated,
                closed,
                account,
                kind: "jira",
            },
        ));
    }
    steps.push(work(
        1,
        Seed {
            id: "p1",
            status: "todo",
            updated: today,
            closed: None,
            account: "me",
            kind: "pending",
        },
    ));
    steps.push(work(
        2,
        Seed {
            id: "u1",
            status: "in_progress",
            updated: today,
            closed: None,
            account: "me",
            kind: "jira",
        },
    ));
    steps.push(sql("UPDATE tasks SET created_at='2026-08-01T00:00:00.000Z',closed_at='2026-08-20T12:00:00.000Z' WHERE id='t5'".into()));
    steps.push(sql(format!("INSERT INTO hour_estimates(id,project_id,task_id,approved_seconds,state) VALUES('h0','{}','t5',5400,'approved')", project(1))));
    for (task, action, at) in [
        ("t1", "updated", today),
        ("t1", "created", today),
        ("t2", "moved", earlier),
        ("t4", "moved", today),
        ("t6", "moved", today),
        ("t8", "moved", today),
        ("u1", "moved", today),
    ] {
        steps.push(moved(task, action, at));
    }
    let long = "n".repeat(350);
    for (id, task, state, at, text) in [
        (
            "n1",
            Some("t1"),
            "working",
            "2026-09-06T12:00:00.000Z",
            "primera",
        ),
        (
            "n2",
            Some("t1"),
            "blocked",
            "2026-09-06T13:00:00.000Z",
            "falta   la clave",
        ),
        (
            "n3",
            Some("t1"),
            "done",
            "2026-09-06T15:00:00.000Z",
            long.as_str(),
        ),
        (
            "n4",
            Some("t1"),
            "working",
            "2026-09-06T16:00:00.000Z",
            "cuarta",
        ),
        ("n5", Some("t6"), "blocked", today, "de otra persona"),
        ("n6", None, "working", today, "sin tarea"),
        ("n7", Some("t2"), "blocked", today, "espera revisión"),
        ("n8", Some("t3"), "blocked", today, "reasignada"),
    ] {
        steps.push(note(id, 1, task, state, at, text));
    }
    steps.push(entity(
        "src",
        "document",
        "Fuente",
        json!({ "remote_processing": false }),
    ));
    for (id, number, data, link) in [
        (
            "f1",
            1,
            json!({ "category": "decision", "text": "x".repeat(700), "occurred_at": today }),
            "{}",
        ),
        (
            "f2",
            1,
            json!({ "category": "risk", "text": "vieja", "occurred_at": old }),
            "{}",
        ),
        (
            "f3",
            1,
            json!({ "category": "risk", "text": "archivada", "memory_state": "archived" }),
            "{}",
        ),
        (
            "f4",
            1,
            json!({ "category": "risk", "text": "propuesta" }),
            "{\"proposed\":1}",
        ),
        (
            "f5",
            1,
            json!({ "category": "risk", "text": "caducada", "stale": true }),
            "{}",
        ),
        (
            "f6",
            1,
            json!({ "category": "risk", "text": "rechazada", "review_state": "rejected" }),
            "{}",
        ),
        (
            "f7",
            1,
            json!({ "category": "finding", "text": "local", "remote_processing": false }),
            "{}",
        ),
        (
            "f8",
            1,
            json!({ "category": "summary", "text": "de fuente local", "occurred_at": earlier }),
            "{}",
        ),
        (
            "f9",
            1,
            json!({ "category": "preference", "text": "otra categoría" }),
            "{}",
        ),
        (
            "c1",
            1,
            json!({ "category": "hour_correction", "text": "Corrigió OPS-1", "occurred_at": old }),
            "{}",
        ),
    ] {
        steps.push(entity(id, "fact", id, data));
        steps.push(linked(id, &project(number), "project", link));
    }
    steps.push(linked("f8", "src", "derived_from", "{}"));
    steps.push(sql(
        "UPDATE entities SET created_at='2026-09-05T00:00:00.000Z'".into(),
    ));
    steps.push(sql("INSERT INTO connectors(id,provider,name,enabled,last_success_at,last_error) VALUES('k1','slack','S',1,'2026-09-06T18:00:00.000Z','x'),('k2','google','G',1,'2026-09-01T00:00:00.000Z',''),('k3','jira','J',1,NULL,NULL)".into()));
    for (id, at) in [
        ("e1", "2026-09-06T13:00:00Z"),
        ("e2", "2026-09-05T13:00:00Z"),
    ] {
        steps.push(entity(id, "event", id, json!({ "occurred_at": at })));
        steps.push(linked(id, &project(1), "project", "{}"));
    }
    let paragraphs = json!({ "where": "  en curso ", "changed": "algo", "proposes": "seguir", "refs": ["t1", "f1", "zz", "t1", "n1"] });
    steps.push(status("s1", 1, paragraphs.clone()));
    steps.push(status("s2", 1, paragraphs.clone()));
    steps.push(status(
        "s3",
        1,
        json!({ "where": "w", "changed": "c", "proposes": "p" }),
    ));
    steps.push(status(
        "s4",
        1,
        json!({ "where": " ", "changed": "c", "proposes": "p" }),
    ));
    steps.push(status("s5", 2, Value::Null));
    steps.push(status(
        "s6",
        1,
        json!({ "where": "w", "changed": "c", "proposes": "p", "more": 1 }),
    ));
    let mut covered = status("s7", 1, Value::Null);
    covered["status"]["covered_since"] = json!("2026-09-06T12:30:00Z");
    steps.push(covered);
    // Without a failed connector, only the age of a source makes the status outdated.
    steps.push(sql("UPDATE connectors SET last_error=NULL".into()));
    steps.push(status("s8", 1, Value::Null));

    let activated = json!([1, 2, 3, 4, 5].map(|number| json!({ "ref": project(number), "summary": "a", "at": now, "project_id": project(number) })));
    let push = |reference: &str, number: u32| json!({ "ref": reference, "summary": format!("Empujar {reference}"), "at": now, "project_id": project(number), "kind": "git_push", "effect": { "repo_id": "r", "ref": "refs/heads/x", "local_sha": reference } });
    let pushes = json!([push("abc", 1), push("def", 4), push("fed", 3)]);
    let assignees = json!({ "OPS-t1": ["me", true], "OPS-t2": [null, false], "OPS-t3": ["other", true], "OPS-t4": "error", "OPS-t8": ["me", false], "OPS-u1": ["me", true] });
    let estimate = |task: &str, seconds: u32, extra: Value| {
        let mut entry = json!({ "task_id": task, "seconds": seconds, "basis": " según   notas ", "confidence": "medium", "changes_if": "si faltan datos" });
        for (key, value) in extra.as_object().unwrap() {
            entry[key] = value.clone();
        }
        entry
    };
    let answer = json!({ "estimates": [
        estimate("t1", 4000, json!({ "assumptions": ["uno", "dos"], "adjusted_by_corrections": true, "transition": { "to_category": "done", "basis": "terminada" } })),
        estimate("t1", 7200, json!({})),
        estimate("t2", 61, json!({ "confidence": "low" })),
        estimate("t4", 86400, json!({ "confidence": "high", "transition": { "to_category": "done", "basis": "cerrada" } })),
        estimate("u1", 2700, json!({ "adjusted_by_corrections": true })),
        estimate("zz", 3600, json!({})),
    ] });
    let close = |run: &str, extra: Value| {
        let mut asked = json!({ "id": "daily_close", "run_id": run, "scheduled_for": "2026-09-06T20:30:00.000Z", "covered_since": null, "extend_from": null, "account": "me", "activated": activated, "pushes": pushes, "assignees": assignees, "answer": answer, "model": "m-2", "workday_hours": null });
        for (key, value) in extra.as_object().unwrap() {
            match value.as_str() {
                Some("absent") => drop(asked.as_object_mut().unwrap().remove(key)),
                _ => asked[key] = value.clone(),
            }
        }
        json!({ "close": asked })
    };
    steps.push(close("c1", json!({})));
    steps.push(close("c2", json!({ "answer": null, "model": null })));
    steps.push(close("c3", json!({ "account": null })));
    steps.push(close(
        "c4",
        json!({ "account": "absent", "activated": null, "pushes": null }),
    ));
    steps.push(close("c5", json!({ "automation": false })));
    steps.push(close(
        "c6",
        json!({ "extend_from": "2026-09-04T03:00:00Z", "workday_hours": 2.0 }),
    ));
    steps.push(close(
        "c7",
        json!({ "answer": { "estimates": [estimate("t1", 59, json!({}))] } }),
    ));
    steps.push(close("c9", json!({ "answer": { "estimates": [estimate("t1", 1800, json!({}))] }, "workday_hours": 0.5 })));
    steps.push(close("c8", json!({ "activated": [], "pushes": [] })));
    steps.push(json!({ "dump": "SELECT id,run_id,project_id,task_id,issue_key,estimated_seconds,basis,confidence,assumptions,method,model,state FROM hour_estimates ORDER BY id" }));
    steps.push(json!({ "dump": "SELECT project_id,version,as_of,coverage,pending,deterministic,synthesis,model,source_watermark,freshness FROM project_status_snapshots ORDER BY project_id,version" }));
    steps
}

#[tokio::test]
async fn the_status_and_the_close_match_the_reference() {
    for zone in ["America/Argentina/Buenos_Aires", "America/Santiago"] {
        compare(&daily_steps(), zone).await;
    }
}
