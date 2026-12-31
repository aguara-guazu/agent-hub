//! The console of the shared projects and the update hints against 1.0.3, over synthetic
//! memories. The only node of the DHT is a closed port of this machine.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{AllOn, context};
use hub_js::{JsValue, parse};
use hub_memory::jobs::Wake;
use hub_memory::sharing::operations::Sharing;
use hub_memory::sharing::projects::Book;
use hub_memory::sql::{json as row_json, write};
use hub_memory::store::Store;
use hub_memory::{Cancel, Clock, Context, Module as _, Request, Signals, SystemClock};
use hub_net::decode_invitation;
use hub_store::Secret;
use serde_json::{Map, Value, json};

const PROGRAM: &str = "console-reference.mjs";

#[derive(Default)]
struct Lines(Mutex<Vec<String>>);

impl Signals for Lines {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
    fn log(&self, line: &str) {
        self.0.lock().unwrap().push(line.to_owned());
    }
}

#[derive(Default)]
struct Offset(AtomicI64);

impl Clock for Offset {
    fn now_ms(&self) -> i64 {
        SystemClock.now_ms() + self.0.load(Ordering::Relaxed)
    }
}

struct World {
    context: Context,
    sharing: Sharing,
    clock: Arc<Offset>,
    lines: Arc<Lines>,
}

fn open(directory: &Path, who: u8) -> World {
    let lines = Arc::new(Lines::default());
    let clock = Arc::new(Offset::default());
    let mut context = context(directory, Arc::new(AllOn), lines.clone());
    context.clock = clock.clone();
    let names = ["owner", "maintainer", "reader", "leaver"];
    let seed = URL_SAFE_NO_PAD.encode([who + 1; 32]);
    let stored = json!({ "seed": seed, "name": names[usize::from(who)] });
    let stored = Secret::new(JsValue::from(&stored));
    context.vault.save("sharing-identity", &stored).unwrap();
    let store = Store::new(context.clone());
    World {
        sharing: Sharing::connected(store, Arc::new(Wake::default()), None),
        context,
        clock,
        lines,
    }
}

impl World {
    /// Windows does not remove the files of a memory that is still open.
    async fn close(&self) {
        self.sharing.close().await.unwrap();
        self.context.db.close();
    }

    async fn request(&self, path: &str, method: &str, query: Value, body: Option<Value>) -> Value {
        let mut routes = self.sharing.routes().iter();
        let route = routes
            .find(|route| route.path == path && route.method == method)
            .unwrap();
        let request = Request {
            params: Vec::new(),
            query: JsValue::from(&query),
            headers: Vec::new(),
            body: body.as_ref().map(JsValue::from),
            actor: Some("user".to_owned()),
            cancel: Cancel::never(),
        };
        match self.sharing.handle(route, request).await {
            Ok(response) => {
                if path == "/api/memory/sharing/call" {
                    let cache = ("Cache-Control", "no-store".to_owned());
                    assert!(response.headers.contains(&cache), "{:?}", response.headers);
                }
                let mut body = match response.body {
                    hub_memory::Body::Json(body) => body.to_serde(),
                    _ => Value::Null,
                };
                // A refusal of this route is a response, which keeps its header.
                if response.status >= 400 {
                    body = json!({ "error": body["detail"] });
                }
                json!({ "status": response.status, "body": body })
            }
            Err(error) => {
                if std::env::var_os("TRACE").is_some() {
                    eprintln!("{path} {error:?}");
                }
                let known = error.status < 500 || error.status == 503;
                let message = if known { error.message } else { String::new() };
                json!({ "status": error.status, "body": { "error": message } })
            }
        }
    }

    async fn call(&self, input: &Value) -> Value {
        let path = "/api/memory/sharing/call";
        self.request(path, "POST", json!({}), Some(input.clone()))
            .await
    }

    async fn query(&self, query: String) -> Vec<Value> {
        write(&self.context.db, move |sql| {
            let mut rows = Vec::new();
            for row in sql.query(&query, &[])? {
                rows.push(row_json(&row)?.to_serde());
            }
            Ok(rows)
        })
        .await
        .unwrap()
    }

