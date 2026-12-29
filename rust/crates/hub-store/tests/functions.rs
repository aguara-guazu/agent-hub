//! SQL functions against results recorded from the `node:sqlite` engine of 1.0.1.
//!
//! `HUB_STORE_CASES` points to a directory with a larger `cases.json` and `expected.json`.

#![allow(clippy::unwrap_used, clippy::panic)]

use hub_store::{Cell, Engine, Param, Role};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Inputs `new Date` accepts through its legacy parser and `ts()` rejects.
const LEGACY_DATES: [&str; 3] = ["2026-1-2", "January 2, 2026", " 2026-01-02"];

fn param(value: &Value) -> Param {
    match value {
        Value::Null => Param::Null,
        Value::Bool(b) => Param::Bool(*b),
        Value::Number(n) => Param::Number(n.to_string().parse().unwrap()),
        Value::String(s) => Param::Text(s.clone()),
        Value::Object(o) if o.contains_key("b") => {
            Param::Blob(hex::decode(o["b"].as_str().unwrap()).unwrap())
        }
        Value::Object(o) if o.contains_key("v") => Param::Vector(
            o["v"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_f64().unwrap() as f32)
                .collect(),
        ),
        other => panic!("unexpected parameter {other}"),
    }
}

fn encode(cell: &Cell) -> Value {
    match cell {
        Cell::Null => Value::Null,
        Cell::Number(x) if x.is_finite() => {
            serde_json::from_str(&hub_js::format_number(*x)).unwrap()
        }
        Cell::Text(text) => json!(text),
        Cell::Blob(bytes) => json!({ "b": hex::encode(bytes) }),
        other => panic!("unexpected cell {other:?}"),
    }
}

fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            x.to_string().parse::<f64>() == y.to_string().parse::<f64>()
        }
        _ => a == b,
    }
}

