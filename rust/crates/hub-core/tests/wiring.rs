//! The effects wired for the schedules behave as those of 1.0.3 over the same memory database and
//! the same steps of the person and of the clock. Needs `node` and the compiled packages. Every
//! account, ticket and address is invented.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hub_contracts::modules::ModuleId;
use hub_core::effects::executor::{
    ActionContext, Adapter, Outcome, REJECTED, SUCCEEDED, UNCERTAIN,
};
use hub_core::effects::review::ReviewError;
use hub_core::effects::tools::{EffectServers, EffectTools, ToolFailure};
use hub_core::effects::wiring::{CoreEffects, Parts};
use hub_gateway::runtime::{CallResult, CallTrace};
use hub_js::{JsValue, iso_string, stringify};
use hub_memory::connectors::google_auth::GoogleAuth;
use hub_memory::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
use hub_memory::decisions::routes::{DecisionEffects, DeliveryChange};
use hub_memory::log::Log;
use hub_memory::schedules::contract::{
    AttentionLine, Availability, DecisionRequest, DeliveryReceipt, Effects, Refusal,
};
use hub_memory::schedules::store::Ledger;
use hub_memory::store::Store;
use hub_memory::{
    Clock as _, Context, Host, JobFailure, Reply, Signals, Switches, SystemClock, sql,
};
use hub_store::vault::Vault;
use hub_store::{Cell, Database, DatabaseOptions};
use serde_json::{Value, json};

#[derive(Default)]
struct Outside {
    web: Mutex<Vec<Value>>,
    log: Mutex<Vec<Value>>,
    off: Mutex<Vec<String>>,
    automations: AtomicBool,
    approved: AtomicBool,
    code: Mutex<String>,
}

impl Outside {
    fn note(&self, entry: Value) {
        self.log.lock().unwrap().push(entry);
    }
}

struct Toggles(Arc<Outside>);

impl Switches for Toggles {
    fn enabled(&self, module: ModuleId) -> bool {
        let name = serde_json::to_value(module).unwrap();
        let off = self.0.off.lock().unwrap();
        !off.iter().any(|one| name == one.as_str())
    }
    fn collaboration(&self) -> bool {
        true
    }
}

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

fn mail(raw: &str) -> String {
    let message = String::from_utf8(URL_SAFE_NO_PAD.decode(raw).unwrap()).unwrap();
    let part = message
        .split("Content-Transfer-Encoding: base64\r\n\r\n")
        .nth(1);
    let part = part.unwrap().split("\r\n--").next().unwrap();
    let part: String = part.split_whitespace().collect();
    String::from_utf8(STANDARD.decode(part).unwrap()).unwrap()
}

struct Fake(Arc<Outside>);

