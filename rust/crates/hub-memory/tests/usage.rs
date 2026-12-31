//! Quotas and consumption against 1.0.3, told at random. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::path::Path;
use std::process::Command;

use hub_js::{JsValue, stringify};
use hub_memory::Error;
use hub_memory::agents::allowance::{Allowance, Transition};
use hub_memory::agents::consumption::{Cursor, Used, ingest, links, prune};
use hub_memory::agents::spending::{Bar, Group, Line, Range, Scope};
use hub_memory::agents::spending::{detail, facts, filled, series, summary, team_of};
use hub_memory::data::{Data, js, object};
use hub_memory::sql::write;
use hub_store::{Database, DatabaseOptions, Transaction};
use serde_json::{Value, json};

fn scope(step: &Value) -> Scope {
    let given = &step[2];
    let sessions = given["sessionIds"].as_array();
    let id = |id: &Value| id.as_str().unwrap().to_owned();
    Scope {
        range: Range::named(given["range"].as_str()),
        now: step[1].as_i64().unwrap(),
        sessions: sessions.map(|sessions| sessions.iter().map(id).collect()),
        project: given["projectId"].as_str().map(str::to_owned),
    }
}

fn answer(sql: &Transaction<'_>, step: &Value) -> Result<JsValue, Error> {
    let text = |at: usize| step[at].as_str();
    let quotas = || Allowance {
        sql,
        now: step[1].as_i64().unwrap(),
    };
    Ok(match step[0].as_str().unwrap() {
        "bind" => quotas().bind(&step[2])?,
        "observe" => {
            let done = quotas().ingest(&step[2], &step[3])?;
            let restores = done.transitions.iter().map(Transition::restores);
            let restores: Vec<bool> = restores.collect();
            let mut told = Data::new(Some(&done.told()));
            told.set("restores", restores);
            told.into_value()
        }
        "program" => {
            let mut told = Data::default();
            let found = quotas().of_program(text(2).unwrap(), text(3))?;
            found.add_to(&mut told);
            told.into_value()
        }
        "stopped" => {
            let at = step[4].as_i64().unwrap();
            let found = quotas().stopped_at(text(2).unwrap(), text(3).unwrap(), at, 120_000)?;
            js(found)
        }
        "used" => {
            let events: Vec<Used> = serde_json::from_value(step[2].clone()).unwrap();
            let cursor: Option<Cursor> = serde_json::from_value(step[3].clone()).unwrap();
            let inserted = ingest(sql, text(1).unwrap(), &events, cursor.as_ref())?;
            object([("inserted", JsValue::Number(inserted))])
        }
        "links" => links(sql, text(1).unwrap())?,
        "prune" => {
            prune(sql, step[1].as_i64().unwrap())?;
            JsValue::Null
        }
        "team" => js(team_of(sql, text(1).unwrap())?.map(|mut team| {
            team.sort();
            team
        })),
        "summary" => {
            let group = match text(3) {
                Some("cli") => Group::Cli,
                Some("origin") => Group::Origin,
                _ => Group::Agent,
            };
            let lines = summary(sql, &scope(step), group)?;
            JsValue::Array(lines.iter().map(Line::told).collect())
        }
        "series" => {
            let (scope, offset) = (scope(step), step[4].as_i64().unwrap());
            let bars = series(sql, &scope, text(3), offset)?;
            let chart = |unit: &str, amount: fn(&Bar) -> (i64, Option<f64>)| {
                let own = bars.iter().filter(|bar| bar.unit == unit);
                filled(&scope, &own.map(amount).collect::<Vec<_>>(), offset)
            };
            object([
                ("tokens", chart("tokens", Bar::amount)),
                ("credits", chart("credits", Bar::amount)),
                ("cost", chart("tokens", Bar::price)),
                ("bars", JsValue::Array(bars.iter().map(Bar::told).collect())),
            ])
        }
        "detail" => {
            let (now, id) = (step[1].as_i64().unwrap(), text(2).unwrap());
            let range = Range::named(text(3));
            let mut told = detail(sql, id, range, now)?.told();
            facts(sql, id, range, now, &mut told)?;
            told.into_value()
        }
        other => panic!("{other}"),
    })
}

/// 1.0.3 says the same of each window.
fn once(told: &str) -> Value {
    let mut parts: Vec<&str> = told.split("; ").collect();
    parts.dedup();
    parts.join("; ").into()
}

/// The order of the keys only counts within what is kept.
fn sorted(value: &Value) -> String {
    stringify(&JsValue::from(&match value {
        Value::Object(map) if map.contains_key("bars") => {
            json!([map["bars"], map["tokens"], map["credits"], map["cost"]])
        }
        Value::Object(map) if map.contains_key("refused") => {
            let refused = &map["refused"];
            json!([refused[0], once(refused[1].as_str().unwrap())])
        }
        other => other.clone(),
    }))
}

async fn compare(seed: u32, steps: u32) {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let name = format!("hub-memory-usage-{}-{seed}", std::process::id());
    let directory = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&directory).unwrap();
    let output = Command::new("node")
        .arg(manifest.join("tests/fixtures/usage-reference.mjs"))
        .arg(&directory)
        .args([seed.to_string(), steps.to_string()])
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let recorded: Vec<(Value, Value)> = serde_json::from_slice(&output.stdout).unwrap();
    let file = directory.join("ours.sqlite");
    let db = Database::open(&file, DatabaseOptions::default()).unwrap();
    for (number, (step, expected)) in recorded.into_iter().enumerate() {
        let asked = step.clone();
        let ours = match write(&db, move |sql| answer(sql, &asked)).await {
            Ok(value) => value.to_serde(),
            Err(error) => {
                let error = hub_contracts::ContractError::from(error);
                json!({ "refused": [error.status, error.message] })
            }
        };
        assert_eq!(
            sorted(&ours),
            sorted(&expected),
            "seed {seed}, step {number}: {step}"
        );
    }
    db.close();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn quotas_and_consumption_match_1_0_3() {
    let number = |name: &str, usual: u32| {
        let given = std::env::var(name).ok();
        given.map_or(usual, |given| given.parse().unwrap())
    };
    let first = number("USAGE_SEED", 1);
    for seed in first..first + number("USAGE_SEEDS", 3) {
        compare(seed, number("USAGE_STEPS", 600)).await;
    }
}
