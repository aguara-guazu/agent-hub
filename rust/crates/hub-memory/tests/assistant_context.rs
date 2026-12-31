//! What the assistants take from the memory and may send to a model, against 1.0.3. Needs `node`
//! and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;

use common::{context, reference, repository};
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, stringify};
use hub_memory::ai::QueryVectors;
use hub_memory::assistants::attention::Exclude;
use hub_memory::assistants::context::retrieve;
use hub_memory::sql::write;
use hub_memory::store::Store;
use serde_json::{Value, json};

struct Quiet;

impl hub_memory::Switches for Quiet {
    fn enabled(&self, _: ModuleId) -> bool {
        true
    }
    fn collaboration(&self) -> bool {
        true
    }
}

impl hub_memory::Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

const PROJECT: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";
const AT: &str = "2026-09-06T15:00:00.000Z";

fn sql(query: String) -> Value {
    json!({ "sql": query })
}

fn entity(id: &str, kind: &str, title: &str, data: &Value, at: &str) -> Value {
    sql(format!(
        "INSERT INTO entities(id,kind,title,data,created_at,updated_at) VALUES('{id}','{kind}','{title}','{data}','{at}','{at}')"
    ))
}

fn link(from: &str, to: &str, kind: &str, data: &Value) -> Value {
    sql(format!(
        "INSERT INTO links(id,from_id,to_id,type,data) VALUES('{from}-{to}-{kind}','{from}','{to}','{kind}','{data}')"
    ))
}

/// A source of one fragment, in the project.
fn document(id: &str, kind: &str, provider: &str, data: &Value, text: &str) -> Vec<Value> {
    let mut steps = vec![entity(id, kind, &format!("Fuente {id}"), data, AT)];
    steps.push(sql(format!(
        "INSERT INTO sources(id,entity_id,provider,account,external_id) VALUES('s-{id}','{id}','{provider}','a','{id}')"
    )));
    steps.push(sql(format!(
        "INSERT INTO versions(id,source_id,content_hash,original_path,created_at) VALUES('v-{id}','s-{id}','h','p','{AT}')"
    )));
    steps.push(sql(format!(
        "UPDATE sources SET current_version_id='v-{id}' WHERE id='s-{id}'"
    )));
    steps.push(sql(format!(
        "INSERT INTO fragments(id,version_id,ordinal,text) VALUES('f-{id}','v-{id}',0,'{text}')"
    )));
    steps.push(sql(format!(
        "INSERT INTO fragment_projects VALUES('f-{id}','{PROJECT}')"
    )));
    steps
}

fn record(id: &str, data: Value, at: &str, proposed: u8) -> [Value; 2] {
    [
        entity(id, "fact", &format!("Dato {id}"), &data, at),
        link(id, PROJECT, "project", &json!({ "proposed": proposed })),
    ]
}

fn task(id: &str, kind: &str, key: &str, source: &str, at: &str) -> Value {
    sql(format!(
        "INSERT INTO tasks(id,project_id,kind,title,status,external_key,source_entity_id,created_by,updated_by,updated_at,due_at) VALUES('{id}','{PROJECT}','{kind}','Despliegue {id}','todo',{key},{source},'u','u','{at}',NULL)"
    ))
}

fn ask(text: &str, exclude: Value) -> Value {
    json!({ "project": PROJECT, "text": text, "exclude": exclude })
}

