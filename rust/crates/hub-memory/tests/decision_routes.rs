//! The routes of the decisions answer as those of 1.0.3 over the same effects, also with the
//! modules turned off and on again. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::{context, reference};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::JsValue;
use hub_memory::agents::archive::Timing;
use hub_memory::agents::chat::Chat;
use hub_memory::decisions::routes::{DecisionEffects, DecisionFailure, DeliveryChange, Redelivery};
use hub_memory::schedules::activation::Activations;
use hub_memory::schedules::admin::{Admin, Waker};
use hub_memory::schedules::contract::{Availabilities, Availability, DeliveryReceipt};
use hub_memory::schedules::git::InstalledGit;
use hub_memory::schedules::operations::Schedules;
use hub_memory::sql;
use hub_memory::store::Store;
use hub_memory::{Body, Cancel, Doors, Error, Module, Registry, Reply, Request, Signals, Switches};
use serde_json::{Value, json};

/// The modules that are off.
#[derive(Default)]
struct World(Mutex<Vec<String>>);

impl Switches for World {
    fn enabled(&self, module: ModuleId) -> bool {
        let off = self.0.lock().unwrap();
        !off.iter().any(|one| one == module.as_str())
    }
    fn collaboration(&self) -> bool {
        true
    }
}

impl Signals for World {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

impl Waker for World {
    fn wake(&self) {}
    fn stop_run<'a>(&'a self, _: &'a str) -> Reply<'a, (), Error> {
        Box::pin(async { Ok(()) })
    }
}

struct Owner;

impl Doors for Owner {
    fn session<'a>(&'a self, _: &'a Request) -> Reply<'a, String> {
        Box::pin(async { Ok("owner".into()) })
    }
    fn update<'a>(&'a self, _: &'a Request) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// Answers what the case says, in turn, and keeps what it was asked.
struct Double {
    answers: Value,
    used: Mutex<HashMap<String, usize>>,
    calls: Mutex<Vec<Value>>,
}

impl Double {
    fn told(&self, name: &str, given: &[Value]) -> Result<Value, DecisionFailure> {
        let call: Vec<Value> = [&[json!(name)], given].concat();
        self.calls.lock().unwrap().push(Value::from(call));
        let list = self.answers[name].as_array().cloned();
        let list = list.unwrap_or_else(|| vec![Value::Null]);
        let mut used = self.used.lock().unwrap();
        let turn = used.entry(name.to_owned()).or_default();
        let answer = list[(*turn).min(list.len() - 1)].clone();
        *turn += 1;
        if let Some(refused) = answer["refused"].as_array() {
            let code = refused[1].as_str().unwrap().to_owned().leak();
            let status = u16::try_from(refused[0].as_u64().unwrap()).unwrap();
            return Err(DecisionFailure::Refused(status, code));
        }
        if answer == "fails" {
            return Err(DecisionFailure::Failed(failed()));
        }
        Ok(answer)
    }

    fn plain(&self, name: &str, given: &[Value]) -> Result<Value, Error> {
        self.told(name, given).map_err(|_| failed())
    }
}

fn failed() -> Error {
    ContractError::internal().into()
}

fn availability(one: &Value) -> Availability {
    Availability {
        available: one["available"] == true,
        reason: one["reason"].as_str().map(str::to_owned),
        destination: one["destination"].as_str().map(str::to_owned),
    }
}

fn reviewed<'a>(answer: Result<Value, DecisionFailure>) -> Reply<'a, JsValue, DecisionFailure> {
    Box::pin(async move { answer.map(|answer| JsValue::from(&answer)) })
}

impl DecisionEffects for Double {
    fn view<'a>(&'a self, run_id: &'a str) -> Reply<'a, Option<JsValue>, DecisionFailure> {
        let answer = self.told("view", &[json!(run_id)]);
        Box::pin(async move {
            let answer = answer?;
            Ok((!answer.is_null()).then(|| JsValue::from(&answer)))
        })
    }

