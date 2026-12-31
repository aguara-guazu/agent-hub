//! The deliveries by Gmail and Slack and the replies of Slack behave as those of 1.0.3 over the same
//! answers. Needs `node` and the compiled packages. Every account, token and address is invented.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hub_core::effects::delivery::{Artifact, Artifacts, Deliveries, MailSources, Reminders};
use hub_core::effects::slack::{SlackSelf, poll_replies};
use hub_core::effects::tools::{EffectServers, EffectTools, ToolFailure};
use hub_gateway::runtime::{CallResult, CallTrace};
use hub_js::{JsValue, stringify};
use hub_memory::connectors::gmail_send::GmailSelfSender;
use hub_memory::connectors::google_auth::GoogleAuth;
use hub_memory::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
use hub_memory::decisions::contract::{
    DecisionError, DecisionItemInput, DecisionRequestInput, DeliveryReceipt, Exclusion,
    ExclusionSink,
};
use hub_memory::decisions::service::{ArtifactAuthority, DecisionService};
use hub_memory::decisions::store::{DecisionStore, DecisionStoreOptions, OwnerInput};
use hub_memory::schedules::contract::Availability;
use hub_memory::{JobFailure, Reply, SystemClock};
use hub_store::Secret;
use hub_store::vault::Vault;
use serde_json::{Value, json};

/// The case and everything the port asked of the outside.
#[derive(Default)]
struct Outside {
    case: Value,
    log: Mutex<Vec<Value>>,
    web: Mutex<Vec<Value>>,
    used: Mutex<HashMap<String, usize>>,
    servers: Mutex<Vec<String>>,
    added: AtomicUsize,
    request: Mutex<Option<String>>,
    delivery: Mutex<String>,
    code: String,
}

impl Outside {
    fn note(&self, entry: Value) {
        self.log.lock().unwrap().push(entry);
    }

    fn fill(&self, text: &str) -> String {
        let delivery = self.delivery.lock().unwrap().clone();
        text.replace("@delivery", &delivery)
            .replace("@code", &self.code)
    }
}

struct Shared(Arc<Outside>);

impl ExclusionSink for Shared {
    fn add(&self, entries: Vec<Exclusion>) -> Reply<'_, (), DecisionError> {
        let case = &self.0.case;
        let after = case["sinkFailsAfter"].as_u64();
        let fails = case["sinkFails"] == true
            || after
                .is_some_and(|after| self.0.added.fetch_add(1, Ordering::SeqCst) as u64 >= after);
        if !fails {
            let entries: Vec<_> = entries
                .iter()
                .map(|one| json!([one.integration, one.account, one.kind, one.native_id]))
                .collect();
            self.0.note(json!(["excluded", entries]));
        }
        Box::pin(async move {
            match fails {
                true => Err(DecisionError::rule("sink")),
                false => Ok(()),
            }
        })
    }
}

impl Web for Shared {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        let body = match request.body {
            Some(WebBody::Json(body)) => body.to_serde(),
            Some(WebBody::Form(fields)) => json!(fields),
            None => Value::Null,
        };
        self.0
            .note(json!(["web", request.method, request.url, body]));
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

struct Server {
    id: String,
    outside: Arc<Outside>,
}

impl EffectTools for Server {
    fn enabled(&self, _: &str) -> bool {
        true
    }

    fn call<'a>(&'a self, name: &'a str, arguments: JsValue) -> Reply<'a, CallResult, ToolFailure> {
        let outside = &self.outside;
        let arguments: Value = serde_json::from_str(&stringify(&arguments)).unwrap();
        outside.note(json!(["call", self.id, name, arguments]));
        let list = outside.case["replies"][name].as_array().unwrap();
        let mut used = outside.used.lock().unwrap();
        let turn = used.entry(name.to_owned()).or_default();
        let answer = list[(*turn).min(list.len() - 1)].clone();
        *turn += 1;
        let result = match answer.as_str() {
            Some("denied") => Err(ToolFailure::Denied),
            Some(_) => Err(ToolFailure::Failed),
            None => {
                let text = answer["text"].as_str().map(|text| outside.fill(text));
                let content = answer.get("content").map(|content| {
                    let content = outside.fill(&content.to_string());
                    JsValue::from(&serde_json::from_str::<Value>(&content).unwrap())
                });
                let block = |text| JsValue::from(&json!({ "type": "text", "text": text }));
                Ok(CallResult {
                    content: text.map(block).into_iter().collect(),
                    is_error: answer["error"] == true,
                    structured_content: content,
                })
            }
        };
        Box::pin(async move { result })
    }
}

struct Servers(Arc<Outside>);

impl EffectServers for Servers {
    fn candidates(&self, tools: &[&str]) -> Vec<String> {
        self.0.note(json!(["candidates", tools]));
        self.0.servers.lock().unwrap().clone()
    }

