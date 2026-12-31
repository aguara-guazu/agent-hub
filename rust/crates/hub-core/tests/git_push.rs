//! The push of an approved commit behaves as that of 1.0.3 over the same repositories, cuts of the
//! hub included. Needs `git`, `node` and the compiled packages. Every remote is a folder of the test
//! or an address that is never asked.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_core::effects::executor::{Executor, Receipt};
use hub_core::effects::git_push::{Environment, GitResult, GitRunner, InstalledGit, Pusher};
use hub_core::effects::git_push_adapter::{GitPushAdapter, Policies};
use hub_core::effects::tools::{EffectServers, EffectTools};
use hub_gateway::runtime::CallTrace;
use hub_js::JsValue;
use hub_memory::decisions::contract::{
    DecisionError, DecisionItemInput, DecisionRequestInput, Exclusion, ExclusionSink,
};
use hub_memory::decisions::service::{ArtifactAuthority, DecisionService};
use hub_memory::decisions::store::{DecisionStore, DecisionStoreOptions, OwnerInput};
use hub_memory::schedules::push_policy::DelegatedPushPolicy;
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

struct Live;

impl ArtifactAuthority for Live {
    fn authority<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> Reply<'a, String> {
        Box::pin(async { Ok("live".to_owned()) })
    }
}

/// A push takes no tool of any server.
struct NoServers;

impl EffectServers for NoServers {
    fn candidates(&self, _: &[&str]) -> Vec<String> {
        Vec::new()
    }

    fn published(&self, _: &[&str]) -> bool {
        false
    }

    fn for_server(&self, _: &str, _: CallTrace) -> Arc<dyn EffectTools> {
        Arc::new(NoTools)
    }
}

struct NoTools;

impl EffectTools for NoTools {
    fn enabled(&self, _: &str) -> bool {
        false
    }

    fn call<'a>(
        &'a self,
        _: &'a str,
        _: JsValue,
    ) -> Reply<'a, hub_gateway::runtime::CallResult, hub_core::effects::tools::ToolFailure> {
        Box::pin(async { Err(hub_core::effects::tools::ToolFailure::Denied) })
    }
}

/// What is shared by the doubles of one case.
struct World {
    case: Value,
    names: Value,
    home: PathBuf,
    calls: Mutex<Vec<Value>>,
    seen: Mutex<HashMap<String, u64>>,
    revoked: AtomicBool,
    cut: Notify,
}

impl World {
    fn fill(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for (name, value) in self.names.as_object().unwrap() {
            text = text.replace(name, value.as_str().unwrap());
        }
        text
    }

    fn move_remote(&self) {
        let moved = Command::new("git")
            .args(["update-ref", "refs/heads/feat/x", &self.fill("@other")])
            .current_dir(self.fill("@remote"))
            .status()
            .unwrap();
        assert!(moved.success());
    }
}

struct Faulty(Arc<World>);

