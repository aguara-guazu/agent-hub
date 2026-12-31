//! The executor and the writings of Jira behave as those of 1.0.3 over the same decisions and the
//! same answers, cuts of the hub included. Needs `node` and the compiled packages. Every account
//! and ticket is invented.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use hub_core::effects::executor::{Executor, Receipt};
use hub_core::effects::jira::{self, ServerOf};
use hub_core::effects::tools::{EffectServers, EffectTools, ToolFailure};
use hub_gateway::runtime::{CallResult, CallTrace};
use hub_js::{JsValue, stringify};
use hub_memory::decisions::contract::{
    DecisionError, DecisionItemInput, DecisionRequestInput, Exclusion, ExclusionSink,
};
use hub_memory::decisions::service::{ArtifactAuthority, DecisionService};
use hub_memory::decisions::store::{DecisionStore, DecisionStoreOptions, OwnerInput};
use hub_memory::{Reply, SystemClock};
use hub_store::Secret;
use serde_json::{Value, json};
use tokio::sync::Notify;

struct NoExclusions;

impl ExclusionSink for NoExclusions {
    fn add(&self, _: Vec<Exclusion>) -> Reply<'_, (), DecisionError> {
        Box::pin(async { Ok(()) })
    }
}

struct Authority(String);

impl ArtifactAuthority for Authority {
    fn authority<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> Reply<'a, String> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

/// What the servers of a case are asked, and what they answer in turn.
#[derive(Default)]
struct Outside {
    replies: Value,
    used: Mutex<HashMap<String, usize>>,
    calls: Mutex<Vec<Value>>,
    intent: Mutex<String>,
    cut: Notify,
    store: Mutex<Option<Arc<DecisionStore>>>,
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
        let arguments: Value = serde_json::from_str(&stringify(&arguments)).unwrap();
        let outside = &self.outside;
        outside
            .calls
            .lock()
            .unwrap()
            .push(json!([self.id, name, arguments]));
        let list = outside.replies[name].as_array().unwrap();
        let mut used = outside.used.lock().unwrap();
        let turn = used.entry(name.to_owned()).or_default();
        let answer = list[(*turn).min(list.len() - 1)].clone();
        *turn += 1;
        // Another start of the hub takes the intent while the server is still answering.
        if answer["recover"] == true {
            let store = outside.store.lock().unwrap().clone().unwrap();
            store.recover().unwrap();
        }
        let intent = outside.intent.lock().unwrap().clone();
        Box::pin(async move {
            match answer.as_str() {
                Some("cut") => {
                    outside.cut.notify_one();
                    std::future::pending().await
                }
                Some("denied") => Err(ToolFailure::Denied),
                Some(_) => Err(ToolFailure::Failed),
                None => {
                    let text = answer["text"].as_str();
                    let text = text.map(|text| text.replace("@intent", &intent));
                    let block = |text| JsValue::from(&json!({ "type": "text", "text": text }));
                    Ok(CallResult {
                        content: text.map(block).into_iter().collect(),
                        is_error: answer["error"] == true,
                        structured_content: answer.get("content").map(JsValue::from),
                    })
                }
            }
        })
    }
}

struct Servers {
    ids: Vec<String>,
    outside: Arc<Outside>,
}

impl EffectServers for Servers {
    fn candidates(&self, tools: &[&str]) -> Vec<String> {
        let asked = json!(["candidates", tools]);
        self.outside.calls.lock().unwrap().push(asked);
        self.ids.clone()
    }

    fn published(&self, _: &[&str]) -> bool {
        false
    }

    fn for_server(&self, server: &str, _: CallTrace) -> Arc<dyn EffectTools> {
        Arc::new(Server {
            id: server.to_owned(),
            outside: self.outside.clone(),
        })
    }
}

fn open(directory: &Path) -> Arc<DecisionStore> {
    let options = DecisionStoreOptions {
        key: Secret::new(vec![7; 32]),
        exclusions: Arc::new(NoExclusions),
        clock: Arc::new(SystemClock),
        public_state: None,
        validate_effect: None,
    };
    Arc::new(DecisionStore::open(&directory.join("decisions.sqlite"), options).unwrap())
}

fn approve(store: &DecisionStore, case: &Value, run: &str) -> String {
    let input = DecisionRequestInput {
        run_id: run.to_owned(),
        artifact_id: format!("{run}-artifact"),
        owner_id: "owner".to_owned(),
        project_ids: vec!["p".to_owned()],
        items: vec![DecisionItemInput {
            ordinal: Some(1.0),
            kind: case["kind"].as_str().unwrap().to_owned(),
            project_id: "p".to_owned(),
            summary: "algo".to_owned(),
            exact_effect: JsValue::from(&case["effect"]),
            operation_key: None,
        }],
        expires_at: "2099-01-01T00:00:00.000Z".to_owned(),
    };
    let prepared = store.prepare_decision(&input).unwrap();
    let request = store.public_request(&prepared.request_id).unwrap();
    let approval = OwnerInput {
        request_id: prepared.request_id.clone(),
        approve: true,
        ordinals: vec![1],
        digest: Some(request.canonical_digest),
    };
    store.consume_owner(&approval).unwrap();
    prepared.request_id
}

