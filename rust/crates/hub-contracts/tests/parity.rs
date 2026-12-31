//! Differential tests against the TypeScript reference. `tests/fixtures/generate.mjs` records its answers.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use flate2::read::GzDecoder;
use hub_contracts::schema::{Failure, Schema, array, boolean, literal, object, string, union};
use hub_contracts::{
    assistants, core, memory, modules, order, run_profiles, skill_files, timezone, usage,
};
use hub_js::{JsValue, stringify};
use serde_json::{Map, Value, json};
use std::io::Read;
use std::sync::LazyLock;

const SCHEMAS: &[u8] = include_bytes!("fixtures/schemas.json.gz");
const FUNCTIONS: &str = include_str!("fixtures/functions.json");
const MODULES: &str = include_str!("fixtures/modules.json");
const ZONES: &str = include_str!("fixtures/zones.json");
const OFFSETS: &[u8] = include_bytes!("fixtures/offsets.json.gz");

static UNIONS: LazyLock<Schema> = LazyLock::new(|| {
    let word = || string().regex("^[a-z_]{1,40}$");
    let commit = string().regex_any_case("^[a-f0-9]{40,64}$");
    let some = vec![
        ("read", boolean()),
        ("ids", array(memory::id()).min(1).max(2)),
    ];
    let all = vec![
        ("read", literal(true)),
        ("all", literal(true)),
        ("id", memory::id().optional()),
    ];
    object(vec![
        (
            "generation",
            union(vec![memory::id(), literal("none")]).optional(),
        ),
        (
            "revision",
            union(vec![commit, literal("virtual")]).optional(),
        ),
        ("kind", union(vec![word(), array(word()).max(2)]).optional()),
        (
            "since",
            union(vec![memory::instant(), string().date()]).optional(),
        ),
        (
            "runs",
            union(vec![object(some).strict(), object(all).strict()]).optional(),
        ),
    ])
    .strict()
});

fn schema(name: &str) -> &'static Schema {
    match name {
        "unions" => &UNIONS,
        "id" => &memory::ID,
        "kind" => &memory::KIND,
        "instant" => &memory::INSTANT,
        "jsonObject" => &memory::JSON_OBJECT,
        "fields" => &memory::FIELDS,
        "entityInput" => &memory::ENTITY_INPUT,
        "entityPatch" => &memory::ENTITY_PATCH,
        "linkInput" => &memory::LINK_INPUT,
        "participantInput" => &memory::PARTICIPANT_INPUT,
        "fragmentInput" => &memory::FRAGMENT_INPUT,
        "importInput" => &memory::IMPORT_INPUT,
        "searchInput" => &memory::SEARCH_INPUT,
        "recordInput" => &memory::RECORD_INPUT,
        "ruleInput" => &memory::RULE_INPUT,
        "connectorInput" => &memory::CONNECTOR_INPUT,
        "projectContracts" => &assistants::PROJECT_CONTRACTS,
        "role" => &assistants::ROLE,
        "textInput" => &assistants::TEXT_INPUT,
        "watch" => &assistants::WATCH,
        "profile" => &assistants::PROFILE,
        "noticeSettings" => &assistants::NOTICE_SETTINGS,
        "portfolioPolicy" => &assistants::PORTFOLIO_POLICY,
        "consumptionEvent" => &usage::CONSUMPTION_EVENT,
        other => panic!("no Rust schema for {other}"),
    }
}

fn expand(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(expand).collect()),
        Value::Object(map) => {
            if let Some(spec) = map.get("$repeat") {
                return Value::String(
                    spec[0]
                        .as_str()
                        .unwrap()
                        .repeat(spec[1].as_u64().unwrap() as usize),
                );
            }
            if let Some(spec) = map.get("$fill") {
                return Value::Array(vec![
                    expand(spec[0].clone());
                    spec[1].as_u64().unwrap() as usize
                ]);
            }
            Value::Object(
                map.into_iter()
                    .map(|(key, item)| (key, expand(item)))
                    .collect(),
            )
        }
        other => other,
    }
}