impl GitRunner for Faulty {
    fn run<'a>(
        &'a self,
        arguments: Vec<String>,
        directory: &'a Path,
        mut environment: Environment,
        limit: Duration,
    ) -> Reply<'a, GitResult, String> {
        let world = &self.0;
        let command = if arguments.iter().any(|one| one == "push") {
            "push".to_owned()
        } else {
            arguments[0].clone()
        };
        let turn = {
            let mut seen = world.seen.lock().unwrap();
            let turn = seen.entry(command.clone()).or_default();
            *turn += 1;
            *turn
        };
        let own: Vec<_> = environment
            .iter()
            .map(|(name, value)| {
                let name = name.to_string_lossy().into_owned();
                (name, value.to_string_lossy().into_owned())
            })
            .filter(|(name, _)| name.starts_with("GIT_") || name.starts_with("AGENTHUB_PUSH_"))
            .map(|(name, value)| match name.as_str() {
                "AGENTHUB_PUSH_SENTINEL" | "AGENTHUB_PUSH_NONCE" => (name, "<own>".to_owned()),
                _ => (name, value),
            })
            .collect();
        let call = json!([arguments, directory.to_string_lossy(), own]);
        world.calls.lock().unwrap().push(call);
        // The configuration of whoever runs the test stays out of it.
        environment.insert("HOME".into(), world.home.clone().into());
        let faults = world.case["faults"].as_array().unwrap();
        let action = faults
            .iter()
            .find(|fault| {
                fault["command"] == command.as_str() && fault["nth"].as_u64().unwrap_or(1) == turn
            })
            .map(|fault| fault["action"].as_str().unwrap().to_owned());
        Box::pin(async move {
            let real = InstalledGit.run(arguments, directory, environment, limit);
            let ended = |code, completed| GitResult {
                code,
                completed,
                stdout: String::new(),
            };
            match action.as_deref() {
                None => real.await,
                Some("fail") => Ok(ended(Some(128), true)),
                Some("unfinished") => Ok(ended(None, false)),
                Some("torn") => Ok(GitResult {
                    stdout: "!\tx:y\t[rejected] (x)\n".to_owned(),
                    ..ended(None, false)
                }),
                Some("lost") => {
                    real.await?;
                    Ok(ended(None, false))
                }
                Some("silent") => Ok(ended(Some(0), true)),
                Some("move") => {
                    world.move_remote();
                    real.await
                }
                Some(action) => {
                    if action == "cut after" {
                        real.await?;
                    }
                    world.cut.notify_one();
                    std::future::pending().await
                }
            }
        })
    }
}

struct Delegation(Arc<World>);

