//! The connected sources with this crate and with 1.0.3, each on a memory of its own. Needs `node`
//! and the compiled packages. Every account, token and answer of a provider is invented.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{context, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, stringify};
use hub_memory::connectors::Connections;
use hub_memory::connectors::calendar_window::CalendarAvailability;
use hub_memory::connectors::google_auth::{GoogleAuth, GoogleBearer};
use hub_memory::connectors::http::{
    Login, Pages, ProviderHttp, Web, WebAnswer, WebBody, WebRequest,
};
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{
    Body, Call, Caller, Cancel, Clock, Doors, Job, JobFailure, JobRun, Module, Registry, Reply,
    Request, Scope, Signals, Switches, SystemClock,
};
use hub_store::Secret;
use regress::Regex;
use serde_json::{Map, Value, json};

const REDIRECT: &str = "http://127.0.0.1:4100/api/memory/google/callback";
const TABLES: [&str; 9] = [
    "links",
    "identities",
    "connectors",
    "jobs",
    "settings",
    "entities",
    "sources",
    "fragments",
    "tasks",
];

#[derive(Default)]
struct Notices {
    changed: AtomicBool,
    woken: AtomicBool,
}

impl Notices {
    fn take(&self) -> [bool; 2] {
        [&self.changed, &self.woken].map(|notice| notice.swap(false, Ordering::SeqCst))
    }
}

impl Signals for Notices {
    fn changed(&self, _: &'static str) {
        self.changed.store(true, Ordering::SeqCst);
    }
    fn wake_jobs(&self) {
        self.woken.store(true, Ordering::SeqCst);
    }
    fn sharing_dirty(&self) {}
}

struct Toggle(AtomicBool);

impl Switches for Toggle {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Connections || self.0.load(Ordering::SeqCst)
    }
    fn collaboration(&self) -> bool {
        true
    }
}

struct Person;

impl Doors for Person {
    fn session<'a>(&'a self, _: &'a Request) -> Reply<'a, String> {
        Box::pin(async { Ok("tester".to_owned()) })
    }
    fn update<'a>(&'a self, _: &'a Request) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// The providers: they answer what the last step `outside` says and remember what they were asked.
#[derive(Default)]
struct Outside {
    says: Mutex<Vec<Value>>,
    asked: Mutex<Vec<Value>>,
    /// Where the `meanwhile` of an answer runs: what the person does while it travels.
    memory: std::sync::OnceLock<hub_store::Database>,
}

impl Outside {
    fn answer(&self, asked: Value) -> Result<WebAnswer, JobFailure> {
        self.asked.lock().unwrap().push(asked);
        let mut says = self.says.lock().unwrap();
        if says.is_empty() {
            return Err(JobFailure::default());
        }
        let next = says.remove(0);
        Ok(WebAnswer {
            status: u16::try_from(next["status"].as_u64().unwrap()).unwrap(),
            headers: Vec::new(),
            body: stringify(&JsValue::from(&next["body"])).into_bytes(),
        })
    }
}

impl Web for Outside {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        let login = request
            .headers
            .iter()
            .find(|(name, _)| *name == "Authorization");
        let login = login.map(|(_, value)| value.clone());
        let form = matches!(request.body, Some(WebBody::Form(_)));
        let body = request.body.map(|body| match body {
            WebBody::Json(body) => body.to_serde(),
            WebBody::Form(fields) => json!(fields),
        });
        let asked = json!({
            "method": request.method,
            "url": request.url,
            "login": login,
            "body": body,
        });
        let meanwhile = self
            .says
            .lock()
            .unwrap()
            .first()
            .and_then(|next| next["meanwhile"].as_str().map(str::to_owned));
        Box::pin(async move {
            if let Some(statement) = meanwhile {
                let work = move |sql: &hub_store::Transaction<'_>| {
                    Ok(sql.query(&statement, &[]).map(|_| ())?)
                };
                write(self.memory.get().unwrap(), work).await.unwrap();
            }
            // Long enough for concurrent renewals to overlap.
            if form {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.answer(asked)
        })
    }
}

/// A job in course that only remembers what it was told.
struct Running {
    cancel: Cancel,
    progress: Mutex<Vec<Value>>,
}

impl JobRun for Running {
    fn progress(&self, value: JsValue) -> Reply<'_, (), JobFailure> {
        self.progress.lock().unwrap().push(value.to_serde());
        Box::pin(async { Ok(()) })
    }
    fn cancel(&self) -> &Cancel {
        &self.cancel
    }
    fn check(&self) -> Result<(), JobFailure> {
        Ok(())
    }
}

struct World {
    calendars: CalendarAvailability,
    connections: Arc<Connections>,
    store: Store,
    google: Arc<GoogleAuth>,
    outside: Arc<Outside>,
    registry: Registry,
    notices: Arc<Notices>,
    switch: Arc<Toggle>,
}

