//! What an archived project hides, against 1.0.3 on the same database. Needs `node` and the
//! compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::Path;
use std::process::Command;

use hub_js::{JsValue, stringify};
use hub_memory::projects::archive::read_scope;
use hub_memory::projects::entities::check_targets;
use hub_memory::sql::read;
use hub_memory::{Call, Caller, Cancel, Error, Scope};
use hub_store::{Database, DatabaseOptions};
use serde_json::{Value, json};

fn refusal(error: Error) -> Value {
    let error = hub_contracts::ContractError::from(error);
    json!([error.status, error.message])
}

async fn ids(db: &Database, sql: String) -> Vec<String> {
    let rows = db.query(sql, vec![]).await.unwrap();
    let id = |row: &hub_store::Row| row.text("id").unwrap().to_owned();
    rows.iter().map(id).collect()
}

async fn seen(db: &Database, scope: &Scope) -> Value {
    let of = |table: &str, condition: String| {
        format!("SELECT id FROM {table} t WHERE {condition} ORDER BY id")
    };
    let projects = format!("t.kind='project' AND {}", scope.project("t.id"));
    json!({
        "entities": ids(db, of("entities", scope.entity("t.id"))).await,
        "projects": ids(db, of("entities", projects)).await,
        "fragments": ids(db, of("fragments", scope.fragment("t.id"))).await,
        "partial": ids(db, of("versions", scope.hides_part_of("t.id"))).await,
    })
}

#[tokio::test]
async fn reads_and_writes_on_archived_projects_match_1_0_3() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let directory = std::env::temp_dir().join(format!("hub-memory-archive-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let output = Command::new("node")
        .arg(manifest.join("tests/fixtures/archive-reference.mjs"))
        .arg(&directory)
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let recorded: Value = serde_json::from_slice(&output.stdout).unwrap();
    let file = directory.join("memory-v1.sqlite");
    let db = Database::open(&file, DatabaseOptions::default()).unwrap();

    let reads = recorded["reads"].as_array().unwrap();
    assert!(reads.len() > 1000);
    for case in reads {
        let actor = if case[2] == true { "user" } else { "mcp" };
        let call = Call {
            operation: case[0].as_str().unwrap().to_owned(),
            raw: Some(JsValue::from(&case[1])),
            input: Value::Null,
            caller: Caller {
                actor: actor.to_owned(),
                agent: None,
            },
            scope: Scope::default(),
            cancel: Cancel::never(),
        };
        let answer = match read(&db, move |sql| read_scope(sql, call)).await {
            Ok(call) => json!({
                "args": call.raw.unwrap().to_serde(),
                "seen": seen(&db, &call.scope).await,
            }),
            Err(error) => refusal(error),
        };
        // As text: the order of the arguments counts too.
        let expected = stringify(&JsValue::from(&case[3]));
        assert_eq!(stringify(&JsValue::from(&answer)), expected, "{case}");
    }
    for case in recorded["writes"].as_array().unwrap() {
        let raw = JsValue::from(&case[0]);
        let answer = match read(&db, move |sql| check_targets(sql, Some(&raw))).await {
            Ok(()) => "writable".into(),
            Err(error) => refusal(error),
        };
        assert_eq!(answer, case[1], "{case}");
    }
    db.close();
    std::fs::remove_dir_all(directory).unwrap();
}