fn unpack(compressed: &[u8]) -> String {
    let mut unpacked = String::new();
    GzDecoder::new(compressed)
        .read_to_string(&mut unpacked)
        .unwrap();
    unpacked
}

fn text(value: &Value) -> String {
    stringify(&JsValue::from(value))
}

/// Fixture text with its repetitions written out; any other text is returned untouched.
fn written(text_form: &str) -> String {
    if text_form.contains("\"$repeat\"") || text_form.contains("\"$fill\"") {
        text(&expand(serde_json::from_str(text_form).unwrap()))
    } else {
        text_form.to_owned()
    }
}

/// The path a received document takes: text, `hub_js::parse`, conversion, schema.
fn received(text_form: &str) -> Value {
    hub_js::parse(&written(text_form)).unwrap().to_serde()
}

fn expanded(text_form: &str) -> String {
    stringify(&hub_js::parse(&written(text_form)).unwrap())
}

fn normalize(output: &str) -> String {
    let zone = format!("\"timezone\":{}", text(&json!(timezone::system())));
    output.replace(&zone, "\"timezone\":\"<system>\"")
}

fn answer(schema: &Schema, input: Option<&Value>) -> Value {
    match schema.parse(input) {
        Ok(value) => json!({ "value": normalize(&text(&value)) }),
        Err(Failure::Thrown(_)) => json!({ "throws": true }),
        Err(Failure::Invalid(issues)) => {
            json!({ "issues": issues.iter().map(|issue| json!([issue.code.as_str(), issue.dotted_path(), issue.message])).collect::<Vec<_>>() })
        }
    }
}

/// Collects mismatches so one run reports how far each table is from the reference.
#[derive(Default)]
struct Report {
    checked: usize,
    failed: Vec<String>,
}

impl Report {
    fn compare(&mut self, label: impl FnOnce() -> String, actual: &Value, expected: &Value) {
        self.checked += 1;
        if actual != expected {
            let cut = |value: &Value| value.to_string().chars().take(400).collect::<String>();
            self.failed.push(format!(
                "{}\n    rust: {}\n    ts:   {}",
                label(),
                cut(actual),
                cut(expected)
            ));
        }
    }

    fn finish(self, minimum: usize) {
        assert!(self.checked >= minimum, "only {} cases ran", self.checked);
        let shown: Vec<_> = self.failed.iter().take(12).cloned().collect();
        assert!(
            self.failed.is_empty(),
            "{} of {} differ:\n{}",
            self.failed.len(),
            self.checked,
            shown.join("\n")
        );
    }
}

#[test]
fn schemas_match_zod_from_text() {
    // The deepest document needs the stack every thread that handles received JSON has.
    std::thread::Builder::new()
        .stack_size(hub_js::JSON_THREAD_STACK)
        .spawn(schema_tables)
        .unwrap()
        .join()
        .unwrap();
}

fn schema_tables() {
    let tables: Map<String, Value> = serde_json::from_str(&unpack(SCHEMAS)).unwrap();
    let mut report = Report::default();
    for (name, cases) in &tables {
        let schema = schema(name);
        for case in cases.as_array().unwrap() {
            let input = case.get("input").map(|raw| received(raw.as_str().unwrap()));
            let mut expected = case.clone();
            expected.as_object_mut().unwrap().remove("input");
            if let Some(value) = expected.get("value") {
                expected = json!({ "value": expanded(value.as_str().unwrap()) });
            }
            let shown = case
                .get("input")
                .and_then(Value::as_str)
                .unwrap_or("undefined")
                .chars()
                .take(200)
                .collect::<String>();
            report.compare(
                || format!("{name} {shown}"),
                &answer(schema, input.as_ref()),
                &expected,
            );
        }
    }
    report.finish(20_000);
}

fn run(
    table: &Map<String, Value>,
    report: &mut Report,
    name: &str,
    call: impl Fn(&Value) -> Value,
) {
    for case in table[name].as_array().unwrap() {
        report.compare(
            || {
                format!(
                    "{name} {}",
                    case[0].to_string().chars().take(200).collect::<String>()
                )
            },
            &call(&case[0]),
            &case[1],
        );
    }
}

