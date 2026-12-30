//! The contracts of the assistants against 1.0.3: what is asked of Notion, what is kept and what is
//! added to the signals. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_contracts::assistants::PROFILE;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::assistants::cases::forget_contracts;
use hub_memory::assistants::jira::LiveIssue;
use hub_memory::assistants::notion::{ContractTracker, contract_signals, with_contract_context};
use hub_memory::assistants::notion_reader::{NotionRead, Tool};
use hub_memory::assistants::signal::{Kind, Signal};
use hub_memory::data::Data;
use hub_memory::projects::tasks::jira::normalize;
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{Cancel, Clock, Error, Reply};
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    closed: Arc<AtomicBool>,
    answers: Mutex<VecDeque<Value>>,
    requests: Mutex<Vec<Value>>,
    meanwhile: Mutex<Option<String>>,
    database: Mutex<Option<hub_store::Database>>,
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

impl NotionRead for World {
    fn read<'a>(&'a self, tool: Tool, args: &'a Value, _: &'a Cancel) -> Reply<'a, Value, Error> {
        Box::pin(async move {
            self.requests
                .lock()
                .unwrap()
                .push(json!([tool.name(), args]));
            let meanwhile = self.meanwhile.lock().unwrap().clone();
            if let Some(query) = meanwhile {
                let db = self.database.lock().unwrap().clone().unwrap();
                write(&db, move |sql| Ok(sql.query(&query, &[]).map(drop)?)).await?;
            }
            let next = self.answers.lock().unwrap().pop_front();
            let failed = |message: &str| {
                Error::from(hub_contracts::ContractError::new(500, message.to_owned()))
            };
            match next {
                None => Err(failed("sin respuesta")),
                Some(next) => match next["fail"].as_str() {
                    Some(message) => Err(failed(message)),
                    None => Ok(next),
                },
            }
        })
    }
}

fn signal_of(value: &Value) -> Signal {
    let text = |name: &str| value[name].as_str().unwrap_or_default().to_owned();
    Signal {
        key: text("key"),
        kind: match value["kind"].as_str().unwrap() {
            "jira" => Kind::Jira,
            "meeting" => Kind::Meeting,
            "pr" => Kind::Pr,
            "slack" => Kind::Slack,
            _ => Kind::Contract,
        },
        title: text("title"),
        text: text("text"),
        at: text("at"),
        url: text("url"),
        score: value["score"].as_f64().unwrap(),
        reasons: value["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_owned())
            .collect(),
        fingerprint: text("fingerprint"),
        source: Data::new(Some(&JsValue::from(&value["source"]))),
        evidence: value["evidence"]
            .as_array()
            .map(|items| items.iter().map(JsValue::from).collect()),
    }
}

async fn run(
    store: &Store,
    world: &Arc<World>,
    tracker: &mut Arc<ContractTracker>,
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
    } else if let Some(query) = step["dump"].as_str() {
        let query = query.to_owned();
        return write(db, move |sql| jsons(&sql.query(&query, &[])?)).await;
    } else if let Some(enabled) = step["enabled"].as_bool() {
        world.closed.store(!enabled, Ordering::SeqCst);
    } else if let Some(connected) = step["tracker"].as_bool() {
        *tracker = build(store, world, connected);
    } else if let Some(force) = step["refresh"].as_bool() {
        *world.meanwhile.lock().unwrap() = step["meanwhile"].as_str().map(str::to_owned);
        return Ok(said(json!(tracker.refresh(force).await?)));
    } else if step["invalidate"] == true {
        tracker.invalidate();
    } else if let Some(project) = step["project"].as_str() {
        let found = tracker.project(project).await?;
        return Ok(said(
            json!({ "items": found.items, "remote": found.remote }),
        ));
    } else if let Some(project) = step["evidence"].as_str() {
        return Ok(JsValue::Array(tracker.evidence(project).await?));
    } else if let Some(project) = step["activities"].as_str() {
        return Ok(JsValue::Array(tracker.activities(project).await?));
    } else if let Some(asked) = step.get("progress") {
        let config = PROFILE.parse(Some(&asked["config"]))?;
        let issues: Option<Vec<LiveIssue>> = asked["issues"].as_array().map(|issues| {
            issues
                .iter()
                .map(|i| LiveIssue {
                    issue: normalize(&JsValue::from(&i["raw"]), Some("https://a.atlassian.net"))
                        .unwrap(),
                    remote: i["issue"]["remote"].as_bool().unwrap(),
                })
                .collect()
        });
        tracker.record_progress(&text(&asked["project"]), &config, issues.as_deref());
    } else if let Some(project) = step["clear"].as_str() {
        tracker.clear_progress(project);
    } else if let Some(project) = step.get("forget") {
        let project = project.as_str().map(str::to_owned);
        write(db, move |sql| forget_contracts(sql, project.as_deref())).await?;
    } else if let Some(asked) = step.get("signals") {
        let items = asked["items"].as_array().unwrap();
        let today = text(&asked["today"]);
        let signals = contract_signals(items, &today, asked["remote"] == true);
        return Ok(JsValue::Array(signals.iter().map(Signal::to_js).collect()));
    } else {
        let asked = &step["context"];
        let items = asked["items"].as_array().unwrap();
        let today = text(&asked["today"]);
        let signal = signal_of(&asked["signal"]);
        let added = with_contract_context(signal, items, &today, asked["remote"] == true);
        return Ok(added.to_js());
    }
    Ok(JsValue::Null)
}

