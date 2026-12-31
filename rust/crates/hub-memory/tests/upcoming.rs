//! The next meetings read from the calendars with this crate and with 1.0.3, each on a memory of
//! its own. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::fs;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, reference};
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, stringify};
use hub_memory::cancel::Cancel;
use hub_memory::connectors::google_auth::GoogleAuth;
use hub_memory::connectors::http::{Web, WebAnswer, WebRequest};
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_memory::module::{Body, Call, Reply, Request};
use hub_memory::sql::write;
use hub_memory::store::Store;
use hub_memory::transcriptions::operations::Transcriptions;
use hub_memory::{Clock, Doors, JobFailure, Records, Registry, Signals, Switches, SystemClock};
use hub_store::Secret;
use serde_json::{Value, json};

struct Silent;

impl Signals for Silent {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

/// The clock of the steps, which `later` moves forward.
#[derive(Default)]
struct Moved(AtomicI64);

impl Clock for Moved {
    fn now_ms(&self) -> i64 {
        SystemClock.now_ms() + self.0.load(Ordering::Relaxed)
    }
}

/// The switches of the two modules the route reads.
#[derive(Default)]
struct Turned {
    transcriptions: AtomicBool,
    connections: AtomicBool,
}

impl Switches for Turned {
    fn enabled(&self, module: ModuleId) -> bool {
        match module {
            ModuleId::Transcriptions => !self.transcriptions.load(Ordering::Relaxed),
            ModuleId::Connections => !self.connections.load(Ordering::Relaxed),
            _ => true,
        }
    }
    fn collaboration(&self) -> bool {
        true
    }
}

struct Unused;

impl Engines for Unused {
    fn model(&self, _: LocalModel) -> JsValue {
        JsValue::Null
    }
    fn install(&self, _: LocalModel) -> Result<JsValue, hub_contracts::ContractError> {
        Ok(JsValue::Null)
    }
    fn cancel(&self, _: LocalModel) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(JsValue::Null) })
    }
    fn unload(&self, _: LocalModel) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn program<'a>(&'a self, _: Program, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { Ok(JsValue::Null) })
    }
    fn test<'a>(&'a self, _: Program, _: &'a str, _: &'a str, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { Ok(JsValue::Null) })
    }
    fn ollama<'a>(&'a self, _: &'a str, _: &'a Cancel) -> Reply<'a, Vec<OllamaModel>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn preferred(&self) -> &'static str {
        "opencode"
    }
}

#[derive(Default)]
struct Outside {
    says: Mutex<Vec<Value>>,
    asked: Mutex<Vec<Value>>,
}

impl Web for Outside {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        let login = request
            .headers
            .iter()
            .find(|(name, _)| *name == "Authorization");
        self.asked.lock().unwrap().push(json!({
            "method": request.method,
            "url": request.url,
            "login": login.map(|(_, value)| value.clone()),
            "body": null,
        }));
        let mut says = self.says.lock().unwrap();
        let next = (!says.is_empty()).then(|| says.remove(0));
        Box::pin(async move {
            let next = next.ok_or_else(JobFailure::default)?;
            Ok(WebAnswer {
                status: u16::try_from(next["status"].as_u64().unwrap()).unwrap(),
                headers: Vec::new(),
                body: stringify(&JsValue::from(&next["body"])).into_bytes(),
            })
        })
    }
}

struct Open;