fn str_of(value: &Value) -> &str {
    value.as_str().unwrap()
}

#[test]
fn functions_match_typescript() {
    let table: Map<String, Value> = serde_json::from_str(FUNCTIONS).unwrap();
    let mut report = Report::default();
    run(&table, &mut report, "notionId", |input| {
        json!(assistants::notion_id(str_of(input)))
    });
    run(&table, &mut report, "slugify", |input| {
        json!(core::slugify_segment(str_of(input)))
    });
    run(&table, &mut report, "exposedName", |input| {
        json!(core::build_exposed_name(
            str_of(&input[0]),
            str_of(&input[1])
        ))
    });
    run(&table, &mut report, "yamlScalar", |input| {
        json!(core::yaml_scalar(str_of(input)))
    });
    run(&table, &mut report, "skillMd", |input| {
        json!(core::render_skill_md(
            str_of(&input["slug"]),
            str_of(&input["display_name"]),
            str_of(&input["description"]),
            str_of(&input["body"])
        ))
    });
    run(&table, &mut report, "canonicalJson", |input| {
        json!(core::canonical_js(&hub_js::parse(str_of(input)).unwrap()))
    });
    run(&table, &mut report, "snapshotHash", |input| {
        let mut snapshot = input.clone();
        snapshot["snapshot_hash"] = json!("");
        snapshot["generated_at"] = json!("");
        json!(core::snapshot_hash(&serde_json::from_value(snapshot).unwrap()).unwrap())
    });
    run(&table, &mut report, "frontmatter", |input| {
        serde_json::to_value(skill_files::parse_frontmatter(str_of(input))).unwrap()
    });
    run(&table, &mut report, "classifyTool", |input| {
        json!(usage::classify_tool(str_of(&input[0]), input[1].as_str()))
    });
    run(&table, &mut report, "kiro", |input| {
        let context = usage::KiroSessionContext {
            hub_session_id: "h",
            native_session_id: "n",
            seq: 4,
            at: "2026-12-29T10:00:00.000Z",
            last_context_pct: Some(9.0),
        };
        let Some(found) = usage::parse_kiro_session_info(input, &context) else {
            return Value::Null;
        };
        let mut result = Map::new();
        if let Some(event) = found.event {
            result.insert("event".into(), serde_json::to_value(event).unwrap());
        }
        if let Some(pct) = found.context_pct {
            result.insert(
                "contextPct".into(),
                serde_json::from_str(&hub_js::format_number(pct)).unwrap(),
            );
        }
        Value::Object(result)
    });
    run(&table, &mut report, "profiles", |input| {
        let kind = run_profiles::RunProfileKind::parse(str_of(&input[0])).unwrap();
        let endpoint = input[3]
            .as_array()
            .map(|pair| run_profiles::ProfileEndpoint {
                transport: str_of(&pair[0]),
                url: str_of(&pair[1]),
            });
        json!(run_profiles::profile_allows_tool(
            kind,
            run_profiles::ProfileToolRef {
                memory: input[1].as_bool().unwrap(),
                tool: str_of(&input[2]),
                endpoint
            }
        ))
    });
    run(&table, &mut report, "localPath", |input| {
        json!(memory::local_path(str_of(&input[1]), "ruta", str_of(&input[0]) == "win32").ok())
    });
    run(&table, &mut report, "priority", |input| {
        json!(order::priority_context(
            input[0].as_bool().unwrap(),
            input[1].as_bool().unwrap()
        ))
    });
    report.finish(500);
}