fn build(store: &Store, world: &Arc<World>, connected: bool) -> Arc<ContractTracker> {
    let closed = world.closed.clone();
    let read = connected.then(|| world.clone() as Arc<dyn NotionRead>);
    ContractTracker::new(
        store.clone(),
        read,
        Arc::new(move || !closed.load(Ordering::SeqCst)),
    )
}

/// The keys of every object in order: the two sides build their answers in different orders.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(sorted).collect(),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let entry = |key: &String| (key.clone(), sorted(&map[key]));
            Value::Object(keys.into_iter().map(entry).collect())
        }
        value => value.clone(),
    }
}

fn line(answer: &JsValue, requests: &JsValue) -> String {
    let both = JsValue::Object(vec![
        ("answer".into(), answer.clone()),
        ("requests".into(), requests.clone()),
    ]);
    stringify(&JsValue::from(&sorted(&both.to_serde())))
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    *world.database.lock().unwrap() = Some(db.clone());
    let mut tracker = build(&store, &world, true);
    let mut answers = Vec::new();
    for step in steps {
        *world.answers.lock().unwrap() = step["answers"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into();
        world.requests.lock().unwrap().clear();
        *world.meanwhile.lock().unwrap() = None;
        let answer = match run(&store, &world, &mut tracker, step).await {
            Ok(value) => value,
            Err(Error::Refused(error)) => JsValue::from(&json!({ "error": error.message })),
            Err(error) => panic!("{error}"),
        };
        let requests = Value::Array(world.requests.lock().unwrap().clone());
        answers.push(line(&answer, &JsValue::from(&requests)));
    }
    db.close();
    answers
}

async fn compare(steps: &[Value]) -> Vec<String> {
    let folder = std::env::temp_dir().join(format!("hub-contracts-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-contracts-reference.mjs"))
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
        .map(|text| {
            let both = parse(text).unwrap().to_serde();
            line(
                &JsValue::from(&both["answer"]),
                &JsValue::from(&both["requests"]),
            )
        })
        .collect();
    let ours = ours(&mine, steps).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(ours, expected, "line {at}: {}", steps[at]);
    }
    assert_eq!(ours.len(), expected.len());
    ours
}

fn id(n: u32) -> String {
    format!("{n:08}-1111-4111-8111-111111111111")
}

fn flat(n: u32) -> String {
    id(n).replace('-', "")
}

fn page(n: u32) -> String {
    format!("https://www.notion.so/Ficha-{}", flat(n))
}

fn sql(query: String) -> Value {
    json!({ "sql": query })
}

fn entity(n: u32, kind: &str, title: &str, data: Value) -> Value {
    sql(format!(
        "INSERT INTO entities(id,kind,title,data,created_at,updated_at) VALUES('{}','{kind}','{title}','{data}','2026-09-01T00:00:00.000Z','2026-09-01T00:00:00.000Z')",
        id(n)
    ))
}