    async fn step(&self, step: &Value) -> Value {
        let hint = "/api/internal/update-hint";
        if let Some(input) = step.get("call") {
            self.call(input).await
        } else if let Some(query) = step.get("hint") {
            self.request(hint, "GET", query.clone(), None).await
        } else if let Some(body) = step.get("announce") {
            let path = "/api/internal/update-hint/announce";
            self.request(path, "POST", json!({}), Some(body.clone()))
                .await
        } else {
            if let Some(document) = step.get("receive") {
                let document = JsValue::from(document);
                let from = hub_contracts::Secret::new(URL_SAFE_NO_PAD.encode([2_u8; 32]));
                let from = hub_net::identity(Some(from), "maintainer").unwrap();
                let from = from.public().id.clone();
                let (vault, now) = (self.context.vault.clone(), self.clock.now_ms());
                write(&self.context.db, move |sql| {
                    let book = Book {
                        sql,
                        vault: &vault,
                        now_ms: now,
                    };
                    book.receive(&document, &from, None)
                })
                .await
                .unwrap();
            } else if step.get("sweep").is_some() {
                self.sharing.tidy().await.unwrap();
            } else if let Some(by) = step.get("advance") {
                let by = by.as_i64().unwrap();
                self.clock.0.fetch_add(by, Ordering::Relaxed);
            }
            json!({})
        }
    }
}

/// What differs from one run to the next: new ids, instants and whatever is sealed or signed.
struct Masks {
    known: BTreeSet<String>,
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36 && uuid::Uuid::try_parse(text).is_ok()
}

fn is_digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Masks {
    fn text(&self, text: &str) -> Value {
        if self.known.contains(text) {
            json!(text)
        } else if is_uuid(text) {
            json!("<new>")
        } else if is_digest(text) {
            json!("<digest>")
        } else if text.len() == 24 && text.ends_with('Z') && text.starts_with("20") {
            match text.starts_with("2020") {
                true => json!(text),
                false => json!("<time>"),
            }
        } else if text.starts_with("ahinv1.") {
            let code = hub_contracts::Secret::new(text);
            let packet = decode_invitation(&code).unwrap().to_serde();
            self.value(&packet)
        } else if let Some(nonce) = text.strip_prefix("agenthub:update-hint:v1:") {
            match nonce.bytes().all(|byte| byte == nonce.as_bytes()[0]) {
                true => json!(text),
                false => json!("<hint>"),
            }
        } else {
            json!(text)
        }
    }

    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => self.text(text),
            Value::Number(number) if number.as_f64() > Some(1.6e12) => json!("<time>"),
            Value::Number(number) => json!(number.as_f64()),
            Value::Array(items) => items.iter().map(|item| self.value(item)).collect(),
            Value::Object(entries) => {
                let mut masked = Map::new();
                for (key, value) in entries {
                    let sealed = [
                        "enc",
                        "ciphertext",
                        "signature",
                        "nonce",
                        "tag",
                        "private_body",
                        "sender_body",
                    ];
                    let value = match key.as_str() {
                        key if sealed.contains(&key) && value.is_string() => json!("<sealed>"),
                        "private_body" | "sender_body" if value.is_object() => json!("<sealed>"),
                        // A phrase of a project created by the case is its own.
                        "recovery_phrase" if !value.is_string() => self.value(value),
                        _ => self.value(value),
                    };
                    masked.insert(key.clone(), value);
                }
                Value::Object(masked)
            }
            other => other.clone(),
        }
    }
}

fn scratch() -> PathBuf {
    let name = format!("hub-console-{}", uuid::Uuid::new_v4());
    let directory = std::env::temp_dir().join(name);
    fs::create_dir_all(&directory).unwrap();
    directory.canonicalize().unwrap()
}