    fn decide<'a>(
        &'a self,
        run_id: &'a str,
        approve: bool,
        ordinals: Vec<i64>,
        digest: Option<String>,
    ) -> Reply<'a, JsValue, DecisionFailure> {
        let given = [
            json!(run_id),
            json!(approve),
            json!(ordinals),
            json!(digest),
        ];
        reviewed(self.told("decide", &given))
    }

    fn revise<'a>(
        &'a self,
        run_id: &'a str,
        ordinal: i64,
        seconds: f64,
    ) -> Reply<'a, JsValue, DecisionFailure> {
        let given = [json!(run_id), json!(ordinal), json!(seconds as i64)];
        reviewed(self.told("revise", &given))
    }

    fn repropose<'a>(&'a self, run_id: &'a str) -> Reply<'a, JsValue, DecisionFailure> {
        reviewed(self.told("repropose", &[json!(run_id)]))
    }

    fn release_delivery<'a>(
        &'a self,
        run_id: &'a str,
        integration: &'a str,
    ) -> Reply<'a, usize, DecisionFailure> {
        let answer = self.told("release", &[json!(run_id), json!(integration)]);
        Box::pin(async move { answer.map(|answer| answer.as_u64().unwrap_or_default() as usize) })
    }

    fn available(&self) -> Reply<'_, Availabilities, Error> {
        let answer = self.plain("available", &[]);
        Box::pin(async move {
            answer.map(|answer| Availabilities {
                gmail_self: availability(&answer["gmail_self"]),
                slack_self: availability(&answer["slack_self"]),
            })
        })
    }

    fn execute_delivery(&self, delivery: Redelivery) -> Reply<'_, DeliveryReceipt, Error> {
        let given = [
            json!(delivery.delivery_id),
            json!(delivery.run_id),
            json!(delivery.artifact_id),
            json!(delivery.target),
            json!(delivery.generation as i64),
        ];
        let answer = self.plain("execute", &given);
        Box::pin(async move {
            answer.map(|answer| DeliveryReceipt {
                state: answer["state"].as_str().unwrap().to_owned(),
                outbox_ref: answer["outbox_ref"].as_str().map(str::to_owned),
                error_code: answer["error_code"].as_str().map(str::to_owned),
            })
        })
    }

    fn reconcile<'a>(&'a self, intent_id: &'a str) -> Reply<'a, JsValue, Error> {
        let answer = self.plain("reconcile", &[json!(intent_id)]);
        Box::pin(async move { answer.map(|answer| JsValue::from(&answer)) })
    }

    fn set_delivery<'a>(&'a self, id: &'a str, change: DeliveryChange) -> Reply<'a, (), Error> {
        let patch = match change {
            DeliveryChange::Sending { attempts } => {
                json!({ "state": "sending", "attempts": attempts })
            }
            DeliveryChange::Cut => json!({ "state": "uncertain", "error_code": "retry_failed" }),
            DeliveryChange::Done(done) => json!({ "state": done.state,
                "outbox_ref": done.outbox_ref, "error_code": done.error_code }),
        };
        self.calls.lock().unwrap().push(json!(["set", id, patch]));
        Box::pin(async { Ok(()) })
    }
}