fn link(from: u32, to: u32, kind: &str) -> Value {
    sql(format!(
        "INSERT INTO links(from_id,to_id,type,data) VALUES('{}','{}','{kind}','{{}}')",
        id(from),
        id(to)
    ))
}

fn assistant(n: u32, config: Value) -> Value {
    sql(format!(
        "INSERT INTO assistant_profiles(project_id,config,version) VALUES('{}','{config}',1)",
        id(n)
    ))
}

fn policy(areas: Value, database: &str, area_property: &str) -> Value {
    let value = json!({ "version": 1, "config": { "notion_contracts": { "database": database, "areas": areas, "area_property": area_property } } });
    sql(format!(
        "INSERT INTO assistant_portfolio_policy(singleton,value) VALUES(1,'{value}') ON CONFLICT(singleton) DO UPDATE SET value=excluded.value"
    ))
}

const BASE: &str = "collection://aaaaaaaa-1111-4111-8111-111111111111";
const AREAS: &str = "collection://bbbbbbbb-1111-4111-8111-111111111111";
const CLIENTS: &str = "collection://cccccccc-1111-4111-8111-111111111111";
const VIEW: &str = "view://dddddddd-1111-4111-8111-111111111111";

fn view(url: &str, collection: &str, extra: Value) -> String {
    let mut body = json!({ "dataSourceUrl": format!("{{{{{collection}}}}}"), "type": "table", "simpleFilters": [] });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    format!("<view url=\"{{{{{url}}}}}\">\n{body}\n</view>")
}

fn declared(collection: &str, schema: &Value) -> String {
    format!(
        "<data-source url=\"{{{{{collection}}}}}\">\n<data-source-state>\n{}\n</data-source-state>\n</data-source>",
        json!({ "schema": schema })
    )
}

fn base(document: String) -> Value {
    json!({ "text": document, "metadata": { "type": "database" }, "url": page(900) })
}

/// A contracts schema; `area` and `project` are the types of those properties.
fn schema(area: &str, project: &str) -> Value {
    let kind = |kind: &str, related: &str| {
        if kind == "relation" {
            json!({ "type": kind, "dataSourceUrl": related })
        } else {
            json!({ "type": kind })
        }
    };
    json!({
        "Nombre": { "type": "title" },
        "Área": kind(area, AREAS),
        "Cliente": kind(project, CLIENTS),
        "Inicio": { "type": "date" },
        "Fin": { "type": "date" },
        "Prórroga": { "type": "date" },
        "Cierre real": { "type": "date" }
    })
}

fn result(rows: Vec<Value>, more: bool) -> Value {
    json!({ "results": rows, "has_more": more })
}

/// A contract row as the SQL mode answers it.
fn row(n: u32, title: &str, area: Value, project: Value, start: Value, end: Value) -> Value {
    json!({ "url": page(n), "title": title, "area": area, "project": project, "start": start, "end": end, "extension": null, "closed": null })
}

const STORED: &str = "SELECT id,data->>'$.notion_contracts' AS contracts FROM entities WHERE kind='project' ORDER BY id";

fn dump(query: &str) -> Value {
    json!({ "dump": query })
}

fn refresh(force: bool, answers: Vec<Value>) -> Value {
    json!({ "refresh": force, "answers": answers })
}

fn text_rows() -> Vec<Value> {
    vec![
        row(
            101,
            "Soporte",
            json!("[\"DevOps\",\"Data\",\"Otra\"]"),
            json!("Álfa  Nueva"),
            json!("2026-09-10T12:00:00Z"),
            json!("2026-12-01"),
        ),
        row(
            102,
            "",
            json!("[\"devops \"]"),
            json!("acme corp"),
            json!("2026-01-01"),
            json!("2026-09-08"),
        ),
        row(
            103,
            "Sin dueño",
            json!(["Data"]),
            json!(["Desconocido", "  "]),
            json!(""),
            json!(null),
        ),
    ]
}