fn plain(receipt: &Receipt) -> Value {
    let outcome = &receipt.outcome;
    json!([outcome.state, outcome.error_code, outcome.remote_ref])
}

async fn run(case: &Value, directory: PathBuf) -> Value {
    std::fs::create_dir_all(&directory).unwrap();
    let mut store = open(&directory);
    let outside = Arc::new(Outside {
        replies: case["replies"].clone(),
        ..Outside::default()
    });
    let ids = match case["servers"].as_array() {
        Some(servers) => servers
            .iter()
            .map(|one| one.as_str().unwrap().to_owned())
            .collect(),
        None => vec!["jira".to_owned()],
    };
    let servers = Arc::new(Servers {
        ids,
        outside: outside.clone(),
    });
    let executor = |store: &Arc<DecisionStore>| {
        let authority = case["authority"].as_str().unwrap_or("live").to_owned();
        let service = DecisionService::new(store.clone(), Arc::new(Authority(authority)));
        let bound = case["bound"].as_str().map(str::to_owned);
        let bound = bound.map(|bound| -> ServerOf { Arc::new(move |_| Some(bound.clone())) });
        let on = case["automations"] != false;
        Executor::new(
            Arc::new(service),
            jira::adapters(bound),
            Arc::new(move || on),
            servers.clone(),
        )
    };
    let runs: &[&str] = if case["twice"] == true {
        &["a", "b"]
    } else {
        &["a"]
    };
    let mut told = Vec::new();
    let requests: Vec<_> = runs
        .iter()
        .map(|name| approve(&store, case, name))
        .collect();
    let pending = store.pending_intents().unwrap();
    for request in requests {
        let row = pending.iter().find(|row| row.request_id == request);
        let Some(row) = row else {
            told.push(json!(["threw", "no pending intent"]));
            break;
        };
        let id = row.intent_id.clone();
        *outside.intent.lock().unwrap() = id.clone();
        *outside.store.lock().unwrap() = Some(store.clone());
        let seen = |store: &DecisionStore| {
            let now = store.intent(&id).unwrap().unwrap();
            json!([now.state, now.error_code, now.remote_ref])
        };
        let execute = async |store: &Arc<DecisionStore>, generation: i64| {
            let executor = executor(store);
            tokio::select! {
                receipt = executor.execute_approved(&id, generation) => plain(&receipt.unwrap()),
                () = outside.cut.notified() => json!("cut"),
            }
        };
        let generation = row.generation + case["generation"].as_i64().unwrap_or(0);
        let first = execute(&store, generation).await;
        told.push(json!(["execute", first, seen(&store)]));
        for step in case["then"].as_array().unwrap() {
            let step = step.as_str().unwrap();
            let answer = match step {
                "execute" => {
                    let generation = store.intent(&id).unwrap().unwrap().generation;
                    execute(&store, generation).await
                }
                "reconcile" => plain(&executor(&store).reconcile(&id).await.unwrap()),
                _ => {
                    outside.store.lock().unwrap().take();
                    store.close().unwrap();
                    store = open(&directory);
                    store.recover().unwrap();
                    Value::Null
                }
            };
            told.push(json!([step, answer, seen(&store)]));
        }
        let calls = std::mem::take(&mut *outside.calls.lock().unwrap());
        let calls = Value::from(calls).to_string().replace(&id, "<intent>");
        told.push(json!([
            "calls",
            serde_json::from_str::<Value>(&calls).unwrap()
        ]));
    }
    store.close().unwrap();
    let uuid = regress::Regex::new("[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}").unwrap();
    let mut text = Value::from(told).to_string();
    let found: Vec<_> = uuid.find_iter(&text).map(|found| found.range()).collect();
    for range in found.into_iter().rev() {
        text.replace_range(range, "<id>");
    }
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn the_writings_of_jira_are_made_as_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-effects-jira-{}", std::process::id()));
    let crate_ = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = crate_.join("tests/fixtures/effects-cases.json");
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let ran = Command::new("node")
        .arg(crate_.join("tests/fixtures/effects-reference.mjs"))
        .arg(base.join("theirs"))
        .arg(&file)
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let expected: Vec<Value> = serde_json::from_slice(&ran.stdout).unwrap();
    assert_eq!(expected.len(), cases.len());

    let mut different = Vec::new();
    for (index, (case, there)) in cases.iter().zip(&expected).enumerate() {
        let here = run(case, base.join("ours").join(index.to_string())).await;
        if &here != there {
            let name = &case["name"];
            different.push(format!("{name}\n  here  {here}\n  1.0.3 {there}"));
        }
    }
    let shown: Vec<_> = different.iter().take(8).cloned().collect();
    assert!(
        different.is_empty(),
        "{} differ\n{}",
        different.len(),
        shown.join("\n")
    );
    // Windows keeps the files of a database that is still closing.
    let _ = std::fs::remove_dir_all(base);
}