async fn run(case: &Value, directory: PathBuf) -> Vec<Value> {
    let world = Arc::new(World::default());
    let store = Store::new(context(&directory, world.clone(), world.clone()));
    let db = store.context.db.clone();
    let admin = Admin {
        store: store.clone(),
        templates: Arc::new(Vec::new()),
        effects: None,
        zone: Arc::new(|| "UTC".to_owned()),
        waker: world.clone(),
    };
    let chat = Chat::new(store.clone(), Timing::default(), Arc::new(|_: &str| true));
    let activations = Activations {
        store: store.clone(),
        sessions: Arc::new(chat),
        teams: None,
        admin: admin.clone(),
        git: Arc::new(InstalledGit),
    };
    let double = Arc::new(Double {
        answers: case["answers"].clone(),
        used: Mutex::default(),
        calls: Mutex::default(),
    });
    let mut schedules = Schedules::new(admin, activations);
    if case["absent"] != true {
        schedules = schedules.deciding(double.clone());
    }
    let modules: Vec<Arc<dyn Module>> = vec![Arc::new(schedules)];
    let registry = Registry::new(modules, Arc::new(store), world.clone(), || {}).unwrap();
    let mut routes: Vec<_> = registry.routes().collect();
    routes.sort_by_key(|(_, route)| route.path.matches(':').count());

    let mut told = Vec::new();
    for step in case["steps"].as_array().unwrap() {
        let mut answer = Value::Null;
        if let Some(statement) = step["sql"].as_str() {
            let statement = statement.to_owned();
            let done = sql::write(&db, move |sql| {
                sql.query(&statement, &[])?;
                Ok::<_, Error>(())
            });
            done.await.unwrap();
        } else if let Some(off) = step["off"].as_array() {
            let off = off.iter().map(|id| id.as_str().unwrap().to_owned());
            *world.0.lock().unwrap() = off.collect();
        } else {
            let method = step["method"].as_str().unwrap();
            let path: Vec<_> = step["url"].as_str().unwrap().split('/').collect();
            let (id, params) = routes
                .iter()
                .filter(|(_, route)| route.method == method)
                .find_map(|(id, route)| {
                    let wanted: Vec<_> = route.path.split('/').collect();
                    let mut params = Vec::new();
                    let fits = wanted.len() == path.len()
                        && wanted.iter().zip(&path).all(|(want, part)| {
                            let name = want.strip_prefix(':');
                            if let Some(name) = name {
                                params.push((name.to_owned(), (*part).to_owned()));
                            }
                            name.is_some() || want == part
                        });
                    fits.then_some((*id, params))
                })
                .unwrap();
            let request = Request {
                params,
                query: JsValue::Object(Vec::new()),
                headers: Vec::new(),
                body: step.get("body").map(JsValue::from),
                actor: None,
                cancel: Cancel::never(),
            };
            answer = match registry.handle(id, request, &Owner).await {
                Ok(response) => {
                    let Body::Json(body) = response.body else {
                        panic!("a body that is not JSON")
                    };
                    let headers: Vec<_> = response.headers.iter().map(|one| one.0).collect();
                    json!([response.status, body.to_serde(), headers])
                }
                Err(error) if error.status == 500 => json!([500, null, []]),
                Err(error) => json!([error.status, serde_json::to_value(error).unwrap(), []]),
            };
        }
        let calls = std::mem::take(&mut *double.calls.lock().unwrap());
        told.push(json!([answer, calls]));
    }
    db.close();
    told
}

#[tokio::test(flavor = "multi_thread")]
async fn the_decision_routes_answer_as_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-decision-routes-{}", std::process::id()));
    let crate_ = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = crate_.join("tests/fixtures/decision-routes-cases.json");
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let program = "decision-routes-reference.mjs";
    reference(program, &[Path::new("seed"), &base, &file]);
    let theirs = reference(program, &[Path::new("run"), &base, &file]);
    let theirs: Vec<Vec<Value>> = serde_json::from_slice(&theirs).unwrap();
    assert_eq!(theirs.len(), cases.len());

    let mut different = Vec::new();
    for (index, (case, there)) in cases.iter().zip(&theirs).enumerate() {
        let here = run(case, base.join("ours").join(index.to_string())).await;
        assert_eq!(here.len(), there.len(), "{}", case["name"]);
        for (position, (ours, other)) in here.iter().zip(there).enumerate() {
            if ours != other {
                let (name, step) = (&case["name"], &case["steps"][position]);
                different.push(format!("{name} {step}\n  here  {ours}\n  1.0.3 {other}"));
            }
        }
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