#[allow(clippy::print_stdout)]
fn run(directory: &Path) {
    let read = |name: &str| -> Vec<Value> {
        serde_json::from_slice(&std::fs::read(directory.join(name)).unwrap()).unwrap()
    };
    let (cases, expected) = (read("cases.json"), read("expected.json"));
    assert_eq!(cases.len(), expected.len());
    let engine = Engine::open(Path::new(":memory:"), Role::Probe, Duration::from_secs(1)).unwrap();
    let mut different = Vec::new();
    for (case, want) in cases.iter().zip(&expected) {
        let name = case["fn"].as_str().unwrap();
        // Values that change between runs are covered by their own test.
        if matches!(name, "now" | "clock_timestamp" | "gen_random_uuid") {
            continue;
        }
        if name == "ts"
            && case["params"][0]
                .as_str()
                .is_some_and(|s| LEGACY_DATES.contains(&s))
        {
            continue;
        }
        let params: Vec<Param> = case["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(param)
            .collect();
        let got = engine.query(case["sql"].as_str().unwrap(), &params);
        let equal = match (&got, want.get("ok").and_then(Value::as_array)) {
            (Ok(rows), Some(cells)) => {
                rows[0].cells().len() == cells.len()
                    && rows[0]
                        .cells()
                        .iter()
                        .zip(cells)
                        .all(|(cell, value)| same(&encode(cell), value))
            }
            (Err(_), None) => true,
            _ => false,
        };
        if !equal {
            different.push(format!("{name} {case} want {want} got {got:?}"));
        }
    }
    println!(
        "{}: {} cases, {} different",
        directory.display(),
        cases.len(),
        different.len()
    );
    for line in different.iter().take(12) {
        println!("{}", line.chars().take(400).collect::<String>());
    }
    assert!(different.is_empty(), "{} cases differ", different.len());
}

#[test]
fn recorded_cases() {
    let external = std::env::var_os("HUB_STORE_CASES").map(PathBuf::from);
    let directory = external
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/functions"));
    run(&directory);
}

fn memory() -> Engine {
    Engine::open(Path::new(":memory:"), Role::Probe, Duration::from_secs(1)).unwrap()
}

/// Every pattern the product passes to `regexp_i`; a new one is added here with its results.
#[test]
fn product_regular_expressions() {
    const PEOPLE: &str = "(soy |me llamo|mi nombre|habla |speaking|this is )";
    const KICKOFF: &str =
        "(assess?ment|discovery|venta|sales|kick.?off|relevamiento|descubrimiento)";
    let engine = memory();
    let cases = [
        (PEOPLE, "Hola, SOY Ana", true),
        (PEOPLE, "Me Llamo Ñandú", true),
        (PEOPLE, "Mi nombre es X", true),
        (PEOPLE, "habla Y", true),
        (PEOPLE, "Speaking", true),
        (PEOPLE, "THIS IS Z", true),
        (PEOPLE, "somos un equipo", false),
        (KICKOFF, "Assessment inicial", true),
        (KICKOFF, "Assesment", true),
        (KICKOFF, "Asesment", false),
        (KICKOFF, "KICK-OFF", true),
        (KICKOFF, "Kickoff", true),
        (KICKOFF, "Descubrimiento técnico", true),
        (KICKOFF, "Relevamiento", true),
        (KICKOFF, "Daily", false),
    ];
    for (pattern, text, expected) in cases {
        let rows = engine
            .query(
                "SELECT regexp_i($1,$2) AS \"found:bool\"",
                &[text.into(), pattern.into()],
            )
            .unwrap();
        assert_eq!(rows[0].flag("found"), Some(expected), "{pattern} {text}");
    }
}

#[test]
fn integers_beyond_the_safe_range_are_rejected() {
    let engine = memory();
    for sql in [
        "SELECT lower(9007199254740993)",
        "SELECT md5(9007199254740993)",
        "SELECT ilike(9007199254740993,'%')",
        "SELECT regexp_i(9007199254740993,'1')",
        "SELECT jsonb_merge(9007199254740993,'{}')",
        "SELECT jsonb_contains('[1]',9007199254740993)",
        "SELECT memory_entity_text(9007199254740993,'{}')",
        "SELECT memory_entity_text('t',9007199254740993)",
        "SELECT ts(9007199254740993)",
        "SELECT vec_distance(X'003C',9007199254740993)",
        "SELECT 9007199254740993 AS n",
    ] {
        let error = engine.query(sql, &[]).unwrap_err().to_string();
        assert!(error.contains("too large"), "{sql}: {error}");
    }
}

#[test]
fn volatile_functions() {
    let engine = memory();
    let rows = engine
        .query(
            "SELECT now() AS a, clock_timestamp() AS b, gen_random_uuid() AS c",
            &[],
        )
        .unwrap();
    for name in ["a", "b"] {
        let text = rows[0].text(name).unwrap();
        assert_eq!(
            hub_js::parse_date(text)
                .and_then(hub_js::iso_string)
                .as_deref(),
            Some(text)
        );
    }
    assert_eq!(
        rows[0]
            .text("c")
            .unwrap()
            .split('-')
            .map(str::len)
            .collect::<Vec<_>>(),
        [8, 4, 4, 4, 12]
    );
}

#[test]
fn row_conversion_rules() {
    let engine = memory();
    engine
        .exec("CREATE TABLE t(rid INTEGER PRIMARY KEY, data JSON, ok BOOLEAN, n INTEGER)")
        .unwrap();
    let deep = format!("{}{}", "[".repeat(1001), "]".repeat(1001));
    engine
        .many(
            "INSERT INTO t(data,ok,n) VALUES($1,$2,$3)",
            &[
                vec![r#"{"a":1}"#.into(), true.into(), 2.into()],
                vec![deep.into(), Param::Null, Param::Null],
            ],
        )
        .unwrap();
    let rows = engine
        .query(
            "SELECT rid,*,n AS \"seen:bool\",'[1]' AS \"list:json\" FROM t ORDER BY rid",
            &[],
        )
        .unwrap();
    assert_eq!(rows[0].names(), ["data", "ok", "n", "seen", "list"]);
    assert_eq!(rows[0].flag("ok"), Some(true));
    assert_eq!(rows[0].flag("seen"), Some(true));
    assert!(rows[0].json("data").unwrap().is_some());
    assert!(rows[1].json("data").is_err());
    assert_eq!(rows[1].get("ok"), Some(&Cell::Null));
    assert!(rows[1].json("list").unwrap().is_some());
    assert!(engine.query("SELECT \"not a string\"", &[]).is_err());
}

/// The nesting limit of the SQLite JSON functions matches [`hub_js::MAX_DEPTH`].
#[test]
fn sqlite_json_nesting_limit() {
    let engine = memory();
    let valid = |depth: usize| {
        let text = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let rows = engine
            .query(
                "SELECT json_valid($1) AS v, sqlite_version() AS s",
                &[text.into()],
            )
            .unwrap();
        (rows[0].number("v"), rows[0].text("s").unwrap().to_owned())
    };
    assert_eq!(valid(hub_js::MAX_DEPTH), (Some(1.0), "3.54.0".into()));
    assert_eq!(valid(hub_js::MAX_DEPTH + 1).0, Some(0.0));
}