fn steps() -> Vec<Value> {
    let mut steps = vec![
        entity(PROJECT, "project", "Uno", &json!({}), AT),
        entity(OTHER, "project", "Dos", &json!({ "remote_processing": false }), AT),
        sql("INSERT INTO connectors(id,provider,name,config) VALUES('c1','drive','d','{\"remote_processing\":false}')".to_owned()),
    ];
    let plain = json!({});
    let long = format!("despliegue {}", "a😀".repeat(900));
    steps.extend(document("large", "document", "drive", &plain, &long));
    steps.extend(document(
        "slack",
        "message",
        "slack",
        &json!({ "channel": "C11", "thread_ts": "1.1", "occurred_at": AT }),
        "despliegue del hilo",
    ));
    steps.extend(document(
        "issue",
        "issue",
        "drive",
        &json!({ "key": "ABC-1", "remote_processing": false }),
        "despliegue ABC-1",
    ));
    steps.extend(document(
        "jira",
        "document",
        "jira",
        &plain,
        "despliegue en jira",
    ));
    for (id, data) in [
        ("pending", json!({ "review_state": "pending" })),
        ("stale", json!({ "stale": true })),
        ("archived", json!({ "memory_state": "archived" })),
        ("private", json!({ "remote_processing": false })),
    ] {
        steps.extend(document(
            id,
            "document",
            "drive",
            &data,
            &format!("despliegue {id}"),
        ));
    }
    for id in ["connector", "shared", "derived"] {
        steps.extend(document(
            id,
            "document",
            "drive",
            &plain,
            &format!("despliegue {id}"),
        ));
    }
    steps.push(sql(
        "UPDATE sources SET connector_id='c1' WHERE id='s-connector'".to_owned(),
    ));
    steps.push(link("shared", OTHER, "project", &plain));
    steps.push(link("derived", "private", "derived_from", &plain));

    steps.extend(record(
        "r-plain",
        json!({ "text": "despliegue acordado" }),
        "2026-09-06T10:00:00.000Z",
        0,
    ));
    steps.extend(record(
        "r-empty",
        json!({ "text": "", "note": 1 }),
        "2026-09-06T09:00:00.000Z",
        0,
    ));
    steps.extend(record(
        "r-proposed",
        json!({ "text": "despliegue propuesto" }),
        AT,
        1,
    ));
    steps.extend(record(
        "r-jira",
        json!({ "text": "despliegue de jira" }),
        AT,
        0,
    ));
    steps.push(link("r-jira", "jira", "derived_from", &plain));
    steps.extend(record(
        "r-thread",
        json!({ "text": "despliegue del hilo" }),
        AT,
        0,
    ));
    steps.push(link("r-thread", "slack", "derived_from", &plain));
    steps.extend(record(
        "r-private",
        json!({ "text": "despliegue reservado" }),
        AT,
        0,
    ));
    steps.push(link("r-private", "private", "derived_from", &plain));
    steps.push(sql(
        "UPDATE entities SET title='despliegue vacío' WHERE id='r-empty'".to_owned(),
    ));

    steps.push(task(
        "t-jira",
        "jira",
        "'ABC-1'",
        "NULL",
        "2026-09-06T12:00:00.000Z",
    ));
    steps.push(link("issue", PROJECT, "project", &plain));
    steps.push(task(
        "t-pending",
        "pending",
        "NULL",
        "'connector'",
        "2026-09-06T11:00:00.000Z",
    ));
    steps.push(task(
        "t-plain",
        "pending",
        "NULL",
        "NULL",
        "2026-09-06T10:00:00.000Z",
    ));
    steps.push(sql(
        "UPDATE tasks SET due_at='2026-09-10T00:00:00.000Z' WHERE id='t-plain'".to_owned(),
    ));

    for (id, key, state) in [
        ("case-1", "pr:1", "open"),
        ("case-2", "pr:2", "open"),
        ("case-3", "pr:3", "closed"),
    ] {
        let source = json!({ "text": "despliegue en revisión", "at": AT, "url": "https://example.test/pr", "sha": "abc" });
        steps.push(sql(format!(
            "INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,fingerprint,notify_after,updated_at) VALUES('{id}','{PROJECT}','{key}','pr','PR {id}',5,'Falta revisar','{state}','{source}','f','{AT}','{AT}')"
        )));
    }

    let question = "¿Cuándo sale el despliegue de ABC-1?";
    steps.push(ask(question, json!({})));
    steps.push(ask(question, json!({ "jira": true })));
    steps.push(ask(
        question,
        json!({ "channel": "C11", "root": "1.1", "key": "pr:1" }),
    ));
    steps.push(ask("para sobre como", json!({})));
    steps.push(ask("nada que ver zzz", json!({})));
    steps.push(json!({ "project": "33333333-3333-4333-8333-333333333333", "text": question, "exclude": {} }));
    for number in 0..14 {
        steps.extend(document(
            &format!("many{number:02}"),
            "document",
            "drive",
            &plain,
            "despliegue repetido",
        ));
    }
    steps.push(ask(question, json!({})));
    steps
}