fn seed() -> Vec<Value> {
    vec![
        json!({ "clock": "2026-09-06T15:00:00.000Z" }),
        refresh(false, vec![]),
        entity(
            1,
            "project",
            "Alfa",
            json!({ "aliases": ["Álfa Nueva", 3] }),
        ),
        entity(2, "project", "Beta", json!({})),
        entity(3, "project", "Gama", json!({ "remote_processing": false })),
        entity(4, "company", "Acme Corp", json!({})),
        entity(
            5,
            "project",
            "Archivado",
            json!({ "memory_state": "archived" }),
        ),
        link(3, 4, "company"),
        assistant(1, json!({ "active": true })),
        assistant(2, json!({ "active": true, "notion_project": page(60) })),
        assistant(3, json!({ "active": true })),
        assistant(5, json!({ "active": true })),
        refresh(false, vec![]),
    ]
}

fn sql_mode() -> Vec<Value> {
    let text = |document: &Value| base(declared(BASE, document));
    let good = text(&schema("multi_select", "text"));
    let mut steps = seed();
    steps.extend([
        policy(json!(["DevOps", "Data"]), BASE, ""),
        json!({ "tracker": false }),
        refresh(false, vec![]),
        dump(STORED),
        json!({ "tracker": true }),
        refresh(false, vec![good.clone(), result(text_rows()[..1].to_vec(), true), result(text_rows()[1..].to_vec(), false)]),
        dump(STORED),
        json!({ "project": id(1) }),
        json!({ "project": id(3) }),
        json!({ "project": id(2) }),
        json!({ "evidence": id(1) }),
        refresh(false, vec![]),
        json!({ "clock": "2026-09-06T15:16:00.000Z" }),
        refresh(false, vec![json!({ "fail": "Notion no responde" })]),
        dump(STORED),
        json!({ "project": id(1) }),
        json!({ "clock": "2026-09-06T15:17:00.000Z" }),
        refresh(false, vec![]),
        json!({ "clock": "2026-09-06T15:18:00.000Z" }),
        refresh(false, vec![good.clone(), result(text_rows(), false)]),
        json!({ "clock": "2026-09-06T16:18:00.000Z" }),
        json!({ "project": id(1) }),
        json!({ "clock": "2026-09-06T16:18:00.001Z" }),
        json!({ "project": id(1) }),
        refresh(true, vec![good.clone(), result(vec![], false)]),
        dump(STORED),
        json!({ "invalidate": true }),
        refresh(false, vec![good.clone(), result(text_rows(), false)]),
        // What identifies the projects changes while Notion is read.
        json!({ "refresh": true, "meanwhile": format!("UPDATE entities SET title='Alfa 2' WHERE id='{}'", id(1)), "answers": [good.clone(), result(vec![], false)] }),
        dump(STORED),
        json!({ "enabled": false }),
        refresh(true, vec![]),
        json!({ "project": id(1) }),
        json!({ "activities": id(1) }),
        json!({ "enabled": true }),
    ]);
    let failing: Vec<Vec<Value>> = vec![
        vec![base(
            declared(BASE, &schema("select", "text")) + &declared(AREAS, &json!({})),
        )],
        vec![base(format!(
            "<data-source url=\"{{{{{BASE}}}}}\"></data-source>"
        ))],
        vec![base(declared(BASE, &json!({})))],
        vec![base(declared(
            BASE,
            &json!({ "Nombre": { "type": "title" }, "Área": { "type": "number" } }),
        ))],
        vec![base(declared(
            BASE,
            &json!({ "Nombre": { "type": "title" }, "Area": { "type": "select" }, "Cliente": { "type": "text" }, "Fin": { "type": "date" } }),
        ))],
        vec![text(&schema("select", "text")), json!({ "results": [] })],
        vec![
            text(&schema("text", "text")),
            result(
                vec![row(
                    101,
                    "a",
                    json!("data"),
                    json!("x"),
                    json!("2026-02-30"),
                    json!(null),
                )],
                false,
            ),
        ],
        vec![
            text(&schema("text", "text")),
            result(
                vec![row(
                    101,
                    "a",
                    json!("data"),
                    json!("x"),
                    json!("ayer"),
                    json!(null),
                )],
                false,
            ),
        ],
        vec![
            text(&schema("text", "text")),
            result(
                vec![
                    row(
                        101,
                        "a",
                        json!("data"),
                        json!("x"),
                        json!(null),
                        json!(null),
                    ),
                    row(
                        101,
                        "b",
                        json!("data"),
                        json!("x"),
                        json!(null),
                        json!(null),
                    ),
                ],
                false,
            ),
        ],
        vec![
            text(&schema("text", "text")),
            result(vec![json!({ "url": "nada" })], false),
        ],
        vec![text(&schema("text", "text")), result(vec![], true)],
        vec![
            text(&schema("text", "text")),
            result(
                vec![row(
                    101,
                    "a",
                    json!("Ventas"),
                    json!("x"),
                    json!(null),
                    json!(null),
                )],
                false,
            ),
        ],
    ];
    for answers in failing {
        steps.push(refresh(true, answers));
    }
    // Relation project, read with a query over its own source.
    let projects = base(declared(
        CLIENTS,
        &json!({ "Cliente": { "type": "title" } }),
    ));
    steps.extend([
        policy(json!(["Data"]), BASE, "Área"),
        refresh(
            true,
            vec![
                text(&schema("select", "relation")),
                result(
                    vec![
                        row(
                            101,
                            "Uno",
                            json!("Data"),
                            json!([page(60), page(61)]),
                            json!("2026-09-07"),
                            json!("2026-09-20"),
                        ),
                        row(
                            102,
                            "Dos",
                            json!("Data"),
                            json!([page(62)]),
                            json!("2026-09-01"),
                            json!("2026-09-02"),
                        ),
                        row(
                            103,
                            "Tres",
                            json!("Data"),
                            json!([page(63)]),
                            json!("2026-09-01"),
                            json!(null),
                        ),
                        row(
                            104,
                            "Cuatro",
                            json!("Data"),
                            json!([page(64)]),
                            json!("2026-09-01"),
                            json!(null),
                        ),
                    ],
                    false,
                ),
                projects,
                result(
                    vec![
                        json!({ "url": page(60), "name": "Cualquiera" }),
                        json!({ "url": page(61), "name": "Alfa 2" }),
                        json!({ "url": page(62), "name": " Gama " }),
                        json!({ "url": page(63), "name": "Gama" }),
                        json!({ "url": page(64), "name": "Beta" }),
                    ],
                    false,
                ),
            ],
        ),
        dump(STORED),
    ]);
    steps
}