#[test]
fn modules_match_typescript() {
    let table: Map<String, Value> = serde_json::from_str(MODULES).unwrap();
    let mut report = Report::default();
    let definitions = table["definitions"].as_array().unwrap();
    assert_eq!(definitions.len(), modules::MODULES.len());
    for (expected, actual) in definitions.iter().zip(&modules::MODULES) {
        let actual = serde_json::to_value(actual).unwrap();
        report.compare(|| "definition".to_owned(), &actual, expected);
    }
    report.compare(
        || "contract tracking".to_owned(),
        &json!(modules::CONTRACT_TRACKING_MODULES),
        &table["contractTracking"],
    );
    run(&table, &mut report, "operations", |input| {
        json!(modules::operation_modules(str_of(input)))
    });
    run(&table, &mut report, "routes", |input| {
        json!(modules::route_modules(str_of(input)))
    });
    run(&table, &mut report, "destinations", |input| {
        json!(modules::destination_module(str_of(input)))
    });
    run(&table, &mut report, "jobs", |input| {
        json!([
            modules::job_owner(str_of(input)),
            modules::job_modules(str_of(input))
        ])
    });
    report.finish(300);
}

#[test]
fn zone_names_match_intl() {
    let table: Value = serde_json::from_str(ZONES).unwrap();
    let mut report = Report::default();
    let mut listed = std::collections::HashSet::new();
    for case in table["table"].as_array().unwrap() {
        let name = str_of(&case[0]);
        listed.insert(name.to_ascii_lowercase());
        for spelled in [
            name.to_owned(),
            name.to_ascii_lowercase(),
            name.to_ascii_uppercase(),
        ] {
            report.compare(
                || format!("zone {spelled:?}"),
                &json!(timezone::resolved_name(&spelled)),
                &case[1],
            );
        }
    }
    for zone in chrono_tz::TZ_VARIANTS {
        assert!(
            listed.contains(&zone.name().to_ascii_lowercase()),
            "{} was not compared",
            zone.name()
        );
    }
    report.finish(1_500);
}

/// Offset changes from 1970 to 2037, sampled daily and bisected to the second like the generator.
fn transitions(offset: impl Fn(i64) -> i64) -> Vec<(i64, i64)> {
    const DAY: i64 = 86_400;
    let end = 2_145_916_800;
    let mut previous = offset(0);
    let mut found = vec![(0, previous)];
    for day in (DAY..end).step_by(DAY as usize) {
        if offset(day) == previous {
            continue;
        }
        let (mut low, mut high) = (day - DAY, day);
        while high - low > 1 {
            let middle = (low + high) / 2;
            if offset(middle) == previous {
                low = middle;
            } else {
                high = middle;
            }
        }
        previous = offset(day);
        found.push((high, offset(high)));
    }
    found
}

/// Names Electron 44.3.0 computes differently: tzdata 2025c changed Baja California before 1976
/// and `chrono-tz` embeds 2025b.
const NEWER_TZDATA: [&str; 4] = [
    "America/Ensenada",
    "America/Santa_Isabel",
    "America/Tijuana",
    "Mexico/BajaNorte",
];

/// Accepted names that only ICU has rules for.
const WITHOUT_RULES: [&str; 6] = [
    "SystemV/AST4ADT",
    "SystemV/CST6CDT",
    "SystemV/EST5EDT",
    "SystemV/MST7MDT",
    "SystemV/PST8PDT",
    "SystemV/YST9YDT",
];

#[test]
fn zone_offsets_match_icu() {
    let table: Value = serde_json::from_str(&unpack(OFFSETS)).unwrap();
    let lists: Vec<Vec<(i64, i64)>> = serde_json::from_value(table["lists"].clone()).unwrap();
    let mut computed = std::collections::HashMap::new();
    let mut differing = Vec::new();
    for case in table["zones"].as_array().unwrap() {
        let name = str_of(&case[0]);
        let expected = &lists[case[1].as_u64().unwrap() as usize];
        let Some(zone) = timezone::zone(name) else {
            differing.push(name);
            continue;
        };
        let actual = computed.entry(zone.name()).or_insert_with(|| {
            transitions(|at| hub_js::zone::offset_millis(zone, at * 1000).unwrap() / 1000)
        });
        if actual != expected {
            differing.push(name);
        }
    }
    assert!(table["zones"].as_array().unwrap().len() >= 600);
    let mut expected = [NEWER_TZDATA.as_slice(), &WITHOUT_RULES].concat();
    expected.sort_unstable();
    differing.sort_unstable();
    assert_eq!(differing, expected);
}