impl Web for Fake {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        let mut entry = vec![json!("web"), json!(request.method), json!(request.url)];
        if let Some(WebBody::Json(body)) = request.body {
            entry.push(json!(mail(body.to_serde()["raw"].as_str().unwrap())));
        }
        self.0.note(Value::from(entry));
        let mut web = self.0.web.lock().unwrap();
        let next = (!web.is_empty()).then(|| web.remove(0));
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

/// The server of Slack of a case that has one; it replies with the code it was sent.
struct Servers {
    outside: Arc<Outside>,
    slack: bool,
}

impl EffectServers for Servers {
    fn candidates(&self, _: &[&str]) -> Vec<String> {
        self.slack.then(|| "slack".to_owned()).into_iter().collect()
    }
    fn published(&self, _: &[&str]) -> bool {
        self.slack
    }
    fn for_server(&self, _: &str, _: CallTrace) -> Arc<dyn EffectTools> {
        Arc::new(Slack(self.outside.clone()))
    }
}

struct Slack(Arc<Outside>);

impl EffectTools for Slack {
    fn enabled(&self, _: &str) -> bool {
        true
    }
    fn call<'a>(&'a self, name: &'a str, arguments: JsValue) -> Reply<'a, CallResult, ToolFailure> {
        self.0.note(json!(["call", name]));
        let answer = match name {
            "slack_read_user_profile" => {
                let user = json!({ "user": { "id": "U0AAAAAAA", "team_id": "T1" } });
                let block = json!({ "type": "text", "text": user.to_string() });
                CallResult {
                    content: vec![JsValue::from(&block)],
                    is_error: false,
                    structured_content: None,
                }
            }
            "slack_send_message" => {
                let pattern = "[2-9A-HJ-NP-TV-Z]{4}-[2-9A-HJ-NP-TV-Z]{4}";
                let sent = stringify(&arguments);
                let pattern = regress::Regex::new(pattern).unwrap();
                let code = pattern.find(&sent).unwrap().range();
                sent[code].clone_into(&mut self.0.code.lock().unwrap());
                structured(&json!({ "ts": "1700000000.000100", "channel": "D0BBBBBBB" }))
            }
            _ => {
                let code = self.0.code.lock().unwrap().clone();
                structured(&json!({ "messages": [{ "ts": "1700000000.000200",
                    "thread_ts": "1700000000.000100", "user": "U0AAAAAAA", "team": "T1",
                    "text": format!("{code} ok") }] }))
            }
        };
        Box::pin(async move { Ok(answer) })
    }
}

fn structured(content: &Value) -> CallResult {
    CallResult {
        content: Vec::new(),
        is_error: false,
        structured_content: Some(JsValue::from(content)),
    }
}

/// Carries out what the effect of the item asks for.
struct Scripted(Arc<Outside>);

impl Adapter for Scripted {
    fn kind(&self) -> &'static str {
        "jira_worklog"
    }
    fn tools(&self) -> &'static [&'static str] {
        &[]
    }
    fn server(&self, _: &JsValue) -> Option<String> {
        None
    }
    fn accepts(&self, _: &JsValue) -> bool {
        true
    }
    fn prepare<'a>(
        &'a self,
        _: &'a ActionContext,
        effect: &'a JsValue,
    ) -> Reply<'a, JsValue, String> {
        let effect = effect.clone();
        let plain = effect.to_serde();
        self.0.note(json!(["prepare", plain]));
        Box::pin(async move {
            match plain["result"] == "rejected" {
                true => Err("prepare_failed".to_owned()),
                false => Ok(effect),
            }
        })
    }
    fn execute<'a>(
        &'a self,
        _: &'a ActionContext,
        prepared: &'a JsValue,
    ) -> Reply<'a, Outcome, String> {
        let plain = prepared.to_serde();
        self.0.note(json!(["execute", plain]));
        Box::pin(async move {
            let state = match plain["result"].as_str() {
                Some("throw") => return Err("lost".to_owned()),
                Some("uncertain") => UNCERTAIN,
                Some("rejected") => REJECTED,
                _ => SUCCEEDED,
            };
            Ok(Outcome {
                state,
                remote_ref: plain["result"].is_null().then(|| "R-1".to_owned()),
                error_code: None,
                result_digest: None,
            })
        })
    }
    fn reconcile<'a>(
        &'a self,
        _: &'a ActionContext,
        _: &'a JsValue,
    ) -> Reply<'a, Option<Outcome>, String> {
        Box::pin(async { Ok(None) })
    }
}

fn expiry(name: &str) -> String {
    let ago = match name {
        "@past" => 3_600_000,
        "@old" => 5 * 86_400_000,
        _ => return "2099-01-05T09:05:00.000Z".to_owned(),
    };
    iso_string(SystemClock.now_ms() - ago).unwrap()
}

fn lines(lines: Vec<AttentionLine>) -> Value {
    let lines = lines.into_iter().map(|line| {
        let mut told = json!({ "ref": line.reference, "summary": line.summary, "at": line.at });
        if let Some(project) = line.project_id {
            told["project_id"] = json!(project);
        }
        if let Some(effect) = line.effect {
            told["effect"] = effect.to_serde();
        }
        if let Some(kind) = line.kind {
            told["kind"] = json!(kind);
        }
        told
    });
    lines.collect()
}

fn availability(one: &Availability) -> Value {
    let mut told = json!({ "available": one.available });
    if let Some(reason) = &one.reason {
        told["reason"] = json!(reason);
    }
    if let Some(destination) = &one.destination {
        told["destination"] = json!(destination);
    }
    told
}

fn reviewed(answer: Result<Value, ReviewError>) -> Value {
    match answer {
        Ok(value) => value,
        Err(ReviewError::Refused(status, code)) => json!(["refused", status, code]),
        Err(ReviewError::Failed(_)) => json!(["threw"]),
    }
}