fn view_mode() -> Vec<Value> {
    let with_view = |collection: &str, schema: &Value| {
        base(declared(collection, schema) + &view(VIEW, collection, json!({})))
    };
    let areas = with_view(AREAS, &json!({ "Name": { "type": "title" } }));
    let areas_rows = result(
        vec![
            json!({ "url": page(70), "Name": "DevOps" }),
            json!({ "url": page(71), "Name": "Data" }),
            json!({ "url": page(72), "Name": "Ventas" }),
        ],
        false,
    );
    let raw = |n: u32, area: u32, client: Vec<String>| json!({ "url": page(n), "Nombre": format!("C{n}"), "Área": [page(area)], "Cliente": client, "date:Inicio:start": "2026-09-01", "date:Fin:start": "2026-09-30", "date:Prórroga:start": "2026-10-15", "date:Cierre real:start": null });
    let fiche = |n: u32, title: &str| json!({ "text": format!("<parent-data-source url=\"{{{{{CLIENTS}}}}}\">"), "metadata": { "type": "page" }, "url": page(n), "title": title });
    let mut first = result(
        vec![
            raw(101, 70, vec![page(61), page(62)]),
            raw(102, 72, vec![page(63)]),
        ],
        true,
    );
    first["next_cursor"] = json!("c1");
    let second = result(
        vec![raw(103, 71, vec![page(64), page(60), page(61)])],
        false,
    );
    let mut steps = seed();
    steps.extend([
        policy(json!(["devops", "Data"]), BASE, ""),
        refresh(
            true,
            vec![
                with_view(BASE, &schema("relation", "relation")),
                areas.clone(),
                areas_rows.clone(),
                first.clone(),
                second.clone(),
                fiche(61, " Alfa "),
                fiche(62, "Gama"),
                fiche(64, "Acme Corp"),
                fiche(60, "Cliente de Beta"),
            ],
        ),
        dump(STORED),
        refresh(
            true,
            vec![
                with_view(BASE, &schema("relation", "relation")),
                areas.clone(),
                areas_rows.clone(),
                second.clone(),
                json!({ "metadata": { "type": "database" } }),
            ],
        ),
        refresh(
            true,
            vec![
                with_view(BASE, &schema("relation", "relation")),
                areas.clone(),
                result(vec![], false),
            ],
        ),
        refresh(
            true,
            vec![
                with_view(BASE, &schema("relation", "relation")),
                areas.clone(),
                areas_rows.clone(),
                result(vec![], true),
            ],
        ),
        refresh(
            true,
            vec![
                with_view(BASE, &schema("relation", "relation")),
                areas.clone(),
                areas_rows.clone(),
                first.clone(),
                first.clone(),
            ],
        ),
    ]);
    // The view announces the same cursor twice.
    let mut again = result(vec![raw(103, 71, vec![page(61)])], true);
    again["next_cursor"] = json!("c1");
    steps.push(refresh(
        true,
        vec![
            with_view(BASE, &schema("relation", "relation")),
            areas.clone(),
            areas_rows.clone(),
            first.clone(),
            again,
        ],
    ));
    // The view of a shared source lives in its parent database.
    let shared = |document: String| json!({ "text": document, "metadata": { "type": "data_source" }, "url": page(900) });
    let plain = declared(BASE, &schema("select", "text"));
    let viewed = |extra: Value| json!({ "text": view(VIEW, BASE, extra) });
    let selected = result(
        vec![
            json!({ "url": page(101), "Nombre": null, "Área": "Data", "Cliente": "Alfa", "date:Inicio:start": null, "date:Fin:start": null }),
        ],
        false,
    );
    steps.push(policy(json!(["Data"]), BASE, ""));
    for extra in [
        json!({}),
        json!({ "type": "board" }),
        json!({ "groupBy": "Área" }),
        json!({ "advancedFilter": { "a": 1 } }),
        json!({ "simpleFilters": [1] }),
        json!({ "filter": {} }),
        json!({ "filters": [1] }),
        json!({ "filters": [] }),
    ] {
        steps.push(refresh(
            true,
            vec![shared(plain.clone()), viewed(extra), selected.clone()],
        ));
    }
    steps.push(refresh(
        true,
        vec![
            shared(plain.clone()),
            json!({ "fail": "privada" }),
            result(vec![], false),
        ],
    ));
    steps.push(dump(STORED));
    steps
}