impl Records for Open {
    fn read_scope(&self, call: Call) -> Reply<'_, Call> {
        Box::pin(async { Ok(call) })
    }
    fn writable<'a>(&'a self, _: Option<&'a JsValue>) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn touch_session<'a>(&'a self, _: &'a hub_memory::AgentContext) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl Doors for Open {
    fn session<'a>(&'a self, _: &'a Request) -> Reply<'a, String> {
        Box::pin(async { Ok("tester".into()) })
    }
    fn update<'a>(&'a self, _: &'a Request) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// `@+90` is the instant ninety minutes from now.
fn filled(value: &Value, now: i64) -> Value {
    match value {
        Value::String(text) => {
            let minutes = text
                .strip_prefix('@')
                .and_then(|text| text.parse::<i64>().ok());
            match minutes {
                Some(minutes) => json!(hub_js::iso_string(now + minutes * 60_000).unwrap()),
                None => value.clone(),
            }
        }
        Value::Array(items) => items.iter().map(|item| filled(item, now)).collect(),
        Value::Object(entries) => entries
            .iter()
            .map(|(key, item)| (key.clone(), filled(item, now)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// A cut can leave half of a pair, which `serde_json` refuses: it is compared as written.
fn parsed(text: &str) -> Value {
    let halves = regress::Regex::new(r"\\u(d[89a-f][0-9a-f]{2})").unwrap();
    let mut text = text.to_owned();
    let found: Vec<_> = halves.find_iter(&text).map(|found| found.range()).collect();
    for range in found.into_iter().rev() {
        let shown = format!("<{}>", &text[range.start + 2..range.end]);
        text.replace_range(range, &shown);
    }
    serde_json::from_str(&text).unwrap()
}

/// `"@+90"` inside a statement is that instant.
fn dated(statement: &str, now: i64) -> String {
    let relative = regress::Regex::new(r#""@[+-]\d+""#).unwrap();
    let mut text = statement.to_owned();
    let found: Vec<_> = relative
        .find_iter(&text)
        .map(|found| found.range())
        .collect();
    for range in found.into_iter().rev() {
        let minutes: i64 = text[range.start + 2..range.end - 1].parse().unwrap();
        let instant = hub_js::iso_string(now + minutes * 60_000).unwrap();
        text.replace_range(range, &format!("\"{instant}\""));
    }
    text
}

/// Instants of the run become their distance from now in quarters of an hour.
fn masked(value: &Value) -> Value {
    let instant =
        regress::Regex::new(r"20\d\d-\d\d-\d\dT\d\d(?::|%3A)\d\d(?::|%3A)[\d.]+Z").unwrap();
    let mut text = value.to_string();
    let found: Vec<_> = instant
        .find_iter(&text)
        .map(|found| found.range())
        .collect();
    for range in found.into_iter().rev() {
        let at = hub_js::parse_date(&text[range.clone()].replace("%3A", ":")).unwrap();
        let quarters = (at - SystemClock.now_ms() + 450_000).div_euclid(900_000);
        text.replace_range(range, &format!("<{quarters}>"));
    }
    serde_json::from_str(&text).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_steps_offer_the_meetings_of_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-upcoming-{}", uuid::Uuid::new_v4()));
    let (ours, theirs) = (base.join("ours"), base.join("theirs"));
    fs::create_dir_all(&ours).unwrap();
    fs::create_dir_all(&theirs).unwrap();
    let file = fixtures().join("upcoming-steps.json");
    let steps: Vec<Value> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let expected = reference("upcoming-reference.mjs", &[&theirs, &file]);
    let expected = parsed(&String::from_utf8(expected).unwrap());

    let switches = Arc::new(Turned::default());
    let clock = Arc::new(Moved::default());
    let mut own = context(&ours, switches.clone(), Arc::new(Silent));
    own.clock = clock.clone();
    let store = Store::new(own);
    let outside = Arc::new(Outside::default());
    let google = Arc::new(GoogleAuth::new(
        store.context.vault.clone(),
        outside.clone(),
        clock.clone(),
        "http://127.0.0.1:4100/api/memory/google/callback".to_owned(),
    ));
    let module = Transcriptions::new(store.clone(), Arc::new(Unused))
        .reading_calendars(google, outside.clone());
    // A registry of its own, with every module on: the route reads the switches by itself.
    let registry = Registry::new(
        vec![Arc::new(module)],
        Arc::new(Open),
        Arc::new(common::AllOn),
        || {},
    )
    .unwrap();

    for (at, step) in steps.iter().enumerate() {
        let (name, args) = (step[0].as_str().unwrap(), &step.as_array().unwrap()[1..]);
        let answered = match name {
            "sql" => {
                let statement = dated(args[0].as_str().unwrap(), clock.now_ms());
                let work = move |sql: &hub_store::Transaction<'_>| {
                    sql.query(&statement, &[])?;
                    Ok(())
                };
                write(&store.context.db, work).await.unwrap();
                Value::Null
            }
            "secret" => {
                let secret = Secret::new(JsValue::from(&args[1]));
                let id = args[0].as_str().unwrap();
                store.context.vault.save(id, &secret).unwrap();
                Value::Null
            }
            "import" => {
                let input = filled(&args[0], clock.now_ms());
                store.ingest(Some(&input), "tester", false).await.unwrap();
                Value::Null
            }
            "outside" => {
                let says = filled(&args[0], clock.now_ms());
                *outside.says.lock().unwrap() = says.as_array().unwrap().clone();
                Value::Null
            }
            "asked" => std::mem::take(&mut *outside.asked.lock().unwrap()).into(),
            "later" => {
                clock
                    .0
                    .fetch_add(args[0].as_i64().unwrap(), Ordering::Relaxed);
                Value::Null
            }
            "off" => {
                let off = |name: &str| args[0].as_array().unwrap().contains(&json!(name));
                switches
                    .transcriptions
                    .store(off("transcriptions"), Ordering::Relaxed);
                switches
                    .connections
                    .store(off("connections"), Ordering::Relaxed);
                Value::Null
            }
            "upcoming" | "settings" => {
                let (method, path, body) = match name {
                    "upcoming" => ("GET", "/api/memory/recordings/upcoming", None),
                    _ => (
                        "PUT",
                        "/api/memory/recordings/settings",
                        Some(JsValue::from(&args[0])),
                    ),
                };
                let (id, _) = registry
                    .routes()
                    .find(|(_, route)| route.method == method && route.path == path)
                    .unwrap();
                let request = Request {
                    params: Vec::new(),
                    query: JsValue::Object(Vec::new()),
                    headers: Vec::new(),
                    body,
                    actor: None,
                    cancel: Cancel::never(),
                };
                let response = registry.handle(id, request, &Open).await.unwrap();
                let Body::Json(answer) = response.body else {
                    panic!("no body")
                };
                parsed(&stringify(&answer))
            }
            other => panic!("{other}"),
        };
        let (answered, expected) = (masked(&answered), masked(&expected[at]));
        assert_eq!(answered, expected, "step {at} {step}");
    }
    // Windows does not remove a file that is open.
    store.context.db.close();
    fs::remove_dir_all(base).unwrap();
}
