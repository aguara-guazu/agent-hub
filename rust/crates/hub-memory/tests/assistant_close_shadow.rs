//! The comparison of two closes of one project against 1.0.3. Needs `node` and the compiled
//! packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::assistants::close_shadow::{CloseSources, Comparison, compare_close};
use hub_memory::schedules::contract::AttentionLine;
use hub_memory::schedules::daily::JiraGuard;
use hub_memory::schedules::daily::close::Automation;
use hub_memory::sql::write;
use hub_memory::store::Store;
use hub_memory::{Clock, Error, Reply};
use serde_json::{Value, json};

const ONE: &str = "11111111-1111-4111-8111-111111111111";
const TWO: &str = "22222222-1111-4111-8111-111111111111";
const ZONE: &str = "America/Argentina/Buenos_Aires";

#[derive(Default)]
struct World {
    now: AtomicI64,
    script: Mutex<Value>,
}

impl World {
    fn lines(&self, key: &str) -> Result<Vec<AttentionLine>, Error> {
        let script = self.script.lock().unwrap().clone();
        let Some(lines) = script[key].as_array() else {
            let error = hub_contracts::ContractError::internal();
            return Err(Error::Refused(error));
        };
        let line = |line: &Value| {
            let text = |key: &str| line[key].as_str().map(str::to_owned);
            AttentionLine {
                reference: text("ref").unwrap(),
                summary: text("summary").unwrap(),
                at: text("at").unwrap(),
                project_id: text("project_id"),
                effect: line.get("effect").map(JsValue::from),
                kind: (line["kind"] == "git_push").then_some("git_push"),
            }
        };
        Ok(lines.iter().map(line).collect())
    }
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

impl Automation for World {
    fn activated(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        let lines = self.lines("activated");
        Box::pin(async { lines })
    }
    fn pushes(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        let lines = self.lines("pushes");
        Box::pin(async { lines })
    }
}

impl JiraGuard for World {
    fn owner_account_id(&self) -> Reply<'_, Option<String>, Error> {
        Box::pin(async { Ok(Some("me".to_owned())) })
    }
    fn assignee_of<'a>(&'a self, _: &'a str) -> Reply<'a, (Option<String>, bool), Error> {
        Box::pin(async { Ok((Some("me".to_owned()), true)) })
    }
}

fn sql(query: String) -> Value {
    json!({ "sql": query })
}