fn contract(n: u32, areas: Value, dates: [Value; 4]) -> Value {
    let [start, end, extension, closed] = dates;
    json!({ "id": id(n), "url": page(n), "title": format!("C{n}"), "areas": areas, "start": start, "end": end, "extension": extension, "closed": closed })
}

fn pure_steps() -> Vec<Value> {
    let none = Value::Null;
    let day = |d: &str| json!(d);
    let items = vec![
        contract(
            1,
            json!(["Data", "DevOps"]),
            [
                day("2026-09-06"),
                day("2026-09-20"),
                none.clone(),
                none.clone(),
            ],
        ),
        contract(
            2,
            json!(["Data"]),
            [
                day("2026-09-09"),
                day("2026-09-01"),
                day("2026-09-21"),
                none.clone(),
            ],
        ),
        contract(
            3,
            json!(["Data"]),
            [
                day("2026-09-13"),
                day("2026-08-30"),
                none.clone(),
                none.clone(),
            ],
        ),
        contract(
            4,
            json!(["Data"]),
            [
                day("2026-09-14"),
                day("2026-08-29"),
                none.clone(),
                none.clone(),
            ],
        ),
        contract(
            5,
            json!(["Data"]),
            [
                day("2026-09-05"),
                day("2026-09-09"),
                none.clone(),
                day("2026-09-07"),
            ],
        ),
        contract(
            6,
            json!(["Data"]),
            [
                day("2026-09-07"),
                day("2026-09-30"),
                none.clone(),
                day("2026-09-06"),
            ],
        ),
        contract(
            7,
            json!(["Data"]),
            [none.clone(), day("2026-09-10"), none.clone(), none.clone()],
        ),
    ];
    let mut steps =
        vec![json!({ "signals": { "items": items, "today": "2026-09-06", "remote": true } })];
    let signal = |kind: &str, source: Value| json!({ "key": "k", "kind": kind, "title": "t", "text": "x", "at": "2026-09-06", "url": "u", "score": 9.5, "reasons": ["r"], "fingerprint": "f", "source": source });
    let windows = vec![
        contract(
            1,
            json!(["Data"]),
            [
                day("2026-01-01"),
                day("2026-03-01"),
                none.clone(),
                none.clone(),
            ],
        ),
        contract(
            2,
            json!(["DevOps"]),
            [
                day("2026-06-01"),
                day("2026-08-01"),
                none.clone(),
                day("2026-07-01"),
            ],
        ),
        contract(
            3,
            json!(["IA"]),
            [day("2026-10-01"), none.clone(), none.clone(), none.clone()],
        ),
        contract(
            4,
            json!(["SRE"]),
            [
                day("2026-09-01"),
                day("2026-09-30"),
                none.clone(),
                none.clone(),
            ],
        ),
    ];
    for items in [
        vec![],
        windows.clone(),
        windows[..2].to_vec(),
        windows[2..3].to_vec(),
    ] {
        for asked in [
            signal("jira", json!({ "due_at": "2026-09-15T10:00:00Z" })),
            signal("jira", json!({ "due_at": null })),
            signal("jira", json!({ "due_at": "2026-05-01" })),
            signal("meeting", json!({ "calendar_day": "2026-07-15" })),
            signal("meeting", json!({})),
            signal("pr", json!({})),
        ] {
            steps.push(json!({ "context": { "signal": asked, "items": items, "today": "2026-09-06", "remote": false } }));
        }
    }
    steps
}