async fn query(store: &Store, statement: String) -> Vec<Value> {
    let rows = sql::write(&store.context.db, move |sql| {
        let rows = sql.query(&statement, &[])?;
        Ok::<_, hub_memory::Error>(rows)
    });
    let rows = rows.await.unwrap();
    rows.iter()
        .map(|row| {
            let cells = row.names().iter().zip(row.cells());
            let cells = cells.map(|(name, cell)| {
                let value = match cell {
                    Cell::Text(text) => json!(text),
                    Cell::Number(number) => json!(*number as i64),
                    _ => Value::Null,
                };
                (name.clone(), value)
            });
            Value::Object(cells.collect())
        })
        .collect()
}

async fn run(case: &Value, directory: PathBuf) -> Value {
    let outside = Arc::new(Outside {
        web: Mutex::new(case["web"].as_array().cloned().unwrap_or_default()),
        automations: AtomicBool::new(true),
        ..Outside::default()
    });
    if let Some(switches) = case["switches"].as_object() {
        let off = switches.iter().filter(|(_, on)| **on == false);
        outside
            .off
            .lock()
            .unwrap()
            .extend(off.map(|(name, _)| name.clone()));
    }
    let vault = Arc::new(Vault::new(&directory));
    let store = Store::new(Context {
        db: Database::open(
            &directory.join("memory-v1.sqlite"),
            DatabaseOptions::default(),
        )
        .unwrap(),
        directory: directory.clone(),
        vault: vault.clone(),
        clock: Arc::new(SystemClock),
        signals: Arc::new(Quiet),
        switches: Arc::new(Toggles(outside.clone())),
        host: Arc::new(Host {
            version: "1.0.3".to_owned(),
            system: "synthetic".to_owned(),
            home: "/synthetic/home".into(),
        }),
        log: Arc::new(Log::new(&directory.join("logs/hub.log"))),
    });
    let web = Arc::new(Fake(outside.clone()));
    let google = Arc::new(GoogleAuth::new(
        vault.clone(),
        web.clone(),
        Arc::new(SystemClock),
        "http://127.0.0.1:4100/api/memory/google/callback".to_owned(),
    ));
    let on = outside.clone();
    let effects = CoreEffects::new(Parts {
        store: store.clone(),
        owner_id: "owner".to_owned(),
        servers: Arc::new(Servers {
            outside: outside.clone(),
            slack: case["slack"] == true,
        }),
        google,
        web,
        automations: Arc::new(move || on.automations.load(Ordering::SeqCst)),
        adapters: vec![Arc::new(Scripted(outside.clone()))],
    });
    let kicked = outside.clone();
    effects.on_approved(move || kicked.approved.store(true, Ordering::SeqCst));

    let mut prepared: HashMap<String, String> = HashMap::new();
    let mut told = Vec::new();
    for step in case["steps"].as_array().unwrap() {
        let name = step[0].as_str().unwrap();
        let text = |index: usize| step[index].as_str().unwrap().to_owned();
        let whole = |index: usize| step[index].as_i64().unwrap();
        let answer = match name {
            "prepare" => {
                let request = DecisionRequest {
                    run_id: text(1),
                    artifact_id: format!("a-{}", text(1)),
                    owner_id: "runtime".to_owned(),
                    project_ids: step
                        .get(4)
                        .map_or_else(|| json!(["p"]), Clone::clone)
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|one| one.as_str().unwrap().to_owned())
                        .collect(),
                    items: step[2]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(JsValue::from)
                        .collect(),
                    expires_at: expiry(&text(3)),
                };
                match effects.prepare_decision(request).await {
                    Ok(request) => {
                        prepared.insert(text(1), request.clone());
                        json!(["request", request])
                    }
                    Err(Refusal::DeliveryUnavailable) => json!(["refused", "delivery_unavailable"]),
                    Err(Refusal::HubRestart) => json!(["refused", "hub_restart"]),
                    Err(Refusal::Other(_)) => json!(["threw"]),
                }
            }
            "link" => {
                let (artifact, request) = (format!("a-{}", text(1)), prepared[&text(1)].clone());
                sql::write(&store.context.db, move |sql| {
                    Ledger::new(sql, SystemClock.now_ms()).set_decision_ref(&artifact, &request)
                })
                .await
                .unwrap();
                Value::Null
            }
            "ref" => {
                let statement = format!(
                    "SELECT decision_request_ref AS r FROM schedule_artifacts WHERE run_id='{}'",
                    text(1)
                );
                let now = query(&store, statement).await[0]["r"].clone();
                match now.as_str() {
                    None => json!("none"),
                    Some(now) if prepared.get(&text(1)).is_some_and(|one| one == now) => {
                        json!("first")
                    }
                    Some(_) => json!("other"),
                }
            }
            "pending" => effects
                .pending_responses()
                .await
                .map_or(json!(["threw"]), lines),
            "carryover" => effects
                .carryover_items()
                .await
                .map_or(json!(["threw"]), lines),
            "view" => {
                let view = effects.review().unwrap().view(&text(1)).await;
                reviewed(view.map(|view| view.map_or(Value::Null, |view| view.to_serde())))
            }
            "decide" => {
                let review = effects.review().unwrap();
                let mut digest = text(4);
                if digest == "shown"
                    && let Ok(Some(view)) = review.view(&text(1)).await
                {
                    digest = view.to_serde()["digest"].as_str().unwrap().to_owned();
                }
                let approve = step[2].as_bool().unwrap();
                let ordinals = step[3].as_array().unwrap();
                let ordinals = ordinals.iter().map(|one| one.as_i64().unwrap()).collect();
                let done = review
                    .decide(&text(1), approve, ordinals, Some(digest))
                    .await;
                if outside.approved.swap(false, Ordering::SeqCst) {
                    effects.action_tick().await.unwrap();
                }
                reviewed(done.map(|done| done.to_serde()))
            }
            "revise" => {
                let seconds = step[3].as_f64().unwrap();
                let done = effects
                    .review()
                    .unwrap()
                    .revise(&text(1), whole(2), seconds)
                    .await;
                reviewed(done.map(|done| done.to_serde()))
            }
            "repropose" => {
                let done = effects.review().unwrap().repropose(&text(1)).await;
                reviewed(done.map(|done| done.to_serde()))
            }
            "release" => {
                let done = effects
                    .review()
                    .unwrap()
                    .release_delivery(&text(1), &text(2));
                reviewed(done.map(|done| json!(done)))
            }
            "replies" => effects.reply_tick().await.map_or(json!(["threw"]), |done| {
                done.map_or(Value::Null, |one| one.to_serde())
            }),
            "actions" => effects
                .action_tick()
                .await
                .map_or(json!(["threw"]), |done| {
                    done.map_or(Value::Null, |one| one.to_serde())
                }),
            "revokeAll" => effects
                .revoke_all()
                .await
                .map_or(json!(["threw"]), |n| json!(n)),
            "available" => Effects::available(&effects)
                .await
                .map_or(json!(["threw"]), |found| {
                    json!({ "gmail_self": availability(&found.gmail_self),
                    "slack_self": availability(&found.slack_self) })
                }),
            "deliver" => match effects
                .deliver("d", &text(1), &text(2), &text(3), 1.0)
                .await
            {
                Ok(done) => {
                    let mut told = json!({ "state": done.state });
                    if done.outbox_ref.is_some() {
                        told["outbox_ref"] = json!("<outbox>");
                    }
                    if let Some(code) = done.error_code {
                        told["error_code"] = json!(code);
                    }
                    told
                }
                Err(_) => json!(["threw"]),
            },
            "automations" => {
                let on = step[1].as_bool().unwrap();
                outside.automations.store(on, Ordering::SeqCst);
                Value::Null
            }
            "switch" => {
                let mut off = outside.off.lock().unwrap();
                off.retain(|one| *one != text(1));
                if step[2] == false {
                    off.push(text(1));
                }
                Value::Null
            }
            "sql" => {
                query(&store, text(1)).await;
                Value::Null
            }
            "states" => {
                let statement = "SELECT run_id,ordinal,kind,state FROM schedule_item_states \
                                 ORDER BY run_id,ordinal";
                Value::from(query(&store, statement.to_owned()).await)
            }
            "owners" => {
                let file = directory.join("decisions.sqlite");
                let decisions = rusqlite::Connection::open(file).unwrap();
                let mut statement = decisions
                    .prepare("SELECT owner_id FROM decision_requests")
                    .unwrap();
                let owners = statement.query_map([], |row| row.get::<_, String>(0));
                json!(owners.unwrap().map(Result::unwrap).collect::<Vec<_>>())
            }
            "set" => {
                let change = match text(2).as_str() {
                    "sending" => DeliveryChange::Sending { attempts: 2 },
                    "cut" => DeliveryChange::Cut,
                    state => DeliveryChange::Done(DeliveryReceipt {
                        state: state.to_owned(),
                        outbox_ref: (state == "sent").then(|| "o".to_owned()),
                        error_code: (state == "failed").then(|| "auth".to_owned()),
                    }),
                };
                effects.set_delivery(&text(1), change).await.unwrap();
                Value::Null
            }
            "row" => {
                let statement = format!(
                    "SELECT state,attempts,outbox_ref,error_code FROM schedule_deliveries \
                     WHERE id='{}'",
                    text(1)
                );
                query(&store, statement).await[0].clone()
            }
            "reconcile" => {
                let intent = {
                    let file = directory.join("decisions.sqlite");
                    let decisions = rusqlite::Connection::open(file).unwrap();
                    let found = decisions.query_row(
                        "SELECT a.intent_id FROM action_intents a JOIN decision_items i ON \
                         i.request_id = a.request_id AND i.item_id = a.item_id WHERE i.ordinal = ?",
                        [whole(1)],
                        |row| row.get::<_, String>(0),
                    );
                    found.unwrap_or_else(|_| "00000000-0000-4000-8000-000000000000".to_owned())
                };
                DecisionEffects::reconcile(&effects, &intent)
                    .await
                    .map_or(json!(["threw"]), |done| done.to_serde())
            }
            "key" => {
                let saved = vault.read("decision-verifier").unwrap();
                let key = saved
                    .and_then(|saved| saved.expose().to_serde()["key"].as_str().map(str::to_owned));
                json!(key.map_or(0, |key| STANDARD.decode(key).unwrap().len()))
            }
            _ => panic!("unknown step {name}"),
        };
        let log = std::mem::take(&mut *outside.log.lock().unwrap());
        told.push(json!([name, answer, log]));
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    Value::from(told)
}