fn steps() -> Vec<Value> {
    let mut steps = vec![json!({ "clock": "2026-09-06T20:30:00.000Z" })];
    for (number, id, title) in [(1, ONE, "Uno"), (2, TWO, "Dos")] {
        let data = json!({ "jira_project_key": "OPS", "jira_synced_at": "2026-09-06T19:00:00.000Z", "jira_site_url": "https://site.example" });
        steps.push(sql(format!("INSERT INTO entities(id,kind,title,data,created_at,updated_at) VALUES('{id}','project','{title}','{data}','2026-09-01T00:00:00.000Z','2026-09-01T00:00:00.000Z')")));
        steps.push(sql(format!("INSERT INTO schedules(id,scope,project_id,template,template_version,kind,title,recurrence,delivery,misfire,grace_minutes,target_key,state,created_by_kind) VALUES('s{number}','project','{id}','project_status',1,'notice','T','{{}}','[]','skip',0,'k{number}','active','human')")));
        steps.push(sql(format!("INSERT INTO tasks(id,project_id,kind,title,status,external_key,external_site,issue_type,assignee,assignee_account_id,created_by,updated_by,created_at,updated_at) VALUES('t{number}','{id}','jira','Tarea {title}','in_progress','OPS-{number}','https://site.example','Task','Ana','me','t','t','2026-08-01T00:00:00.000Z','2026-09-06T14:00:00.000Z')")));
        steps.push(sql(format!("INSERT INTO task_events(task_id,action,actor,created_at) VALUES('t{number}','moved','t','2026-09-06T14:00:00.000Z')")));
        steps.push(sql(format!("INSERT INTO agent_notes(id,agent_id,agent_label,project_id,task_id,text,state,created_at,updated_at) VALUES('n{number}','a','A','{id}','t{number}','avance de {title}','done','2026-09-06T15:00:00.000Z','2026-09-06T15:00:00.000Z')")));
    }
    let activated = json!([
        { "ref": ONE, "summary": "Uno", "at": "2026-09-01T00:00:00.000Z", "project_id": ONE },
        { "ref": TWO, "summary": "Dos", "at": "2026-09-01T00:00:00.000Z" }
    ]);
    let push = |id: &str, branch: &str| {
        json!({ "ref": branch, "summary": format!("Push de {branch}"), "at": "2026-09-06T16:00:00.000Z", "project_id": id, "kind": "git_push",
            "effect": { "type": "git_push", "repo_id": "r", "branch": branch, "sha": "abc" } })
    };
    let pushes = json!([push(ONE, "uno"), push(TWO, "dos")]);
    let estimate = json!({ "estimates": [{ "task_id": "t1", "seconds": 3600, "basis": "Por las notas", "confidence": "high", "assumptions": ["Sin reuniones"], "changes_if": "Aparece otra tarea", "adjusted_by_corrections": false, "transition": { "to_category": "done", "basis": "Terminada" } }] });
    let compare = |project: &str, activated: &Value, pushes: &Value, asked: Value| json!({ "compare": project, "input": asked, "script": { "activated": activated, "pushes": pushes } });
    steps.push(compare(ONE, &activated, &pushes, json!({})));
    steps.push(compare(
        TWO,
        &activated,
        &pushes,
        json!({ "current": estimate }),
    ));
    steps.push(compare(
        ONE,
        &activated,
        &pushes,
        json!({ "current": estimate, "delivery": ["slack_self"] }),
    ));
    steps.push(sql("INSERT INTO schedules(id,scope,template,template_version,kind,title,recurrence,delivery,misfire,grace_minutes,target_key,state,created_by_kind) VALUES('c1','owner','daily_close',1,'notice','T','{}','[\"gmail_self\",\"hub_inbox\"]','skip',0,'kc','active','human')".into()));
    steps.push(compare(
        ONE,
        &activated,
        &pushes,
        json!({ "proposed": estimate }),
    ));
    steps.push(compare(
        ONE,
        &activated,
        &pushes,
        json!({ "proposed": estimate, "delivery": [] }),
    ));
    steps.push(compare(ONE, &json!([]), &pushes, json!({})));
    steps.push(compare(ONE, &activated, &Value::Null, json!({})));
    steps.push(compare(ONE, &Value::Null, &pushes, json!({})));
    steps
}

fn comparison(input: &Value) -> Comparison {
    Comparison {
        current: input.get("current").cloned(),
        proposed: input.get("proposed").cloned(),
        delivery: input["delivery"].as_array().map(|targets| {
            let target = |t: &Value| t.as_str().unwrap().to_owned();
            targets.iter().map(target).collect()
        }),
    }
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let sources = CloseSources {
        store: Store::new(context),
        zone: Arc::new(|| ZONE.to_owned()),
        automation: Some(world.clone()),
        jira: Some(world.clone()),
    };
    let mut answers = Vec::new();
    for step in steps {
        *world.script.lock().unwrap() = step["script"].clone();
        let answer = if let Some(time) = step["clock"].as_str() {
            world.now.store(parse_date(time).unwrap(), Ordering::SeqCst);
            Ok(JsValue::Null)
        } else if let Some(query) = step["sql"].as_str() {
            let query = query.to_owned();
            write(&db, move |sql| Ok(sql.query(&query, &[]).map(drop)?))
                .await
                .map(|()| JsValue::Null)
        } else {
            let project = step["compare"].as_str().unwrap();
            compare_close(&sources, project, comparison(&step["input"])).await
        };
        answers.push(match answer {
            Ok(answer) => stringify(&answer),
            Err(Error::Refused(error)) => stringify(&JsValue::from(&json!(error.status))),
            Err(error) => panic!("{error}"),
        });
    }
    db.close();
    answers
}

#[tokio::test(flavor = "multi_thread")]
async fn comparisons_of_the_close_match() {
    let folder = std::env::temp_dir().join(format!("hub-shadow-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let steps = steps();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(&steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-close-shadow-reference.mjs"))
        .arg(&theirs)
        .arg(&file)
        .env("REPOSITORY", repository())
        .env("TZ", ZONE)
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
        .map(|text| stringify(&parse(text).unwrap()))
        .collect();
    let ours = ours(&mine, &steps).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(ours, expected, "line {at}: {}", steps[at]);
    }
    assert_eq!(ours.len(), expected.len());
}