    fn published(&self, _: &[&str]) -> bool {
        self.0.case["published"] == true
    }

    fn for_server(&self, server: &str, _: CallTrace) -> Arc<dyn EffectTools> {
        Arc::new(Server {
            id: server.to_owned(),
            outside: self.0.clone(),
        })
    }
}

fn owned(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

impl Artifacts for Shared {
    fn load<'a>(&'a self, _: &'a str, _: &'a str) -> Reply<'a, Option<Artifact>, DecisionError> {
        let stored = &self.0.case["artifact"];
        let artifact = (!stored.is_null()).then(|| Artifact {
            kind: owned(&stored["kind"]).unwrap(),
            title: owned(&stored["title"]).unwrap(),
            body_md: owned(&stored["body_md"]).unwrap(),
            decision_request_ref: owned(&stored["ref"])
                .or_else(|| self.0.request.lock().unwrap().clone()),
        });
        Box::pin(async move { Ok(artifact) })
    }
}

impl MailSources for Shared {
    fn sender(&self) -> Reply<'_, Option<String>, DecisionError> {
        let sender = owned(&self.0.case["sender"]);
        Box::pin(async move { Ok(sender) })
    }

    fn awaiting_send(&self) -> Reply<'_, Option<Option<String>>, DecisionError> {
        let awaiting = &self.0.case["awaiting"];
        let awaiting = (!awaiting.is_null()).then(|| owned(&awaiting["account"]));
        Box::pin(async move { Ok(awaiting) })
    }
}

impl Reminders for Shared {
    fn brief(&self) -> Reply<'_, String, DecisionError> {
        let reminders = owned(&self.0.case["reminders"]).unwrap_or_default();
        Box::pin(async move { Ok(reminders) })
    }
}

struct Authority(String);