/// What 1.0.3 restores of an archive exported here.
async fn restored_there(directory: &Path, written: &Value) {
    let memory = directory.join("exporter");
    let cases = written["cases"].as_array().unwrap();
    let index = cases
        .iter()
        .position(|case| case["name"] == "pauses")
        .unwrap();
    copy_tree(
        &directory.join(format!("case-{index}")).join("memory"),
        &memory,
    );
    let world = open(&memory, 0);
    let project = written["project"].as_str().unwrap();
    let exported = world
        .call(&json!({ "operation": "export", "project_id": project }))
        .await;
    assert_eq!(exported["status"], 200, "{exported}");
    let phrase = written["phrase"].clone();
    for (who, phrase, recovered) in [(0, Value::Null, false), (3, phrase, true)] {
        let file = directory.join("archive.json");
        let sent = json!({ "archive": exported["body"], "phrase": phrase, "who": who });
        fs::write(&file, sent.to_string()).unwrap();
        let answer = common::reference(PROGRAM, &[Path::new("restore"), &file]);
        let found: Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(
            found["answer"]["ok"]["recovered_as_owner"], recovered,
            "{found}"
        );
        assert_eq!(found["messages"], json!(["for everyone"]), "{found}");
        assert_eq!(found["sources"], json!(["Plan"]), "{found}");
    }
    world.close().await;
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_console_and_the_update_hints_answer_as_in_1_0_3() {
    let directory = scratch();
    common::reference(PROGRAM, &[&directory]);
    let written = fs::read_to_string(directory.join("cases.json")).unwrap();
    let written = parse(&written).unwrap().to_serde();
    let queries = written["queries"].as_object().unwrap();
    let mut known: BTreeSet<String> = written["people"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    known.insert(written["project"].as_str().unwrap().to_owned());
    let masks = Masks { known };
    // The case that restores here and the one that exports there need the untouched memory.
    restored_there(&directory, &written).await;
    let (mut steps, mut differences) = (0, Vec::new());
    let mut accepted = 0;
    let mut refusals = BTreeSet::new();
    for (index, case) in written["cases"].as_array().unwrap().iter().enumerate() {
        let who = case["as"].as_u64().unwrap() as u8;
        let memory = directory.join(format!("case-{index}")).join("memory");
        let world = open(&memory, who);
        let listed = case["steps"].as_array().unwrap();
        let expected = case["expected"].as_array().unwrap();
        for (at, (step, expected)) in listed.iter().zip(expected).enumerate() {
            steps += 1;
            let mut actual = world.step(step).await;
            let mut tables = Map::new();
            for (name, query) in queries {
                let rows = world.query(query.as_str().unwrap().to_owned()).await;
                tables.insert(name.clone(), Value::Array(rows));
            }
            actual["state"] = Value::Object(tables);
            actual["logs"] = json!(std::mem::take(&mut *world.lines.0.lock().unwrap()));
            if expected["status"]
                .as_u64()
                .is_some_and(|status| status >= 400)
            {
                refusals.insert(format!("{} {}", expected["status"], expected["body"]));
            }
            let (actual, mut expected) = (masks.value(&actual), masks.value(expected));
            // 1.0.3 lets the failure of a mistyped phrase through as its own error; here it stays
            // a refusal that says so.
            let phrase = "Frase de recuperación inválida";
            if expected["status"] == 500.0 && actual["body"]["error"] == phrase {
                accepted += 1;
                expected["status"] = actual["status"].clone();
                expected["body"] = actual["body"].clone();
            }
            for key in ["status", "body", "logs"] {
                if actual[key] != expected[key] {
                    differences.push(format!(
                        "{}, step {at} {step:.80}, {key}:\n  {}\n  {}",
                        case["name"], actual[key], expected[key]
                    ));
                }
            }
            for name in queries.keys() {
                let (a, b) = (&actual["state"][name], &expected["state"][name]);
                if a != b {
                    differences.push(format!(
                        "{}, step {at}, {name}:\n  {a}\n  {b}",
                        case["name"]
                    ));
                }
            }
        }
        world.close().await;
    }
    differences.truncate(20);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    assert_eq!(accepted, 1);
    eprintln!(
        "{} cases, {steps} steps, {} distinct refusals",
        written["cases"].as_array().unwrap().len(),
        refusals.len()
    );
    fs::remove_dir_all(directory).unwrap();
}