impl Policies for Delegation {
    fn policy<'a>(&'a self, _: &'a str) -> Reply<'a, Option<DelegatedPushPolicy>, String> {
        let world = &self.0;
        let case = &world.case;
        let limits = &case["policy"];
        let none = world.revoked.load(Ordering::SeqCst) || limits.is_null();
        let text = |name: &str| limits[name].as_str().unwrap().to_owned();
        let policy = (!none).then(|| DelegatedPushPolicy {
            project_id: "p".to_owned(),
            repo_id: "r1".to_owned(),
            repo_path: world.fill(case["repoPath"].as_str().unwrap_or("@repo")),
            canonical_remote_url: world.fill(&text("canonical_remote_url")),
            default_branch: text("default_branch"),
            allowed_branches: serde_json::from_value(limits["allowed_branches"].clone()).unwrap(),
            remote_name: text("remote_name"),
        });
        let failed = case["policyFails"] == true;
        Box::pin(async move {
            match failed {
                true => Err("unreadable".to_owned()),
                false => Ok(policy),
            }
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

fn plain(receipt: &Receipt) -> Value {
    let outcome = &receipt.outcome;
    json!([outcome.state, outcome.error_code, outcome.remote_ref])
}

async fn run(case: &Value, directory: PathBuf, home: PathBuf) -> Value {
    let names = std::fs::read(directory.join("names.json")).unwrap();
    let world = Arc::new(World {
        case: case.clone(),
        names: serde_json::from_slice(&names).unwrap(),
        home,
        calls: Mutex::default(),
        seen: Mutex::default(),
        revoked: AtomicBool::new(false),
        cut: Notify::new(),
    });
    let mut store = open(&directory);
    let executor = |store: &Arc<DecisionStore>| {
        let service = DecisionService::new(store.clone(), Arc::new(Live));
        let adapter = GitPushAdapter::new(
            Arc::new(Delegation(world.clone())),
            Pusher {
                git: Arc::new(Faulty(world.clone())),
            },
            true,
        );
        Executor::new(
            Arc::new(service),
            vec![Arc::new(adapter)],
            Arc::new(|| true),
            Arc::new(NoServers),
        )
    };
    let mut effect = case["effect"].clone();
    for value in effect.as_object_mut().unwrap().values_mut() {
        if let Some(text) = value.as_str() {
            *value = json!(world.fill(text));
        }
    }
    let input = DecisionRequestInput {
        run_id: "r".to_owned(),
        artifact_id: "a".to_owned(),
        owner_id: "owner".to_owned(),
        project_ids: vec!["p".to_owned()],
        items: vec![DecisionItemInput {
            ordinal: Some(1.0),
            kind: "git_push".to_owned(),
            project_id: "p".to_owned(),
            summary: "algo".to_owned(),
            exact_effect: JsValue::from(&effect),
            operation_key: None,
        }],
        expires_at: "2099-01-01T00:00:00.000Z".to_owned(),
    };
    let request = store.prepare_decision(&input).unwrap().request_id;
    let approval = OwnerInput {
        digest: Some(store.public_request(&request).unwrap().canonical_digest),
        request_id: request,
        approve: true,
        ordinals: vec![1],
    };
    store.consume_owner(&approval).unwrap();
    let id = store.pending_intents().unwrap()[0].intent_id.clone();
    let seen = |store: &DecisionStore| {
        let now = store.intent(&id).unwrap().unwrap();
        json!([now.state, now.error_code, now.remote_ref, now.result_digest])
    };
    let execute = async |store: &Arc<DecisionStore>| {
        let generation = store.intent(&id).unwrap().unwrap().generation;
        let executor = executor(store);
        tokio::select! {
            receipt = executor.execute_approved(&id, generation) => plain(&receipt.unwrap()),
            () = world.cut.notified() => json!("cut"),
        }
    };
    let first = execute(&store).await;
    let mut told = vec![json!(["execute", first, seen(&store)])];
    for step in case["then"].as_array().unwrap() {
        let step = step.as_str().unwrap();
        let answer = match step {
            "execute" => execute(&store).await,
            "reconcile" => plain(&executor(&store).reconcile(&id).await.unwrap()),
            "revoke" => {
                world.revoked.store(true, Ordering::SeqCst);
                Value::Null
            }
            _ => {
                store.close().unwrap();
                store = open(&directory);
                store.recover().unwrap();
                Value::Null
            }
        };
        told.push(json!([step, answer, seen(&store)]));
    }
    told.push(json!(["calls", *world.calls.lock().unwrap()]));
    let refs = Command::new("git")
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .current_dir(world.fill("@remote"))
        .output()
        .unwrap();
    told.push(json!([
        "remote",
        String::from_utf8_lossy(&refs.stdout).trim()
    ]));
    store.close().unwrap();
    Value::from(told)
}

/// The folders of each side and of the guard of each push differ by design.
fn masked(answer: &Value, root: &Path) -> Value {
    let root = Value::from(root.to_str().unwrap()).to_string();
    let text = answer.to_string().replace(root.trim_matches('"'), "<root>");
    let hooks = regress::Regex::new(r#"core\.hooksPath=[^"]+"#).unwrap();
    let mut text = text;
    let found: Vec<_> = hooks.find_iter(&text).map(|found| found.range()).collect();
    for range in found.into_iter().rev() {
        text.replace_range(range, "core.hooksPath=<hooks>");
    }
    serde_json::from_str(&text).unwrap()
}

fn node(crate_: &Path, home: &Path, mode: &str, root: &Path, file: &Path) -> Vec<Value> {
    let ran = Command::new("node")
        .arg(crate_.join("tests/fixtures/push-reference.mjs"))
        .arg(mode)
        .arg(root)
        .arg(file)
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .env("HOME", home)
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
async fn the_pushes_are_those_of_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-effects-push-{}", std::process::id()));
    std::fs::create_dir_all(base.join("home")).unwrap();
    let base = hub_js::path::realpath_promises(&base).unwrap();
    let home = base.join("home");
    let (ours, theirs) = (base.join("ours"), base.join("theirs"));
    let crate_ = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = crate_.join("tests/fixtures/push-cases.json");
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let expected = node(crate_, &home, "run", &theirs, &file);
    node(crate_, &home, "setup", &ours, &file);
    assert_eq!(expected.len(), cases.len());

    let mut different = Vec::new();
    for (index, (case, there)) in cases.iter().zip(&expected).enumerate() {
        let here = run(case, ours.join(index.to_string()), home.clone()).await;
        let (here, there) = (masked(&here, &ours), masked(there, &theirs));
        if here != there {
            different.push(format!("{}\n  here  {here}\n  1.0.3 {there}", case["name"]));
        }
    }
    let shown: Vec<_> = different.iter().take(8).cloned().collect();
    assert!(
        different.is_empty(),
        "{} differ\n{}",
        different.len(),
        shown.join("\n")
    );
    std::fs::remove_dir_all(base).unwrap();
}