/// What keeps a source from a remote model written as text, what belongs to another project or
/// thread, and more of each kind than an answer takes.
fn edge_steps() -> Vec<Value> {
    let private = json!({ "remote_processing": "false" });
    let plain = json!({});
    let mut steps = vec![
        entity(PROJECT, "project", "Uno", &plain, AT),
        entity(OTHER, "project", "Dos", &private, AT),
        sql(r#"INSERT INTO connectors(id,provider,name,config) VALUES('c2','drive','d','{"remote_processing":"false"}')"#.to_owned()),
    ];
    for (id, data) in [
        ("own", private.clone()),
        ("stale", json!({ "stale": "true" })),
        ("conn", plain.clone()),
        ("linked", plain.clone()),
        ("placed", plain.clone()),
        ("derived", plain.clone()),
        ("elsewhere", plain.clone()),
        ("origin", private.clone()),
    ] {
        steps.extend(document(
            id,
            "document",
            "drive",
            &data,
            &format!("despliegue {id}"),
        ));
    }
    steps.extend([
        sql("UPDATE sources SET connector_id='c2' WHERE id='s-conn'".to_owned()),
        link("linked", OTHER, "project", &plain),
        sql(format!(
            "INSERT INTO fragment_projects VALUES('f-placed','{OTHER}')"
        )),
        link("derived", "origin", "derived_from", &plain),
        sql(format!(
            "UPDATE fragment_projects SET project_id='{OTHER}' WHERE fragment_id='f-elsewhere'"
        )),
    ]);
    for (id, thread) in [("here", "1.1"), ("there", "2.2")] {
        let data = json!({ "channel": "C11", "thread_ts": thread, "occurred_at": AT });
        steps.extend(document(
            id,
            "message",
            "slack",
            &data,
            &format!("despliegue {id}"),
        ));
        steps.extend(record(
            &format!("r-{id}"),
            json!({ "text": format!("despliegue de {id}") }),
            AT,
            0,
        ));
        steps.push(link(&format!("r-{id}"), id, "derived_from", &plain));
    }
    steps.extend(record(
        "r-own",
        json!({ "text": "despliegue propio", "remote_processing": "false" }),
        AT,
        0,
    ));
    steps.extend(record(
        "r-stale",
        json!({ "text": "despliegue viejo", "stale": "true" }),
        AT,
        0,
    ));
    steps.extend(record(
        "r-origin",
        json!({ "text": "despliegue heredado" }),
        AT,
        0,
    ));
    steps.push(link("r-origin", "origin", "derived_from", &plain));
    for hour in 10..20 {
        let at = format!("2026-09-05T{hour}:00:00.000Z");
        steps.extend(record(
            &format!("n{hour}"),
            json!({ "text": "despliegue numerado" }),
            &at,
            0,
        ));
    }
    for hour in 10..16 {
        let at = format!("2026-09-05T{hour}:00:00.000Z");
        let source = json!({ "text": "despliegue en revisión", "at": at, "url": "https://example.test/pr", "sha": "abc" });
        steps.push(sql(format!(
            "INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,fingerprint,notify_after,updated_at) VALUES('c{hour}','{PROJECT}','pr:{hour}','pr','PR {hour}',5,'Falta revisar','open','{source}','f','{AT}','{AT}')"
        )));
    }
    steps.push(link("own", PROJECT, "project", &plain));
    for (id, source, at) in [
        ("t-own", "'own'", "09"),
        ("t-conn", "'conn'", "08"),
        ("t-linked", "'linked'", "07"),
        ("t-clean", "'here'", "06"),
    ] {
        steps.push(task(
            id,
            "pending",
            "NULL",
            source,
            &format!("2026-09-06T{at}:00:00.000Z"),
        ));
    }
    for hour in 1..6 {
        let at = format!("2026-09-06T0{hour}:00:00.000Z");
        steps.push(task(&format!("t{hour}"), "pending", "NULL", "NULL", &at));
    }
    steps.extend(document(
        "filler",
        "document",
        "drive",
        &plain,
        "para sobre como",
    ));
    // An issue with the key of a task that belongs to another project only.
    steps.push(entity(
        "foreign",
        "issue",
        "Ajeno",
        &json!({ "key": "ZZ-9", "remote_processing": false }),
        AT,
    ));
    steps.push(link("foreign", OTHER, "project", &plain));
    steps.push(task(
        "t-key",
        "jira",
        "'ZZ-9'",
        "NULL",
        "2026-09-06T10:00:00.000Z",
    ));
    let question = "¿Cuándo sale el despliegue?";
    steps.push(ask("para sobre como", json!({})));
    steps.push(ask(question, json!({})));
    steps.push(ask(question, json!({ "channel": "C11", "root": "1.1" })));
    steps
}

async fn ours(folder: &std::path::Path, steps: &[Value]) -> Vec<String> {
    let store = Store::new(context(folder, Arc::new(Quiet), Arc::new(Quiet)));
    let queries = QueryVectors::new(Arc::new(common::Nobody));
    let mut lines = Vec::new();
    for step in steps {
        if let Some(query) = step["sql"].as_str() {
            let query = query.to_owned();
            write(&store.context.db, move |sql| {
                Ok(sql.query(&query, &[]).map(drop)?)
            })
            .await
            .unwrap();
            continue;
        }
        let asked = &step["exclude"];
        let part = |name: &str| asked[name].as_str().map(str::to_owned);
        let exclude = Exclude {
            channel: part("channel"),
            root: part("root"),
            key: part("key"),
            jira: asked["jira"] == true,
        };
        let project = step["project"].as_str().unwrap();
        let text = step["text"].as_str().unwrap();
        let answer = match retrieve(&store, &queries, project, text, exclude).await {
            Ok(found) => JsValue::Array(found),
            Err(error) => JsValue::from(&json!({ "error": error.to_string() })),
        };
        lines.push(stringify(&answer));
    }
    lines
}

/// The answers of both sides to the same steps, which have to be the same.
async fn compare(steps: &[Value]) -> Vec<String> {
    let folder = std::env::temp_dir().join(format!("hub-context-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(steps).unwrap()).unwrap();
    let output = reference("assistant-context-reference.mjs", &[&theirs, &file]);
    let expected = String::from_utf8(output).unwrap();
    let ours = ours(&mine, steps).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(expected.lines()).enumerate() {
        assert_eq!(ours, expected, "question {at}");
    }
    assert_eq!(ours.len(), expected.lines().count());
    ours
}

#[tokio::test(flavor = "multi_thread")]
async fn evidence_of_a_question_matches() {
    assert!(repository().exists());
    let ours = compare(&steps()).await;
    assert!(ours[0].contains("pr/case-1") && ours[0].contains("task/t-jira"));
}

#[tokio::test(flavor = "multi_thread")]
async fn evidence_at_its_edges_matches() {
    compare(&edge_steps()).await;
}