impl ArtifactAuthority for Authority {
    fn authority<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> Reply<'a, String> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

fn receipt(receipt: &DeliveryReceipt) -> Value {
    let mut told = receipt.to_js().to_serde();
    if told.get("outbox_ref").is_some() {
        told["outbox_ref"] = json!("<outbox>");
    }
    told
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

fn prepare(store: &DecisionStore, case: &Value) -> (String, String) {
    let input = DecisionRequestInput {
        run_id: "r".to_owned(),
        artifact_id: "a".to_owned(),
        owner_id: "owner".to_owned(),
        project_ids: vec!["p".to_owned()],
        items: vec![DecisionItemInput {
            ordinal: Some(1.0),
            kind: "jira_comment".to_owned(),
            project_id: "p".to_owned(),
            summary: "Comentar PAR-1".to_owned(),
            exact_effect: JsValue::from(&json!({ "kind": "jira_comment" })),
            operation_key: None,
        }],
        expires_at: "2099-01-01T00:00:00.000Z".to_owned(),
    };
    let request = store.prepare_decision(&input).unwrap().request_id;
    if case["decided"] == true {
        let digest = store.public_request(&request).unwrap().canonical_digest;
        let refusal = OwnerInput {
            request_id: request.clone(),
            approve: false,
            ordinals: vec![1],
            digest: Some(digest),
        };
        store.consume_owner(&refusal).unwrap();
        return (request, String::new());
    }
    let code = store.code_for(&request).unwrap();
    (request, code)
}

async fn run(case: &Value, directory: PathBuf) -> Value {
    std::fs::create_dir_all(&directory).unwrap();
    let vault = Arc::new(Vault::new(&directory));
    let scope = if case["scope"] == "send" {
        "https://www.googleapis.com/auth/gmail.send"
    } else {
        "https://www.googleapis.com/auth/gmail.readonly"
    };
    let tokens = json!({ "access_token": "access", "refresh_token": "refresh",
        "expires_at": 4_102_444_800_000_i64, "scope": scope });
    vault
        .save("g", &Secret::new(JsValue::from(&tokens)))
        .unwrap();

    // The store excludes through the same sink as the deliveries, so it is built first.
    let mut outside = Outside {
        case: case.clone(),
        web: Mutex::new(case["web"].as_array().unwrap().clone()),
        servers: Mutex::new(serde_json::from_value(case["servers"].clone()).unwrap()),
        ..Outside::default()
    };
    let asked = case["artifact"]["decision"] == true;
    let file = directory.join("decisions.sqlite");
    let options = |outside: Arc<Outside>| DecisionStoreOptions {
        key: Secret::new(vec![7; 32]),
        exclusions: Arc::new(Shared(outside)),
        clock: Arc::new(SystemClock),
        public_state: None,
        validate_effect: None,
    };
    let mut prepared = None;
    if asked {
        let quiet = Arc::new(Outside::default());
        let store = DecisionStore::open(&file, options(quiet)).unwrap();
        prepared = Some(prepare(&store, case));
        store.close().unwrap();
    }
    if let Some((request, code)) = &prepared {
        *outside.request.lock().unwrap() = Some(request.clone());
        outside.code.clone_from(code);
    }
    let outside = Arc::new(outside);
    let shared = Arc::new(Shared(outside.clone()));
    let store = Arc::new(DecisionStore::open(&file, options(outside.clone())).unwrap());
    let authority = case["authority"].as_str().unwrap_or("live").to_owned();
    let service = DecisionService::new(store.clone(), Arc::new(Authority(authority)));
    let google = Arc::new(GoogleAuth::new(
        vault,
        shared.clone(),
        Arc::new(SystemClock),
        "http://127.0.0.1:4100/api/memory/google/callback".to_owned(),
    ));
    let servers = Arc::new(Servers(outside.clone()));
    let deliveries = Deliveries {
        store: store.clone(),
        artifacts: shared.clone(),
        reminders: shared.clone(),
        exclusions: shared.clone(),
        slack: SlackSelf {
            store: store.clone(),
            servers: servers.clone(),
            exclusions: shared.clone(),
        },
        mail: Arc::new(GmailSelfSender::new(google, shared.clone())),
        sources: shared.clone(),
    };

    let mut told = Vec::new();
    for step in case["steps"].as_array().unwrap() {
        let name = step[0].as_str().unwrap();
        let answer = match name {
            "available" => match deliveries.available().await {
                Ok(found) => json!({
                    "gmail_self": availability(&found.gmail_self),
                    "slack_self": availability(&found.slack_self),
                }),
                Err(_) => json!(["threw"]),
            },
            "poll" => match poll_replies(&store, &service, servers.as_ref()).await {
                Ok(poll) => json!({ "inspected": poll.inspected, "consumed": poll.consumed,
                    "rejected": poll.rejected }),
                Err(_) => json!(["threw"]),
            },
            "servers" => {
                *outside.servers.lock().unwrap() = serde_json::from_value(step[1].clone()).unwrap();
                Value::Null
            }
            _ => match deliveries
                .deliver("r", "a", step[1].as_str().unwrap())
                .await
            {
                Ok(done) => receipt(&done),
                Err(_) => json!(["threw"]),
            },
        };
        let request = outside.request.lock().unwrap().clone();
        let bindings = request.map(|request| store.bindings_of(&request).unwrap());
        let bindings = bindings.unwrap_or_default();
        if let Some(found) = bindings.iter().find_map(|one| one.delivery_ref.clone()) {
            *outside.delivery.lock().unwrap() = found;
        }
        let bindings: Vec<_> = bindings
            .iter()
            .map(|one| {
                json!([
                    one.integration,
                    one.account,
                    one.state,
                    one.delivery_state,
                    one.conversation,
                    one.delivery_ref,
                    one.native_ids
                ])
            })
            .collect();
        let log = std::mem::take(&mut *outside.log.lock().unwrap());
        told.push(json!([name, answer, bindings, log]));
    }
    store.close().unwrap();
    let codes: Vec<_> = Some(outside.code.clone())
        .into_iter()
        .filter(|code| !code.is_empty())
        .collect();
    json!({ "told": told, "codes": codes })
}

fn node(crate_: &Path, arguments: &[&Path]) -> Vec<Value> {
    let ran = Command::new("node")
        .arg(crate_.join("tests/fixtures/delivery-reference.mjs"))
        .args(arguments)
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    serde_json::from_slice(&ran.stdout).unwrap()
}

#[tokio::test]
async fn the_deliveries_and_replies_are_those_of_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-effects-delivery-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let crate_ = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = crate_.join("tests/fixtures/delivery-cases.json");
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let theirs = node(crate_, &[Path::new("run"), &base.join("theirs"), &file]);
    let mut ours = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        ours.push(run(case, base.join("ours").join(index.to_string())).await);
    }
    let masked = |name: &str, answers: &[Value]| {
        let path = base.join(name);
        std::fs::write(&path, serde_json::to_vec(answers).unwrap()).unwrap();
        node(crate_, &[Path::new("mask"), &path])
    };
    let ours = masked("ours.json", &ours);
    let theirs = masked("theirs.json", &theirs);
    assert_eq!(theirs.len(), cases.len());

    let different: Vec<_> = cases
        .iter()
        .zip(ours.iter().zip(&theirs))
        .filter(|(_, (here, there))| here != there)
        .map(|(case, (here, there))| format!("{}\n  here  {here}\n  1.0.3 {there}", case["name"]))
        .collect();
    let shown: Vec<_> = different.iter().take(8).cloned().collect();
    assert!(
        different.is_empty(),
        "{} differ\n{}",
        different.len(),
        shown.join("\n")
    );
    std::fs::remove_dir_all(base).unwrap();
}