fn open(memory: &Path) -> World {
    let notices = Arc::new(Notices::default());
    let switch = Arc::new(Toggle(AtomicBool::new(true)));
    let store = Store::new(context(memory, switch.clone(), notices.clone()));
    let outside = Arc::new(Outside::default());
    let google = Arc::new(GoogleAuth::new(
        store.context.vault.clone(),
        outside.clone(),
        store.context.clock.clone(),
        REDIRECT.to_owned(),
    ));
    let connections = Arc::new(Connections::new(
        store.clone(),
        google.clone(),
        outside.clone(),
    ));
    let modules: Vec<Arc<dyn Module>> = vec![connections.clone()];
    let signals = notices.clone();
    let wake = move || signals.wake_jobs();
    let records = Arc::new(store.clone());
    World {
        registry: Registry::new(modules, records, switch.clone(), wake).unwrap(),
        connections,
        calendars: CalendarAvailability::new(store.clone(), google.clone(), outside.clone()),
        store,
        google,
        outside,
        notices,
        switch,
    }
}

fn state_of(answer: &Value) -> Value {
    let url = answer["authorization_url"]
        .as_str()
        .or_else(|| answer["body"]["authorization_url"].as_str())
        .unwrap();
    let url = url::Url::parse(url).unwrap();
    let mut pairs = url.query_pairs();
    let state = pairs.find(|(name, _)| name == "state").unwrap().1;
    state.into_owned().into()
}