fn replace(text: &mut String, pattern: &str, with: impl Fn(&str) -> String) {
    let pattern = regress::Regex::new(pattern).unwrap();
    let found: Vec<_> = pattern.find_iter(text).map(|found| found.range()).collect();
    for range in found.into_iter().rev() {
        let new = with(&text[range.clone()]);
        text.replace_range(range, &new);
    }
}

/// What each run draws: ids, the digests that come from them, and the moments, which are told by
/// their distance in hours to now.
fn masked(told: &Value) -> Value {
    let mut text = told.to_string();
    let id = "[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}";
    replace(&mut text, id, |_| "<id>".to_owned());
    replace(&mut text, "[0-9a-f]{64}", |_| "<digest>".to_owned());
    let now = SystemClock.now_ms() as f64;
    let moment = r"20(?:26|27)-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z";
    replace(&mut text, moment, |moment| {
        let at = hub_js::parse_date(moment).unwrap() as f64;
        format!("<now{:+}h>", ((at - now) / 3_600_000.0).round() as i64)
    });
    serde_json::from_str(&text).unwrap()
}

fn node(crate_: &Path, mode: &str, base: &Path, file: &Path) -> Vec<u8> {
    let ran = Command::new("node")
        .arg(crate_.join("tests/fixtures/wiring-reference.mjs"))
        .arg(mode)
        .args([base, file])
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    ran.stdout
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wired_effects_are_those_of_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-effects-wiring-{}", std::process::id()));
    let crate_ = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = crate_.join("tests/fixtures/wiring-cases.json");
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    node(crate_, "seed", &base, &file);
    let theirs = node(crate_, "run", &base, &file);
    let theirs: Vec<Value> = serde_json::from_slice(&theirs).unwrap();
    assert_eq!(theirs.len(), cases.len());

    let mut different = Vec::new();
    for (index, (case, there)) in cases.iter().zip(&theirs).enumerate() {
        let here = run(case, base.join("ours").join(index.to_string())).await;
        let (here, there) = (masked(&here), masked(there));
        let here = here.as_array().unwrap();
        let there = there.as_array().unwrap();
        for (position, (ours, other)) in here.iter().zip(there).enumerate() {
            if ours != other {
                let name = &case["name"];
                different.push(format!(
                    "{name} step {position}\n  here  {ours}\n  1.0.3 {other}"
                ));
            }
        }
        assert_eq!(here.len(), there.len(), "{}", case["name"]);
    }
    let shown: Vec<_> = different.iter().take(12).cloned().collect();
    assert!(
        different.is_empty(),
        "{} differ\n{}",
        different.len(),
        shown.join("\n")
    );
    // Windows keeps the files of a database that is still closing.
    let _ = std::fs::remove_dir_all(base);
}