fn activity_steps() -> Vec<Value> {
    let event = |n: u32, at: &str, data: Value| {
        let mut all = json!({ "occurred_at": at, "scheduled_start": { "dateTime": at } });
        for (key, value) in data.as_object().unwrap() {
            all[key] = value.clone();
        }
        vec![
            entity(n, "event", &format!("Reunión {n}"), all),
            link(n, 1, "project"),
            sql(format!(
                "INSERT INTO sources(id,entity_id,provider,account,external_id,url,status) VALUES('s{n}','{}','google','a','x{n}',{},'active')",
                id(n),
                if n == 21 {
                    "NULL".to_owned()
                } else {
                    format!("'https://cal/{n}'")
                }
            )),
        ]
    };
    let issue = |key: &str, status: &str, category: &str, updated: &str, who: &str| {
        json!({
            "raw": { "key": key, "fields": { "summary": key, "status": { "name": status, "statusCategory": { "key": category } }, "updated": updated, "assignee": { "accountId": who, "displayName": who } } },
            "issue": { "key": key, "summary": key, "status": status, "category": category, "updated": updated, "assignee": who, "assignee_account_id": who, "site": "https://a.atlassian.net", "remote": key != "OPS-2" }
        })
    };
    let issues = vec![
        issue("OPS-1", "Done", "done", "2026-09-01T00:00:00.000Z", "yo"),
        issue("OPS-2", "Done", "done", "2026-09-05T00:00:00.000Z", "yo"),
        issue(
            "OPS-3",
            "In Progress",
            "indeterminate",
            "2026-09-05T00:00:00Z",
            "yo",
        ),
        issue("OPS-4", "Done", "done", "2026-09-04T00:00:00.000Z", "otro"),
        issue("OPS-5", "Done", "done", "2026-09-03T00:00:00.000Z", "yo"),
        issue("OPS-6", "Done", "done", "2026-09-02T00:00:00.000Z", "yo"),
        issue("OPS-7", "Done", "done", "2026-08-02T00:00:00.000Z", "yo"),
        issue("OPS-8", "Done", "done", "2026-08-03T00:00:00.000Z", "yo"),
    ];
    let case = |name: &str, kind: &str, state: &str, score: u32, source: Value| {
        sql(format!(
            "INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,draft,revision,updated_at,notify_after) VALUES('{name}','{}','{kind}/{name}','{kind}','Asunto {name}',{score},'m','{state}','{source}','[]','f','',1,'2026-09-06T10:00:00.000Z','2026-09-06T10:00:00.000Z')",
            id(1)
        ))
    };
    let ticket = |n: u32, extra: Value| {
        let mut source = json!({ "jira_verification": "verified", "assignee_account_id": "yo", "jira_scope_site": "https://a.atlassian.net", "issue_key": format!("OPS-{n}"), "at": "2026-09-05", "url": "https://a", "status": "En curso" });
        for (key, value) in extra.as_object().unwrap() {
            source[key] = value.clone();
        }
        source
    };
    let mut steps = seed();
    for events in [
        event(21, "2026-09-07T10:00:00.000Z", json!({})),
        event(
            22,
            "2026-09-08T10:00:00.000Z",
            json!({ "remote_processing": false }),
        ),
        event(
            23,
            "2026-09-09T10:00:00.000Z",
            json!({ "status": "cancelled" }),
        ),
        event(24, "2026-09-30T10:00:00.000Z", json!({})),
        event(25, "2026-09-10T10:00:00.000Z", json!({})),
        event(26, "2026-09-11T10:00:00.000Z", json!({})),
        event(27, "2026-09-12T10:00:00.000Z", json!({})),
        event(28, "2026-09-13T10:00:00.000Z", json!({})),
    ] {
        steps.extend(events);
    }
    steps.extend([
        sql(format!("UPDATE assistant_profiles SET config='{{\"active\":true,\"jira_owner\":\"yo\"}}' WHERE project_id='{}'", id(1))),
        sql(format!("INSERT INTO assistant_source_cursors(project_id,source_key,scanned_at) VALUES('{}','jira/verified','2026-09-06T14:50:00.000Z')", id(1))),
        case("a", "jira", "open", 5, ticket(1, json!({ "due_at": "2026-09-09" }))),
        case("b", "jira", "open", 9, ticket(2, json!({ "remote": false }))),
        case("c", "jira", "closed", 9, ticket(3, json!({}))),
        case("d", "jira", "open", 9, ticket(4, json!({ "assignee_account_id": "otro" }))),
        case("e", "contract", "open", 1, json!({})),
        case("f", "contract", "closed", 1, json!({})),
        json!({ "progress": { "project": id(1), "config": { "jira_owner": "yo" }, "issues": issues } }),
        json!({ "activities": id(1) }),
        json!({ "clock": "2026-09-06T15:15:00.000Z" }),
        json!({ "activities": id(1) }),
        json!({ "clock": "2026-09-06T15:00:00.000Z" }),
        json!({ "progress": { "project": id(1), "config": { "jira_assignee_scope": "project" }, "issues": issues } }),
        json!({ "activities": id(1) }),
        json!({ "clear": id(1) }),
        json!({ "activities": id(1) }),
        json!({ "progress": { "project": id(1), "config": {}, "issues": null } }),
        sql(format!("UPDATE entities SET data=json_set(data,'$.notion_contracts',json('{{\"items\":[]}}')) WHERE id IN('{}','{}')", id(1), id(2))),
    ]);
    for (n, (case, state)) in [
        ("e", "queued"),
        ("e", "running"),
        ("e", "done"),
        ("f", "paused"),
        ("a", "blocked"),
        ("e", "blocked"),
    ]
    .iter()
    .enumerate()
    {
        let key = if n == 5 {
            "manual"
        } else if n % 2 == 0 {
            "attention"
        } else {
            "child"
        };
        steps.push(sql(format!(
            "INSERT INTO assistant_work(id,project_id,case_id,request_key,role,objective,state,scope,updated_at) VALUES('w{n}','{}','{case}','{key}/{n}','pm','o','{state}','{{}}','2026-09-05T00:00:00.000Z')",
            id(1)
        )));
    }
    let dumps = [
        STORED,
        "SELECT id,state,fingerprint,revision FROM assistant_cases ORDER BY id",
        "SELECT id,state FROM assistant_work ORDER BY id",
    ];
    steps.push(json!({ "forget": id(2) }));
    steps.extend(dumps.map(dump));
    steps.push(json!({ "forget": null }));
    steps.extend(dumps.map(dump));
    steps
}

#[tokio::test(flavor = "multi_thread")]
async fn contracts_read_by_query_match() {
    let lines = compare(&sql_mode()).await;
    assert!(lines.iter().any(|l| l.contains("Contrato de Data")));
}

#[tokio::test(flavor = "multi_thread")]
async fn contracts_read_by_view_match() {
    compare(&view_mode()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn contract_signals_and_activities_match() {
    compare(&pure_steps()).await;
    compare(&activity_steps()).await;
}