/// The references of the fixture, as the reference program explains them.
fn fill(answers: &[Value], value: &Value) -> Value {
    let reference = |text: &str| {
        if let Some(name) = text.strip_prefix("@fixture:") {
            return fixtures().join(name).to_str().map(Value::from).unwrap();
        }
        if let Some(step) = text.strip_prefix("@state:") {
            return state_of(&answers[step.parse::<usize>().unwrap()]);
        }
        if let Some(ahead) = text.strip_prefix("@now+") {
            let now = SystemClock.now_ms();
            return Value::from(now + ahead.parse::<i64>().unwrap());
        }
        let mut path = text[1..].split('.');
        let first = &answers[path.next().unwrap().parse::<usize>().unwrap()];
        path.fold(first.clone(), |found, key| found[key].clone())
    };
    match value {
        Value::String(text) if text.starts_with('@') => reference(text),
        Value::String(text) => {
            let mut text = text.clone();
            while let Some(start) = text.find("{@") {
                let end = start + text[start..].find('}').unwrap();
                let found = reference(&text[start + 1..end]);
                text.replace_range(start..=end, found.as_str().unwrap());
            }
            text.into()
        }
        Value::Array(items) => items.iter().map(|item| fill(answers, item)).collect(),
        Value::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), fill(answers, item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn refused(error: ContractError) -> Value {
    match error.status {
        500 => json!({ "refused": [500, "error interno"] }),
        status => json!({ "refused": [status, error.message] }),
    }
}

fn failed(failure: JobFailure) -> Value {
    let error = failure.error.map(|error| *error);
    refused(error.unwrap_or_else(ContractError::internal))
}

async fn route(world: &World, args: &[Value]) -> Value {
    let method = args[0].as_str().unwrap();
    let url = url::Url::parse("http://hub")
        .unwrap()
        .join(args[1].as_str().unwrap())
        .unwrap();
    let parts: Vec<&str> = url.path().split('/').collect();
    let found = world.registry.routes().find_map(|(id, route)| {
        let template: Vec<&str> = route.path.split('/').collect();
        let mut params = Vec::new();
        let matched = route.method == method
            && template.len() == parts.len()
            && template
                .iter()
                .zip(&parts)
                .all(|(name, part)| match name.strip_prefix(':') {
                    Some(name) => {
                        params.push((name.to_owned(), (*part).to_owned()));
                        true
                    }
                    None => name == part,
                });
        matched.then_some((id, params))
    });
    let (id, params) = found.unwrap();
    let query = url
        .query_pairs()
        .map(|(name, value)| (name.as_ref().into(), JsValue::String(value.as_ref().into())))
        .collect();
    let request = Request {
        params,
        query: JsValue::Object(query),
        headers: Vec::new(),
        body: args.get(2).map(JsValue::from),
        actor: None,
        cancel: Cancel::never(),
    };
    match world.registry.handle(id, request, &Person).await {
        Err(error) => refused(error),
        Ok(answer) => match answer.body {
            Body::Bytes(html) => {
                let header = |name: &str| {
                    let found = answer.headers.iter().find(|(key, _)| *key == name);
                    found.map(|(_, value)| value.clone())
                };
                json!({
                    "status": answer.status,
                    "type": header("Content-Type"),
                    "cache": header("Cache-Control"),
                    "html": String::from_utf8(html).unwrap(),
                })
            }
            Body::Json(body) if answer.status >= 400 => {
                json!({ "refused": [answer.status, body.to_serde()["detail"]] })
            }
            Body::Json(body) => json!({ "status": answer.status, "body": body.to_serde() }),
            body => panic!("{body:?}"),
        },
    }
}

async fn run(world: &World, step: &str, args: &[Value]) -> Value {
    let text = |at: usize| args.get(at).and_then(Value::as_str);
    match step {
        "call" => {
            let call = Call {
                operation: text(0).unwrap().to_owned(),
                raw: args.get(1).map(JsValue::from),
                input: Value::Null,
                caller: Caller {
                    actor: "tester".to_owned(),
                    agent: None,
                },
                scope: Scope::default(),
                cancel: Cancel::never(),
            };
            match world.registry.call(call).await {
                Ok(answer) => answer.to_serde(),
                Err(error) => refused(error),
            }
        }
        "route" => route(world, args).await,
        "token" => match world.google.token(text(0).unwrap(), text(1)).await {
            Ok(token) => token.expose().as_str().into(),
            Err(error) => refused(error.into()),
        },
        "tokens" => {
            let id = text(0).unwrap();
            let one = || async {
                match world.google.token(id, None).await {
                    Ok(token) => Value::from(token.expose().as_str()),
                    Err(error) => refused(error.into()),
                }
            };
            assert_eq!(args[1], 3);
            let (a, b, c) = tokio::join!(one(), one(), one());
            json!([a, b, c])
        }
        "pages" => {
            let http = ProviderHttp::new(world.outside.clone(), Cancel::never());
            let bearer = GoogleBearer {
                google: &world.google,
                connector: text(1).unwrap(),
            };
            let field = match text(2).unwrap() {
                "items" => "items",
                other => panic!("{other}"),
            };
            let mut pages = Pages::new(&http, text(0).unwrap(), Login::Bearer(&bearer), field);
            let mut rows = Vec::new();
            loop {
                match pages.next().await {
                    Ok(Some(page)) => rows.extend(page.iter().map(JsValue::to_serde)),
                    Ok(None) => return json!({ "rows": rows }),
                    Err(failure) => {
                        let mut told = Map::from_iter([("rows".to_owned(), rows.into())]);
                        told.extend(failed(failure).as_object().unwrap().clone());
                        return told.into();
                    }
                }
            }
        }
        "job" => {
            let mut payload = json!({ "connector_id": args[0] });
            let mut kind = "sync".to_owned();
            if let Some(extra) = args.get(1).and_then(Value::as_object) {
                let mut extra = extra.clone();
                if let Some(asked) = extra.remove("kind") {
                    asked.as_str().unwrap().clone_into(&mut kind);
                }
                payload.as_object_mut().unwrap().extend(extra);
            }
            let job = Job {
                id: "job".to_owned(),
                kind,
                payload: JsValue::from(&payload),
                attempts: 1,
                max_attempts: 5,
            };
            let running = Running {
                cancel: Cancel::never(),
                progress: Mutex::default(),
            };
            let done = world.connections.run_job(&job, &running).await;
            let mut told = match done {
                Ok(_) => json!({}),
                Err(failure) => failed(failure),
            };
            told["progress"] = running.progress.into_inner().unwrap().into();
            told
        }
        "window" => {
            let window = world.calendars.read(args[0].as_i64().unwrap()).await;
            match window {
                Err(error) => refused(error.into()),
                Ok(window) => {
                    let slots: Vec<Value> = window.slots.iter().map(JsValue::to_serde).collect();
                    let mut told = json!({ "slots": slots, "calendars": window.calendars });
                    if window.unverified {
                        told["unverified"] = true.into();
                    }
                    told
                }
            }
        }
        "schedule" => {
            let next = world.connections.schedule().await.unwrap();
            minutes_ahead(next)
        }
        "enabled" => {
            world.switch.0.store(args[0] == true, Ordering::SeqCst);
            Value::Null
        }
        "sql" => {
            let query = text(0).unwrap().to_owned();
            let work =
                move |sql: &hub_store::Transaction<'_>| Ok(sql.query(&query, &[]).map(|_| ())?);
            write(&world.store.context.db, work).await.unwrap();
            Value::Null
        }
        "outside" => {
            *world.outside.says.lock().unwrap() = args[0]["web"].as_array().unwrap().clone();
            Value::Null
        }
        "asked" => std::mem::take(&mut *world.outside.asked.lock().unwrap()).into(),
        "secret" => {
            let secret = Secret::new(JsValue::from(&args[1]));
            world
                .store
                .context
                .vault
                .save(text(0).unwrap(), &secret)
                .unwrap();
            Value::Null
        }
        other => panic!("{other}"),
    }
}

/// The next instant of interest in minutes from now; one that already passed is zero.
fn minutes_ahead(next: Option<i64>) -> Value {
    let now = SystemClock.now_ms();
    next.map_or(Value::Null, |at| {
        ((at - now).max(0) + 30_000).div_euclid(60_000).into()
    })
}

const MAIL_ORIGINALS: &str = "SELECT v.original_path FROM versions v JOIN sources s ON s.id=v.source_id WHERE s.external_id LIKE 'gmail:%' ORDER BY v.rowid";

const LINKS: &str = "SELECT f.title AS source,t.title AS target,l.type,l.data FROM links l JOIN entities f ON f.id=l.from_id JOIN entities t ON t.id=l.to_id ORDER BY 1,2,3";

/// A time of the run as its distance in days, which the windows of a sync are made of.
fn days_away(time: &str) -> String {
    let at = hub_js::parse_date(&time.replace("%3A", ":")).unwrap();
    let days = (at - SystemClock.now_ms() + 43_200_000).div_euclid(86_400_000);
    format!("<time {days}>")
}

/// Ids, times and random values by their order of appearance. The times of the fixture are of 2025.
struct Names {
    ids: Regex,
    masked: [(Regex, &'static str); 6],
    seen: HashMap<String, usize>,
}

impl Names {
    fn new() -> Self {
        let regex = |pattern: &str| Regex::new(pattern).unwrap();
        Self {
            ids: regex("[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"),
            masked: [
                (regex("20(?!25)\\d\\d-\\d\\d-\\d\\dT[\\d:.]+Z"), "<time>"),
                (
                    regex("20(?!25)\\d\\d-\\d\\d-\\d\\dT\\d\\d%3A\\d\\d%3A[\\d.]+Z"),
                    "<time>",
                ),
                (
                    regex("(?<=(?:state|code_challenge)=)[A-Za-z0-9_-]{43}"),
                    "<random>",
                ),
                (
                    regex("(?<=\"code_verifier\",\")[A-Za-z0-9_-]{64}"),
                    "<verifier>",
                ),
                // The expiry of a token counts from the clock of each run.
                (regex("(?<=expires_at\\\\?\":)1[6-9]\\d{11}"), "<expiry>"),
                // Seconds since the epoch of the present, as Slack takes them.
                (
                    regex("(?<![\\da-f.-])1(?:79|8\\d)\\d{7}(?:\\.\\d+)?(?![\\da-f-])"),
                    "<seconds>",
                ),
            ],
            seen: HashMap::new(),
        }
    }

    fn replace(&mut self, value: &Value) -> String {
        let mut text = stringify(&JsValue::from(value));
        for (pattern, mask) in &self.masked {
            let found: Vec<_> = pattern
                .find_iter(&text)
                .map(|found| found.range())
                .collect();
            for range in found.into_iter().rev() {
                let shown = match *mask {
                    "<time>" => days_away(&text[range.clone()]),
                    mask => mask.to_owned(),
                };
                text.replace_range(range, &shown);
            }
        }
        let mut replaced = String::new();
        let mut last = 0;
        for found in self.ids.find_iter(&text) {
            let next = self.seen.len();
            let name = self
                .seen
                .entry(text[found.range()].to_owned())
                .or_insert(next);
            replaced += &text[last..found.start()];
            replaced += &format!("<{name}>");
            last = found.end();
        }
        replaced + &text[last..]
    }
}

/// Both from a little before their first difference.
fn apart(ours: &str, theirs: &str) -> String {
    let both = ours.chars().zip(theirs.chars());
    let start = both.take_while(|(a, b)| a == b).count().saturating_sub(80);
    let part = |text: &str| text.chars().skip(start).take(400).collect::<String>();
    format!("  here  {}\n  1.0.3 {}", part(ours), part(theirs))
}

#[tokio::test]
async fn the_same_steps_leave_the_same_sources_as_1_0_3() {
    let id = std::process::id();
    let directory = std::env::temp_dir().join(format!("hub-memory-connectors-{id}"));
    let (theirs, ours) = (directory.join("theirs"), directory.join("ours"));
    for memory in [&theirs, &ours] {
        std::fs::create_dir_all(memory).unwrap();
    }
    let file = fixtures().join("connectors-steps.json");
    let fixture: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("connectors-reference.mjs"))
        .args([&theirs, &file])
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();

    let world = open(&ours);
    let (mut left, mut right) = (Names::new(), Names::new());
    let (mut answers, mut different) = (Vec::new(), Vec::new());
    for (at, step) in fixture.iter().enumerate() {
        tokio::time::sleep(Duration::from_millis(2)).await;
        let step = step.as_array().unwrap();
        let args: Vec<Value> = step[1..].iter().map(|arg| fill(&answers, arg)).collect();
        world.notices.take();
        let answer = run(&world, step[0].as_str().unwrap(), &args).await;
        let (mine, reference) = (
            left.replace(&answer),
            right.replace(&expected["answers"][at]),
        );
        if mine != reference {
            different.push(format!("{at} {step:?}\n{}", apart(&mine, &reference)));
        }
        answers.push(answer);
        let (mine, reference) = (world.notices.take(), &expected["notices"][at]);
        if (0..2).any(|notice| mine[notice] != (reference[notice] == true)) {
            different.push(format!("{at} {step:?}\n  notices {mine:?} and {reference}"));
        }
    }
    for table in TABLES {
        let filter = if table == "settings" {
            "key='jira'"
        } else {
            "1"
        };
        // A merge of people writes its links again in an order of its own.
        let query = match table {
            "links" => LINKS.to_owned(),
            table => format!("SELECT * FROM {table} WHERE {filter} ORDER BY rowid"),
        };
        let rows = world.store.context.db.query(query, vec![]).await.unwrap();
        let mine = left.replace(&jsons(&rows).unwrap().to_serde());
        let reference = right.replace(&expected["tables"][table]);
        if mine != reference {
            different.push(format!("{table}\n{}", apart(&mine, &reference)));
        }
    }
    let mut secrets: Vec<String> = std::fs::read_dir(ours.join("secrets"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    secrets.sort();
    let mine = left.replace(&json!(secrets));
    let reference = right.replace(&expected["secrets"]);
    if mine != reference {
        different.push(format!("secrets\n{}", apart(&mine, &reference)));
    }
    // Hashes cover ids of each run: what is stored of each mail is compared instead.
    let rows = world
        .store
        .context
        .db
        .query(MAIL_ORIGINALS.to_owned(), vec![])
        .await
        .unwrap();
    let originals: Vec<Value> = jsons(&rows)
        .unwrap()
        .to_serde()
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let file = ours
                .join("originals")
                .join(row["original_path"].as_str().unwrap());
            serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
        })
        .collect();
    let (mine, reference) = (
        left.replace(&json!(originals)),
        right.replace(&expected["originals"]),
    );
    if mine != reference {
        different.push(format!("originals\n{}", apart(&mine, &reference)));
    }
    assert!(different.is_empty(), "{}", different.join("\n"));
    world.store.context.db.close();
    std::fs::remove_dir_all(directory).unwrap();
}

/// Cases where this crate departs from 1.0.3 on purpose, so there is nothing to compare them with:
/// a mail cut halfway, an attachment Gmail no longer has, secrets outside the usual places, and the
/// malformed mail the import has to survive.
#[tokio::test(flavor = "multi_thread")]
async fn mail_is_finished_after_a_cut_and_keeps_no_secret() {
    let root = std::env::temp_dir().join(format!("hub-mail-{}", uuid::Uuid::new_v4()));
    let memory = root.join("memory");
    std::fs::create_dir_all(&memory).unwrap();
    let world = open(&memory);
    let db = world.store.context.db.clone();
    assert!(world.outside.memory.set(db).is_ok());
    let added = run(
        &world,
        "call",
        &[
            json!("save_connector"),
            json!({ "provider": "google", "name": "Correo", "enabled": true,
                    "config": { "calendar_enabled": false, "meet_enabled": false } }),
        ],
    )
    .await;
    let connector = added["id"].clone();
    let token = json!({ "refresh_token": "synthetic-refresh", "access_token": "mail",
        "scope": "https://www.googleapis.com/auth/gmail.readonly", "expires_at": 4_102_444_800_000_u64 });
    run(&world, "secret", &[connector.clone(), token]).await;

    let data = |text: &str| url_safe(text.as_bytes());
    let ok = |body: Value| json!({ "status": 200, "body": body });
    let attached = |name: &str, id: &str| {
        json!({ "mimeType": "text/plain", "filename": name, "headers": [],
                "body": { "attachmentId": id, "size": 40 } })
    };
    let message = |id: &str, subject: &str, mime: &str, body: &str, files: Vec<Value>| {
        let mut parts = vec![json!({ "mimeType": mime, "filename": "", "headers": [],
                                     "body": { "data": data(body), "size": body.len() } })];
        parts.extend(files);
        ok(
            json!({ "id": id, "labelIds": ["INBOX"], "internalDate": "1746090000000",
                   "payload": { "mimeType": "multipart/mixed", "filename": "", "body": {},
                                "headers": [{ "name": "From", "value": "bob@example.test" },
                                            { "name": "Subject", "value": subject }],
                                "parts": parts } }),
        )
    };
    let profile = ok(json!({ "emailAddress": "ana@example.test", "historyId": "1" }));
    let listed = |id: &str| ok(json!({ "messages": [{ "id": id }] }));

    let secrets = [
        "Sub1ect!secret",
        "N4me!secret",
        "J50n!secret",
        "abcd1234abcd1234abcd",
        "ab1🔑x",
    ];
    let body = format!(
        "{{\"password\": \"{}\"}}\nclave: {}\n-----BEGIN RSA PRIVATE KEY-----\n{}\nfin",
        secrets[2], secrets[4], secrets[3]
    );
    let first = message(
        "m1",
        &format!("token: {}", secrets[0]),
        "text/plain",
        &body,
        vec![
            attached(&format!("clave={}.txt", secrets[1]), "a1"),
            attached("gone.txt", "a2"),
        ],
    );
    let says = [
        profile.clone(),
        profile,
        listed("m1"),
        first,
        ok(json!({ "data": data(&format!("{{'api_key': '{}'}}", secrets[2])) })),
        json!({ "status": 404, "body": {} }),
    ];
    run(&world, "outside", &[json!({ "web": says })]).await;
    let done = run(
        &world,
        "job",
        &[connector.clone(), json!({ "kind": "gmail" })],
    )
    .await;
    assert!(done.get("refused").is_none(), "{done}");
    let stored = dump(&world).await;
    assert!(stored.contains("skipped_missing"), "{stored}");
    for secret in secrets {
        assert!(!stored.contains(secret), "{secret} in {stored}");
    }

    // The mail is stored and the job dies before its attachment is.
    let cut = "CREATE TRIGGER cut BEFORE INSERT ON entities WHEN NEW.kind='document' \
               BEGIN SELECT RAISE(ABORT,'cut'); END";
    run(&world, "sql", &[json!(cut)]).await;
    let nested = format!(
        "{}a < b <div {}<p>hola</p>{}",
        "<blockquote>".repeat(3000),
        "a < b ".repeat(3000),
        "</blockquote>".repeat(3000)
    );
    let second = || {
        message(
            "m2",
            "Plan",
            "text/html",
            &format!("<p>arriba</p>{nested}"),
            vec![attached("kept.txt", "a3")],
        )
    };
    let history = ok(
        json!({ "history": [{ "messagesAdded": [{ "message": { "id": "m2" } }] }],
                             "historyId": "2" }),
    );
    let content = ok(json!({ "data": data("contenido del adjunto") }));
    let says = [history, second(), content.clone()];
    run(&world, "outside", &[json!({ "web": says })]).await;
    let cut = run(
        &world,
        "job",
        &[connector.clone(), json!({ "kind": "gmail" })],
    )
    .await;
    assert!(cut.get("refused").is_some(), "{cut}");
    assert!(dump(&world).await.contains("gmail_pending:"));

    // No listing names the mail again: it is taken up by itself.
    run(&world, "sql", &[json!("DROP TRIGGER cut")]).await;
    let says = [
        ok(json!({ "history": [], "historyId": "3" })),
        second(),
        content,
    ];
    run(&world, "outside", &[json!({ "web": says })]).await;
    let done = run(
        &world,
        "job",
        &[connector.clone(), json!({ "kind": "gmail" })],
    )
    .await;
    assert!(done.get("refused").is_none(), "{done}");
    let stored = dump(&world).await;
    assert!(stored.contains("contenido del adjunto"), "{stored}");
    assert!(stored.contains("arriba"), "{stored}");
    assert!(!stored.contains("gmail_pending:"), "{stored}");
    let links = rows(
        &world,
        "SELECT count(*) AS total FROM links WHERE type='email_attachment'",
    )
    .await;
    assert_eq!(links[0]["total"], 2);

    // A mail cut at its second attachment, resumed after the person did something about the first.
    let two = |id: &str| {
        let files = vec![
            attached(&format!("{id}-uno.txt"), "b1"),
            attached(&format!("{id}-dos.txt"), "b2"),
        ];
        message(id, id, "text/plain", "hola", files)
    };
    let first_of = |id: &str| ok(json!({ "data": data(&format!("primero de {id}")) }));
    let second_of = |id: &str| ok(json!({ "data": data(&format!("segundo de {id}")) }));
    for (id, removed) in [
        (
            "m3",
            "DELETE FROM links WHERE type='email_attachment' AND from_id IN \
                (SELECT id FROM entities WHERE title='m3-uno.txt')",
        ),
        ("m4", "DELETE FROM entities WHERE title='m4-uno.txt'"),
        ("m5", ""),
    ] {
        let cut = format!(
            "CREATE TRIGGER cut BEFORE INSERT ON entities WHEN NEW.title='{id}-dos.txt' \
             BEGIN SELECT RAISE(ABORT,'cut'); END"
        );
        run(&world, "sql", &[json!(cut)]).await;
        let history = ok(
            json!({ "history": [{ "messagesAdded": [{ "message": { "id": id } }] }],
                                 "historyId": "4" }),
        );
        let says = [history, two(id), first_of(id), second_of(id)];
        run(&world, "outside", &[json!({ "web": says })]).await;
        let job = [connector.clone(), json!({ "kind": "gmail" })];
        let cut = run(&world, "job", &job).await;
        assert!(cut.get("refused").is_some(), "{cut}");
        run(&world, "sql", &[json!("DROP TRIGGER cut")]).await;
        if !removed.is_empty() {
            run(&world, "sql", &[json!(removed)]).await;
        }
        let mut download = second_of(id);
        if id == "m5" {
            download["meanwhile"] = json!("DELETE FROM sources WHERE external_id='gmail:m5'");
        }
        // The mail of m4 is named again by the history; the others are taken up by themselves.
        let named = match id {
            "m4" => json!([{ "messagesAdded": [{ "message": { "id": id } }] }]),
            _ => json!([]),
        };
        let again = ok(json!({ "history": named, "historyId": "5" }));
        let says = [again, two(id), first_of(id), download];
        run(&world, "outside", &[json!({ "web": says })]).await;
        let done = run(&world, "job", &job).await;
        assert!(done.get("refused").is_none(), "{done}");
    }
    // A document stored whose link was never made, then removed; and a mail removed while its
    // attachments are being stored.
    let link_cut = "CREATE TRIGGER cut BEFORE INSERT ON links WHEN NEW.type='email_attachment' \
                    BEGIN SELECT RAISE(ABORT,'cut'); END";
    let gone = "CREATE TRIGGER gone AFTER INSERT ON entities WHEN NEW.title='m7-uno.txt' BEGIN \
                DELETE FROM sources WHERE external_id='gmail:m7'; END";
    for (id, trigger) in [("m6", link_cut), ("m7", gone)] {
        run(&world, "sql", &[json!(trigger)]).await;
        let history = ok(
            json!({ "history": [{ "messagesAdded": [{ "message": { "id": id } }] }],
                                 "historyId": "6" }),
        );
        let says = [history, two(id), first_of(id), second_of(id)];
        run(&world, "outside", &[json!({ "web": says })]).await;
        let job = [connector.clone(), json!({ "kind": "gmail" })];
        let done = run(&world, "job", &job).await;
        if id == "m6" {
            assert!(done.get("refused").is_some(), "{done}");
            run(&world, "sql", &[json!("DROP TRIGGER cut")]).await;
            let removed = "DELETE FROM entities WHERE title='m6-uno.txt'";
            run(&world, "sql", &[json!(removed)]).await;
            let empty = ok(json!({ "history": [], "historyId": "7" }));
            let says = [empty, two(id), first_of(id), second_of(id)];
            run(&world, "outside", &[json!({ "web": says })]).await;
            let done = run(&world, "job", &job).await;
            assert!(done.get("refused").is_none(), "{done}");
        } else {
            assert!(done.get("refused").is_none(), "{done}");
        }
    }
    let count = |query: &'static str| {
        let db = world.store.context.db.clone();
        async move {
            let rows = hub_memory::sql::read(&db, move |sql| Ok(sql.query(query, &[])?.len()));
            rows.await.unwrap()
        }
    };
    let linked = "SELECT 1 FROM links l JOIN entities e ON e.id=l.from_id WHERE \
                  l.type='email_attachment' AND e.title=";
    let of = |title: &str| Box::leak(format!("{linked}'{title}'").into_boxed_str());
    assert_eq!(count(of("m3-uno.txt")).await, 0);
    assert_eq!(count(of("m3-dos.txt")).await, 1);
    let removed = "SELECT 1 FROM entities WHERE title='m4-uno.txt'";
    assert_eq!(count(removed).await, 0);
    assert_eq!(count(of("m4-dos.txt")).await, 1);
    let late = "SELECT 1 FROM entities WHERE title='m5-dos.txt'";
    assert_eq!(count(late).await, 0);
    let removed = "SELECT 1 FROM entities WHERE title='m6-uno.txt'";
    assert_eq!(count(removed).await, 0);
    assert_eq!(count(of("m6-dos.txt")).await, 1);
    let late = "SELECT 1 FROM entities WHERE title='m7-dos.txt'";
    assert_eq!(count(late).await, 0);
    let halfway = "SELECT 1 FROM settings WHERE key LIKE 'gmail_pending:%'";
    assert_eq!(count(halfway).await, 0);
    // A mail that fails every time is left out after five attempts and the mailbox goes on.
    let job = [connector.clone(), json!({ "kind": "gmail" })];
    let naming = |ids: &[&str]| {
        let added: Vec<Value> = ids
            .iter()
            .map(|id| json!({ "messagesAdded": [{ "message": { "id": id } }] }))
            .collect();
        ok(json!({ "history": added, "historyId": "8" }))
    };
    let plain = |id: &str| message(id, id, "text/plain", "hola", Vec::new());
    let earlier: Vec<Value> = (0..20)
        .map(|n| json!({ "id": format!("old{n}") }))
        .collect();
    let seeded = format!(
        "INSERT INTO settings(key,value) VALUES('gmail_omitted:{}','{}')",
        connector.as_str().unwrap(),
        Value::from(earlier)
    );
    run(&world, "sql", &[json!(seeded)]).await;
    let cut = "CREATE TRIGGER cut BEFORE INSERT ON sources WHEN NEW.external_id='gmail:n1' \
               BEGIN SELECT RAISE(ABORT,'cut'); END";
    run(&world, "sql", &[json!(cut)]).await;
    // The mail itself cannot be stored, then its body is gone.
    let gone = || {
        ok(
            json!({ "id": "n3", "labelIds": ["INBOX"], "internalDate": "1746090000000",
            "payload": { "mimeType": "text/plain", "filename": "", "headers": [],
                         "body": { "attachmentId": "b9", "size": 4 } } }),
        )
    };
    let missing = json!({ "status": 404, "body": {} });
    for (id, after, answers) in [
        ("n1", "n2", vec![plain("n1")]),
        ("n3", "n4", vec![gone(), missing]),
    ] {
        for attempt in 1..=5 {
            let mut says = vec![naming(&[id, after])];
            says.extend(answers.clone());
            if attempt == 5 {
                says.push(plain(after));
            }
            run(&world, "outside", &[json!({ "web": says })]).await;
            let done = run(&world, "job", &job).await;
            assert_eq!(done.get("refused").is_some(), attempt < 5, "{id} {done}");
            // A body that is gone does not make the history look expired.
            assert!(!done.to_string().contains("historial"), "{done}");
        }
    }
    run(&world, "sql", &[json!("DROP TRIGGER cut")]).await;
    // An attachment Gmail never serves, and a stored mail whose attachment is never filed.
    let broken = json!({ "status": 500, "body": {} });
    let cut = "CREATE TRIGGER cut BEFORE INSERT ON entities WHEN NEW.title='n5-uno.txt' \
               BEGIN SELECT RAISE(ABORT,'cut'); END";
    run(&world, "sql", &[json!(cut)]).await;
    for (id, answers) in [
        ("n8", vec![two("n8"), broken]),
        ("n5", vec![two("n5"), first_of("n5"), second_of("n5")]),
    ] {
        for attempt in 1..=5 {
            let mut says = vec![naming(&[id])];
            says.extend(answers.clone());
            run(&world, "outside", &[json!({ "web": says })]).await;
            let done = run(&world, "job", &job).await;
            assert_eq!(done.get("refused").is_some(), attempt < 5, "{id} {done}");
        }
    }
    run(&world, "sql", &[json!("DROP TRIGGER cut")]).await;
    // What is about the account or its quota does not count against the mail.
    for status in [401, 403, 429] {
        let answer = json!({ "status": status, "body": {} });
        let mut says = vec![naming(&["n7"]), two("n7")];
        says.extend(std::iter::repeat_n(answer, 3));
        run(&world, "outside", &[json!({ "web": says })]).await;
        let done = run(&world, "job", &job).await;
        assert!(done.get("refused").is_some(), "{status} {done}");
        assert_eq!(count(halfway).await, 0, "{status}");
    }
    // A cut during the last attempt leaves a mark no listing names again.
    let spent = format!(
        "INSERT INTO settings(key,value) VALUES('gmail_pending:{}:n6','{{\"tries\":5,\"done\":[]}}')",
        connector.as_str().unwrap()
    );
    run(&world, "sql", &[json!(spent)]).await;
    // Those left out are not asked for when they are named again.
    run(
        &world,
        "outside",
        &[json!({ "web": [naming(&["n1", "n3"])] })],
    )
    .await;
    let done = run(&world, "job", &job).await;
    assert!(done.get("refused").is_none(), "{done}");
    assert_eq!(count(halfway).await, 0);
    assert_eq!(
        count("SELECT 1 FROM sources WHERE external_id IN ('gmail:n1','gmail:n3')").await,
        0
    );
    assert_eq!(
        count("SELECT 1 FROM sources WHERE external_id IN ('gmail:n2','gmail:n4')").await,
        2
    );
    let listed = run(&world, "call", &[json!("list_connectors"), json!({})]).await;
    let shown = listed.to_string();
    let omitted: Vec<(String, bool)> = find(&listed, "gmail_omitted")
        .unwrap_or_else(|| panic!("{shown}"))
        .as_array()
        .unwrap()
        .iter()
        .map(|one| {
            let id = one["id"].as_str().unwrap().to_owned();
            (id, one["stored"].as_bool().unwrap_or_default())
        })
        .collect();
    assert_eq!(omitted.len(), 20, "{shown}");
    assert_eq!(omitted[0].0, "old5", "{shown}");
    let last = [
        ("n1", false),
        ("n3", false),
        ("n8", false),
        ("n5", true),
        ("n6", false),
    ];
    let last = last.map(|(id, stored)| (id.to_owned(), stored));
    assert_eq!(omitted[15..], last, "{shown}");
    // All of them are stored, and a mail Gmail never serves is left out as well.
    let all = "SELECT 1 FROM settings s,json_each(s.value) WHERE s.key LIKE 'gmail_omitted:%'";
    assert_eq!(count(all).await, 25);
    for attempt in 1..=5 {
        let unserved = json!({ "status": 400, "body": {} });
        let says = json!({ "web": [naming(&["n9"]), unserved] });
        run(&world, "outside", &[says]).await;
        let done = run(&world, "job", &job).await;
        assert_eq!(done.get("refused").is_some(), attempt < 5, "{done}");
    }
    assert_eq!(count(all).await, 26);

    // Windows does not remove a file that is open.
    world.store.context.db.close();
    std::fs::remove_dir_all(root).unwrap();
}

fn url_safe(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

async fn rows(world: &World, query: &'static str) -> Vec<Value> {
    let found = world
        .store
        .read(move |sql| jsons(&sql.query(query, &[])?))
        .await
        .unwrap();
    found.to_serde().as_array().unwrap().clone()
}

/// Everything a secret could have been kept in.
async fn dump(world: &World) -> String {
    let mut all = String::new();
    for query in [
        "SELECT * FROM entities",
        "SELECT * FROM sources",
        "SELECT * FROM versions",
        "SELECT * FROM fragments",
        "SELECT * FROM settings WHERE key LIKE 'gmail%'",
    ] {
        all += &Value::from(rows(world, query).await).to_string();
    }
    let originals = world.store.context.directory.join("originals");
    for entry in std::fs::read_dir(originals).unwrap() {
        let original = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        all += &original;
        // The content of an attachment is kept in base64.
        let parsed: Value = serde_json::from_str(&original).unwrap();
        if let Some(data) = parsed["original"]["data_base64"].as_str() {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap();
            all += &String::from_utf8_lossy(&bytes);
        }
    }
    all
}

/// The value of the first field with that name, at any depth.
fn find<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    match value {
        Value::Object(fields) => fields
            .get(name)
            .or_else(|| fields.values().find_map(|value| find(value, name))),
        Value::Array(items) => items.iter().find_map(|value| find(value, name)),
        _ => None,
    }
}

/// A key without its closing line is cut at its last line, and a text that only repeats first
/// lines is read once.
#[test]
fn private_keys_are_cut_without_taking_what_follows() {
    let key = "-----BEGIN PRIVATE KEY-----";
    let end = "-----END PRIVATE KEY-----";
    let line = "MIIEvQIBADANBgkqhkiG9w0BAQEF";
    let cut = |text: &str| hub_memory::redact::mail(text).0;
    let removed = cut("x");
    assert_eq!(removed, "x");
    let marker = cut(&format!("{key}\n{line}\n{end}"));
    for (text, left) in [
        (format!("{key}\n{line}\nSaludos\nJuan"), "\nSaludos\nJuan"),
        (format!("{key}\n{line}\nJuan"), "\nJuan"),
        (format!("{key}\n{line}\nab1/\n"), "\n"),
        (format!("{key}\n{line}\nQUJD+w==\nJuan"), "\nJuan"),
        (format!("{key}\n{line}\n\nab12"), "\n\nab12"),
        (format!("{key}\n{line}\nab1c2"), "\nab1c2"),
        (
            format!("{key}\nx\n{end} y {key}\nz\n{end}."),
            " y REDACTED.",
        ),
    ] {
        let expected = format!("{marker}{left}").replace("REDACTED", &marker);
        assert_eq!(cut(&text), expected, "{text}");
    }
    // A first line inside a key already replaced, and a closing line that shares its dashes.
    let inner = format!("{key}\n{key}\nx\n{end}\n{end}");
    assert_eq!(cut(&inner), format!("{marker}\n{end}"));
    let shared = format!("{key}END PRIVATE KEY-----");
    assert_eq!(cut(&shared), shared);
    let repeated = format!("{key}\n").repeat(10_000);
    let started = std::time::Instant::now();
    assert_eq!(cut(&repeated), repeated);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}
