//! The clock of the schedules of this crate and of 1.0.3 over the same steps, each on a memory of
//! its own. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::agents::runtime::Process;
use hub_memory::ai::Extraction;
use hub_memory::schedules::activation::{Activations, Session, Sessions};
use hub_memory::schedules::admin::{Admin, Waker};
use hub_memory::schedules::contract::{
    AttentionLine, Availabilities, Availability, DecisionRequest, DeliveryReceipt, Effects,
    Refusal, Teams, Templates,
};
use hub_memory::schedules::git::InstalledGit;
use hub_memory::schedules::operations::Schedules;
use hub_memory::schedules::ports::{
    Engine, Processes, Quota, RunEvents, SynthesisFailure, Synthesized, Synthesizer, Usability,
};
use hub_memory::schedules::runtime::{Ports, Runtime};
use hub_memory::schedules::templates::{CustomSynthesis, Reminder};
use hub_memory::service::admission::Admission;
use hub_memory::sql::{json as row_json, read, write};
use hub_memory::store::Store;
use hub_memory::{
    AgentContext, Call, Caller, Cancel, Clock, Error, Module, Registry, Reply, Scope, Signals,
    Switches,
};
use regress::Regex;
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    off: Mutex<HashSet<String>>,
    fake: Mutex<HashMap<String, Value>>,
    processes: Mutex<HashMap<u32, String>>,
    seen: Mutex<Vec<Value>>,
}

impl World {
    fn fake(&self, name: &str) -> Value {
        let fakes = self.fake.lock().unwrap();
        fakes.get(name).cloned().unwrap_or(Value::Null)
    }

    fn saw(&self, what: Value) {
        self.seen.lock().unwrap().push(what);
    }
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl Switches for World {
    fn enabled(&self, module: ModuleId) -> bool {
        let name = serde_json::to_value(module).unwrap();
        !self.off.lock().unwrap().contains(name.as_str().unwrap())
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

impl Effects for World {
    fn available(&self) -> Reply<'_, Availabilities, Error> {
        let said = self.fake("availability");
        let one = |value: &Value| Availability {
            available: value["available"] == true,
            reason: value["reason"].as_str().map(str::to_owned),
            destination: value["destination"].as_str().map(str::to_owned),
        };
        let answer = match said {
            Value::Null => Availabilities::not_connected(),
            said => Availabilities {
                gmail_self: one(&said["gmail_self"]),
                slack_self: one(&said["slack_self"]),
            },
        };
        Box::pin(async { Ok(answer) })
    }

    fn deliver<'a>(
        &'a self,
        delivery: &'a str,
        run: &'a str,
        artifact: &'a str,
        target: &'a str,
        generation: f64,
    ) -> Reply<'a, DeliveryReceipt, Error> {
        self.saw(
            json!(["deliver", { "delivery_id": delivery, "run_id": run, "artifact_id": artifact,
            "target": target, "expected_generation": generation as i64 }]),
        );
        let receipt = self.fake("receipt");
        Box::pin(async move {
            if receipt == "throw" {
                return Err(Error::Refused(hub_contracts::ContractError::internal()));
            }
            let text = |key: &str| receipt[key].as_str().map(str::to_owned);
            Ok(DeliveryReceipt {
                state: text("state").unwrap_or_else(|| "sent".into()),
                outbox_ref: match receipt.is_null() {
                    true => Some("outbox-1".into()),
                    false => text("outbox_ref"),
                },
                error_code: text("error_code"),
            })
        })
    }

    fn prepare_decision(&self, request: DecisionRequest) -> Reply<'_, String, Refusal> {
        let items: Vec<Value> = request.items.iter().map(JsValue::to_serde).collect();
        self.saw(
            json!(["prepare", { "run_id": request.run_id, "artifact_id": request.artifact_id,
            "owner_id": request.owner_id, "project_ids": request.project_ids, "items": items,
            "expires_at": request.expires_at }]),
        );
        let mode = self.fake("decision");
        Box::pin(async move {
            match mode.as_str() {
                Some("authority_unavailable") => Err(Refusal::HubRestart),
                Some("no_actionable_items") => Err(Refusal::DeliveryUnavailable),
                _ => Ok(format!("request-{}", request.run_id)),
            }
        })
    }

    fn revoke_all(&self) -> Reply<'_, usize, Error> {
        self.saw(json!(["revoke"]));
        let count = self.fake("revoked").as_u64().unwrap_or(0);
        Box::pin(async move { Ok(count as usize) })
    }

    fn reply_tick(&self) -> Reply<'_, Option<JsValue>, Error> {
        let result = self.fake("replies");
        Box::pin(async move { Ok((!result.is_null()).then(|| JsValue::from(&result))) })
    }

    fn action_tick(&self) -> Reply<'_, Option<JsValue>, Error> {
        let result = self.fake("actions");
        Box::pin(async move { Ok((!result.is_null()).then(|| JsValue::from(&result))) })
    }

    fn pending_responses(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn carryover_items(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl Synthesizer for World {
    fn engine(&self) -> Reply<'_, Option<Engine>, Error> {
        let engine = self.fake("engine");
        Box::pin(async move {
            Ok(engine["model"].as_str().map(|model| Engine {
                cli: engine["cli"].as_str().map(str::to_owned),
                model: model.to_owned(),
            }))
        })
    }

    fn run<'a>(
        &'a self,
        asked: &'a Extraction,
        cancel: &'a Cancel,
    ) -> Reply<'a, Synthesized, SynthesisFailure> {
        self.saw(json!([
            "synthesize",
            asked.system,
            asked.content.to_serde(),
            asked.schema.to_serde()
        ]));
        let mode = self.fake("synthesis");
        Box::pin(async move {
            if mode["hang"] == true {
                cancel.cancelled().await;
                return Err(SynthesisFailure::default());
            }
            if let Some(code) = mode["fail"].as_str() {
                return Err(SynthesisFailure {
                    quota_exhausted: code == "quota_exhausted",
                });
            }
            Ok(Synthesized {
                value: (&mode["value"]).into(),
                model: "model-1".into(),
                input_tokens: 10.0,
                output_tokens: 5.0,
            })
        })
    }
}

impl Quota for World {
    fn for_program<'a>(&'a self, cli: &'a str, model: &'a str) -> Reply<'a, Usability, Error> {
        self.saw(json!(["quota", cli, model]));
        let said = self.fake("quota");
        Box::pin(async move {
            let mut usability = Usability::read(&said);
            if said.is_null() {
                usability.status = "available".into();
            }
            Ok(usability)
        })
    }
}

impl Processes for World {
    fn inspect(&self, pid: u32) -> Reply<'_, Process, Error> {
        let born = self.processes.lock().unwrap().get(&pid).cloned();
        let answers = self.fake("inspect") != "never";
        Box::pin(async move {
            if !answers {
                std::future::pending::<()>().await;
            }
            Ok(born.map_or(Process::Gone, Process::Born))
        })
    }

    fn signal(&self, pid: u32, force: bool, group: bool) {
        let name = if force { "SIGKILL" } else { "SIGTERM" };
        self.saw(json!(["signal", pid, name, group]));
        if force || self.fake("obeys") == true {
            self.processes.lock().unwrap().remove(&pid);
        }
    }

    fn holders<'a>(&'a self, _: &'a str) -> Reply<'a, Option<Vec<u32>>, Error> {
        let holders = serde_json::from_value(self.fake("holders")).ok();
        Box::pin(async { Ok(holders) })
    }
}

impl Teams for World {
    fn lead<'a>(&'a self, _: &'a str) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn stop_leading<'a>(&'a self, _: &'a str) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn close_derived<'a>(&'a self, _: Option<&'a str>, reason: &'a str) -> Reply<'a, JsValue> {
        self.saw(json!(["close_derived", reason]));
        Box::pin(async { Ok(JsValue::Null) })
    }
}

impl RunEvents for World {
    fn emitted(&self, name: &str, payload: JsValue) {
        // Depends on how far a launched run got when the pass ends.
        if name != "runs.changed" {
            self.saw(json!([name, payload.to_serde()]));
        }
    }
}

/// The switches the registry reads: without agents, so that no call records its session.
struct Admitted;

impl Switches for Admitted {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Agents
    }
    fn collaboration(&self) -> bool {
        true
    }
}

fn agent(value: &Value) -> Option<AgentContext> {
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    Some(AgentContext {
        agent_id: text("agent_id")?,
        cli_kind: text("cli_kind")?,
        client: text("client")?,
        session_id: text("session_id")?,
        cwd: text("cwd"),
        orca_workspace_id: None,
    })
}

fn fill(answers: &[Value], value: &Value) -> Value {
    match value {
        Value::String(text) if text.starts_with('@') => {
            let mut parts = text.trim_start_matches('@').split('.');
            let step: usize = parts.next().unwrap().parse().unwrap();
            parts.fold(answers[step].clone(), |found, key| found[key].clone())
        }
        Value::Array(items) => items.iter().map(|item| fill(answers, item)).collect(),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), fill(answers, item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

async fn ours(memory: &Path, steps: &[Value], zone: &'static str) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    let admission = Arc::new(Admission::new(context.clone()));
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    let templates: Arc<Templates> = Arc::new(vec![
        Arc::new(Reminder),
        Arc::new(CustomSynthesis {
            store: store.clone(),
        }),
    ]);
    let zone: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(move || zone.to_owned());
    let runtime = Runtime::new(
        store.clone(),
        templates.clone(),
        zone.clone(),
        Ports {
            effects: Some(world.clone()),
            synthesizer: Some(world.clone()),
            quota: Some(world.clone()),
            processes: world.clone(),
            teams: Some(world.clone()),
            events: Some(world.clone()),
            admission: Some(admission.clone()),
            owner_id: "owner".into(),
        },
    );
    let admin = Admin {
        store: store.clone(),
        templates,
        effects: Some(world.clone()),
        zone,
        waker: world.clone(),
    };
    // No step of the clock reaches the activation of a project.
    let activations = Activations {
        store: store.clone(),
        sessions: Arc::new(NoSessions),
        teams: None,
        admin: admin.clone(),
        git: Arc::new(InstalledGit),
    };
    let schedules = Arc::new(Schedules::new(admin, activations));
    let modules: Vec<Arc<dyn Module>> = vec![schedules];
    let registry = Registry::new(modules, Arc::new(store), Arc::new(Admitted), || {}).unwrap();

    let (mut lines, mut answers, mut door) = (Vec::new(), Vec::new(), None);
    for step in steps {
        let mut answer = Value::Null;
        world.seen.lock().unwrap().clear();
        if let Some(at) = step["clock"].as_str() {
            world.now.store(parse_date(at).unwrap(), Ordering::SeqCst);
        } else if let Some(query) = step["sql"].as_str() {
            let query = query.to_owned();
            write(&db, move |sql| Ok(sql.query(&query, &[]).map(drop)?))
                .await
                .unwrap();
        } else if step["door"] == "closes" {
            door = Some(admission.close().await.unwrap());
        } else if step["door"] == "opens" {
            admission.reopen(&door.take().unwrap()).await.unwrap();
        } else if step["run"] == "actions" {
            runtime.kick_actions();
            runtime.idle().await;
            answer = json!({ "seen": world.seen.lock().unwrap().clone() });
        } else if let Some(on) = step["automations"].as_bool() {
            let mut off = world.off.lock().unwrap();
            match on {
                true => off.remove("schedules"),
                false => off.insert("schedules".into()),
            };
        } else if let Some(module) = step["module"].as_str() {
            let mut off = world.off.lock().unwrap();
            match step["on"] == true {
                true => off.remove(module),
                false => off.insert(module.into()),
            };
        } else if let Some(said) = step["fake"].as_object() {
            let mut fakes = world.fake.lock().unwrap();
            fakes.extend(said.iter().map(|(key, value)| (key.clone(), value.clone())));
        } else if let Some(pid) = step["process"].as_u64() {
            let started = step["started"].as_str().unwrap().to_owned();
            world.processes.lock().unwrap().insert(pid as u32, started);
        } else if let Some(tool) = step["tool"].as_str() {
            let call = Call {
                operation: tool.to_owned(),
                raw: Some(JsValue::from(&fill(&answers, &step["args"]))),
                input: Value::Null,
                caller: Caller {
                    actor: "mcp".into(),
                    agent: agent(&step["agent"]),
                },
                scope: Scope::default(),
                cancel: Cancel::never(),
            };
            answer = match registry.call(call).await {
                Ok(value) => value.to_serde(),
                Err(error) => json!({ "error": error.message }),
            };
        } else {
            if step["run"] == "leave" {
                runtime.start();
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                let left = std::time::Duration::from_secs(2);
                tokio::time::timeout(left, runtime.close()).await.unwrap();
            } else if step["run"] == "start" {
                runtime.begin().await;
            } else {
                if step["run"] == "restart" {
                    runtime.reconcile_orphans().await.unwrap();
                }
                runtime.tick().await.unwrap();
            }
            // Switches the module off once the synthesis of the pass is under way.
            if let Some(module) = step["off"].as_str() {
                let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
                while !world
                    .seen
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|seen| seen[0] == "synthesize")
                {
                    assert!(std::time::Instant::now() < limit, "no synthesis started");
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                world.off.lock().unwrap().insert(module.into());
                runtime.modules_changed();
            }
            runtime.idle().await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            runtime.idle().await;
            answer = json!({ "seen": world.seen.lock().unwrap().clone() });
        }
        lines.push(stringify(&JsValue::from(&answer)));
        answers.push(answer);
    }
    for table in [
        "schedules",
        "schedule_runs",
        "schedule_run_phases",
        "schedule_run_attempts",
        "schedule_artifacts",
        "schedule_deliveries",
        "schedule_events",
        "process_incidents",
        "settings WHERE key='schedule_timezone'",
    ] {
        let rows = read(&db, move |sql| {
            let rows = sql.query(&format!("SELECT * FROM {table} ORDER BY rowid"), &[])?;
            rows.iter().map(row_json).collect::<Result<Vec<_>, _>>()
        })
        .await
        .unwrap();
        lines.push(stringify(&JsValue::Array(rows)));
    }
    runtime.close().await;
    db.close();
    lines
}

/// Ids become their order of appearance.
fn numbered(lines: &[String]) -> Vec<String> {
    let pattern =
        Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}").unwrap();
    let mut seen: Vec<String> = Vec::new();
    lines
        .iter()
        .map(|line| {
            let mut out = line.clone();
            let found: Vec<String> = pattern
                .find_iter(line)
                .map(|found| line[found.range()].to_owned())
                .collect();
            for id in found {
                let at = seen
                    .iter()
                    .position(|known| *known == id)
                    .unwrap_or_else(|| {
                        seen.push(id.clone());
                        seen.len() - 1
                    });
                out = out.replace(&id, &format!("#{at}"));
            }
            out
        })
        .collect()
}

async fn compare(steps: &[Value], zone: &'static str) {
    let folder = std::env::temp_dir().join(format!("hub-clock-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("schedule-runtime-reference.mjs"))
        .arg(&theirs)
        .arg(&file)
        .env("REPOSITORY", repository())
        .env("TZ", zone)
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
        .map(|line| stringify(&parse(line).unwrap()))
        .collect();
    let (ours, expected) = (
        numbered(&ours(&mine, steps, zone).await),
        numbered(&expected),
    );
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        let step = steps
            .get(at)
            .map_or_else(|| format!("table {}", at - steps.len()), Value::to_string);
        assert_eq!(ours, expected, "{zone}, line {at}: {step}");
    }
    assert_eq!(ours.len(), expected.len());
}

const PROJECT: &str = "11111111-1111-4111-8111-111111111111";

#[tokio::test]
async fn a_run_in_course_stops_with_its_module() {
    let agent = json!({ "agent_id": "agent-one", "cli_kind": "claude_code", "client": "claude", "session_id": "session-one" });
    let every = json!({ "type": "interval", "minutes": 60 });
    let topic = json!({ "project_id": PROJECT, "template": "custom_synthesis", "title": "s", "params": { "topic": "s" }, "recurrence": every, "request_id": "s" });
    let engine = json!({ "cli": "claude_code", "model": "m" });
    let steps = [
        json!({ "clock": "2026-09-04T12:00:00.000Z" }),
        json!({ "sql": format!("INSERT INTO entities(id,kind,title) VALUES('{PROJECT}','project','Alfa')") }),
        json!({ "fake": { "engine": engine, "synthesis": { "hang": true } } }),
        json!({ "tool": "schedule_create", "agent": agent, "args": topic }),
        json!({ "run": "start" }),
        json!({ "clock": "2026-09-04T13:00:10.000Z" }),
        json!({ "run": "tick", "off": "memory" }),
        json!({ "run": "tick" }),
        json!({ "module": "memory", "on": true }),
        json!({ "fake": { "synthesis": { "value": { "summary": "ok" } } } }),
        json!({ "clock": "2026-09-04T14:00:10.000Z" }),
        json!({ "run": "tick" }),
    ];
    compare(&steps, "UTC").await;
}

fn steps() -> Vec<Value> {
    let one = json!({ "agent_id": "agent-one", "cli_kind": "claude_code", "client": "claude", "session_id": "session-one", "cwd": "/synthetic/work" });
    let mut steps: Vec<Value> = Vec::new();
    let mut step = |value: Value| {
        steps.push(value);
        format!("@{}", steps.len() - 1)
    };
    let tick = || json!({ "run": "tick" });
    let at = |time: &str| json!({ "clock": format!("2026-09-{time}Z") });
    let create = |request: &str, template: &str, params: Value, recurrence: Value| json!({ "tool": "schedule_create", "agent": &one, "args": { "project_id": PROJECT, "template": template, "title": format!("T {request}"), "params": params, "recurrence": recurrence, "request_id": request } });
    let with = |mut call: Value, extra: Value| {
        for (key, value) in extra.as_object().unwrap() {
            call["args"][key] = value.clone();
        }
        call
    };
    let reminder = |request: &str, recurrence: Value| {
        create(
            request,
            "reminder",
            json!({ "message": request }),
            recurrence,
        )
    };
    let topic = |request: &str, recurrence: Value| {
        create(
            request,
            "custom_synthesis",
            json!({ "topic": request }),
            recurrence,
        )
    };
    let once = |time: &str| json!({ "type": "once", "at": format!("2026-09-{time}Z") });
    let every = |minutes: u32| json!({ "type": "interval", "minutes": minutes });
    let cancel = |from: &str, revision: u32| json!({ "tool": "schedule_delete", "agent": &one, "args": { "schedule_id": format!("{from}.schedule.id"), "expected_revision": revision } });

    step(at("04T12:00:00"));
    step(
        json!({ "sql": format!("INSERT INTO entities(id,kind,title) VALUES('{PROJECT}','project','Alfa')") }),
    );
    step(
        json!({ "sql": "INSERT INTO agent_sessions(id,agent_id,agent_label,cli_kind) VALUES('session-one','agent-one','Agente uno','claude_code')" }),
    );
    step(json!({ "run": "start" }));

    // An occurrence on time, one late within the grace, one out of it.
    let first = step(reminder("a", every(60)));
    step(at("04T13:00:30"));
    step(tick());
    step(at("04T15:10:00"));
    step(tick());
    step(at("04T23:30:00"));
    step(tick());
    step(cancel(&first, 1));

    let skipped = step(with(reminder("b", every(60)), json!({ "misfire": "skip" })));
    step(at("05T02:00:00"));
    step(tick());
    step(cancel(&skipped, 1));

    // Outside targets: unavailable, sent, uncertain, thrown.
    step(
        json!({ "fake": { "availability": { "gmail_self": { "available": true, "destination": "p@example.test" }, "slack_self": { "available": false } } } }),
    );
    let mailed = step(with(
        reminder("c", every(30)),
        json!({ "delivery": ["hub_inbox", "gmail_self", "app_window"] }),
    ));
    step(at("05T02:30:10"));
    step(tick());
    step(json!({ "fake": { "availability": null } }));
    step(at("05T03:00:10"));
    step(tick());
    step(
        json!({ "fake": { "availability": { "gmail_self": { "available": true }, "slack_self": { "available": false } }, "receipt": { "state": "uncertain", "error_code": "delivery_uncertain" } } }),
    );
    step(at("05T03:30:10"));
    step(tick());
    step(json!({ "fake": { "receipt": "throw" } }));
    step(at("05T04:00:10"));
    step(tick());
    step(json!({ "fake": { "receipt": { "state": "failed", "error_code": "x" } } }));
    step(at("05T04:30:10"));
    step(tick());
    step(json!({ "fake": { "receipt": null } }));
    step(cancel(&mailed, 1));

    // One-offs: completed, expired by misfire, expired by date, run now.
    // A manual run of a one-off leaves it active for its occurrence.
    let single = step(reminder("m", once("05T04:50:00")));
    step(
        json!({ "tool": "schedule_run_now", "agent": &one, "args": { "schedule_id": format!("{single}.schedule.id"), "request_id": "early" } }),
    );
    step(tick());
    step(at("05T04:50:05"));
    step(tick());
    step(with(reminder("d", once("05T05:00:00")), json!({})));
    step(at("05T05:00:05"));
    step(tick());
    step(with(reminder("e", once("05T06:00:00")), json!({})));
    step(at("06T06:00:00"));
    step(tick());
    let expiring = step(with(
        reminder("f", every(60)),
        json!({ "expires_at": "2026-09-06T06:30:00Z" }),
    ));
    step(
        json!({ "tool": "schedule_run_now", "agent": &one, "args": { "schedule_id": format!("{expiring}.schedule.id"), "request_id": "now" } }),
    );
    step(tick());
    step(at("06T06:31:00"));
    step(tick());

    // While the hub leaves for an update what is due waits, and so does what runs each while.
    let held = step(reminder("n", every(60)));
    step(
        json!({ "fake": { "actions": { "attempted": 1, "succeeded": 1 }, "replies": { "gmail": { "expired": 1 } } } }),
    );
    step(json!({ "door": "closes" }));
    step(at("06T07:20:00"));
    step(tick());
    step(json!({ "run": "actions" }));
    step(json!({ "door": "opens" }));
    step(tick());
    step(json!({ "fake": { "actions": null, "replies": null } }));
    step(cancel(&held, 1));

    // A module switched off skips the run.
    let guarded = step(reminder("g", every(60)));
    step(json!({ "module": "memory", "on": false }));
    step(at("06T07:31:30"));
    step(tick());
    step(json!({ "module": "memory", "on": true }));
    step(cancel(&guarded, 1));

    // Synthesis: no engine, answer, wrong answer twice, failure then answer.
    let thought = step(topic("h", every(60)));
    step(at("06T08:31:40"));
    step(tick());
    step(
        json!({ "fake": { "engine": { "cli": "claude_code", "model": "m" }, "synthesis": { "value": { "summary": "listo <b>" } } } }),
    );
    step(at("06T09:31:50"));
    step(tick());
    step(json!({ "fake": { "synthesis": { "value": { "other": 1 } } } }));
    step(at("06T10:32:00"));
    step(tick());
    step(tick());
    step(json!({ "fake": { "synthesis": { "fail": "boom" } } }));
    step(at("06T11:32:10"));
    step(tick());
    step(json!({ "fake": { "synthesis": { "value": { "summary": "ok" } } } }));
    step(tick());

    // Quota: exhausted beforehand, restored, then a limit told by the program.
    step(
        json!({ "fake": { "quota": { "status": "exhausted", "pools": [ { "pool_id": "p1", "binding_ids": ["b1", "b1"], "observation": { "source": { "adapter": "claude" }, "windows": [ { "resets_at": "2026-09-06T01:00:00Z" }, { "resets_at": "2026-09-06T18:00:00Z" }, { "resets_at": "2026-09-06T16:00:00Z" } ] } } ] } } }),
    );
    step(at("06T12:32:20"));
    step(tick());
    step(tick());
    step(json!({ "fake": { "quota": { "status": "low", "pools": [] } } }));
    step(at("06T12:33:00"));
    step(tick());
    step(json!({ "fake": { "quota": null, "synthesis": { "fail": "quota_exhausted" } } }));
    step(at("06T13:32:30"));
    step(tick());
    step(at("06T14:05:00"));
    step(tick());
    step(at("06T15:10:00"));
    step(tick());
    step(json!({ "fake": { "synthesis": { "value": { "summary": "ok" } } } }));
    step(at("06T17:20:00"));
    step(tick());

    // The cap of concurrent syntheses.
    step(
        json!({ "sql": "INSERT INTO schedule_run_attempts(run_id,generation,phase,profile,boot_id,state,started_at,deadline_at) SELECT id,90,'synthesize','synthesis','other','running',created_at,created_at FROM schedule_runs ORDER BY rowid LIMIT 2" }),
    );
    step(at("06T18:20:00"));
    step(tick());
    step(json!({ "sql": "DELETE FROM schedule_run_attempts WHERE generation=90" }));
    step(tick());

    // Automations off: what waits is skipped, decisions revoked.
    step(json!({ "fake": { "quota": { "status": "cooldown", "pools": [] }, "revoked": 3 } }));
    step(at("06T19:20:30"));
    step(tick());
    step(json!({ "automations": false }));
    step(tick());
    step(at("06T19:22:00"));
    step(tick());
    step(json!({ "automations": true }));
    step(json!({ "fake": { "quota": null, "engine": null } }));
    step(cancel(&thought, 1));

    // Decisions for artifacts with effects.
    let pending = |n: u32, run: &str, authority: &str| json!({ "sql": format!("INSERT INTO schedule_artifacts(id,run_id,kind,title,body_md,items,snapshot_refs,effects,authority,created_at) SELECT '{n}0000000-0000-4000-8000-000000000000',id,'notice','T','b','[{{\"ordinal\":1,\"kind\":\"action\",\"project_id\":\"{PROJECT}\",\"summary\":\"s\"}},{{\"ordinal\":2,\"kind\":\"info\",\"project_id\":\"{PROJECT}\",\"summary\":\"t\"}}]','[]','[{{\"ordinal\":1,\"effect\":{{\"type\":\"x\"}}}}]','{authority}','2026-09-06T19:30:00.000Z' FROM schedule_runs WHERE state='pending' AND id NOT IN (SELECT run_id FROM schedule_artifacts) /*{run}*/") });
    let acting = step(reminder("i", every(60)));
    let run_now = |request: &str| json!({ "tool": "schedule_run_now", "agent": &one, "args": { "schedule_id": format!("{acting}.schedule.id"), "request_id": request } });
    for (n, (decision, authority)) in [
        ("", "live"),
        ("authority_unavailable", "live"),
        ("no_actionable_items", "live"),
        ("", "unavailable"),
    ]
    .into_iter()
    .enumerate()
    {
        let request = format!("act{n}");
        step(
            json!({ "fake": { "decision": if decision.is_empty() { Value::Null } else { json!(decision) } } }),
        );
        step(at(&format!("06T19:{}:00", 31 + n * 2)));
        step(run_now(&request));
        step(pending(n as u32 + 1, &request, authority));
        step(tick());
    }
    step(cancel(&acting, 1));

    // Periodic work and its events.
    step(
        json!({ "fake": { "replies": { "expired": 1, "open": 4, "inbox": { "consumed": 2, "rejected": { "late": 1, "other": 2 }, "error": "e".repeat(90) }, "errors": ["f".repeat(90), 3] } } }),
    );
    step(at("06T20:00:00"));
    step(tick());
    step(
        json!({ "fake": { "replies": { "open": 2 }, "actions": { "attempted": 2, "succeeded": 1, "rejected": 0, "uncertain": 1, "errors": 1, "extra": 5 } } }),
    );
    step(at("06T20:02:00"));
    step(tick());
    step(json!({ "fake": { "actions": { "skipped": "busy", "attempted": 2 } } }));
    step(at("06T20:04:00"));
    step(tick());
    step(json!({ "fake": { "actions": null, "replies": null } }));

    // The zone changed since the last pass.
    step(
        json!({ "tool": "schedule_create", "agent": &one, "args": { "project_id": PROJECT, "template": "reminder", "title": "d", "params": { "message": "diario" }, "recurrence": { "type": "daily", "time": "08:00" }, "request_id": "z" } }),
    );
    step(
        json!({ "sql": "UPDATE settings SET value='\"Europe/Madrid\"' WHERE key='schedule_timezone'" }),
    );
    step(tick());

    // Left behind by a previous start: one process that obeys, one reused, one without identity.
    let left = step(reminder("j", every(60)));
    for (n, (pid, started, live)) in [
        (Some(4001), "born-1", Some("born-1")),
        (Some(4002), "born-2", Some("born-x")),
        (None, "", None),
    ]
    .into_iter()
    .enumerate()
    {
        let request = format!("left{n}");
        step(at(&format!("06T21:0{n}:00")));
        step(
            json!({ "tool": "schedule_run_now", "agent": &one, "args": { "schedule_id": format!("{left}.schedule.id"), "request_id": request } }),
        );
        step(
            json!({ "sql": "UPDATE schedule_runs SET state='running',phase='synthesize',generation=1 WHERE state='pending'" }),
        );
        let pid_text = pid.map_or("NULL".to_owned(), |pid| pid.to_string());
        step(
            json!({ "sql": format!("INSERT INTO schedule_run_attempts(run_id,generation,phase,profile,cli_pid,cli_started,boot_id,state,started_at,deadline_at) SELECT id,1,'synthesize','synthesis',{pid_text},'{started}','previous','running',created_at,created_at FROM schedule_runs WHERE state='running' AND id NOT IN (SELECT run_id FROM schedule_run_attempts)") }),
        );
        if let (Some(pid), Some(live)) = (pid, live) {
            step(json!({ "process": pid, "started": live }));
        }
        step(json!({ "run": "restart" }));
        step(tick());
    }
    // A lost occurrence too close to the following one gives way to it.
    step(reminder("k", every(60)));
    step(json!({ "sql": "UPDATE schedules SET grace_policy='until_next' WHERE title='T k'" }));
    step(at("06T23:30:00"));
    step(tick());
    steps
}

struct NoSessions;

impl Sessions for NoSessions {
    fn session<'a>(
        &'a self,
        _: &'a AgentContext,
        _: Option<&'a str>,
    ) -> Reply<'a, Option<Session>, Error> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test]
async fn the_clock_matches_the_reference() {
    for zone in ["America/Argentina/Buenos_Aires", "America/Santiago"] {
        compare(&steps(), zone).await;
    }
}

/// 1.0.3 writes the name of the zone that ICU gives, and here it is the one of the system.
#[tokio::test]
async fn what_is_due_outlives_another_name_of_its_zone() {
    let agent = json!({ "agent_id": "agent-one", "cli_kind": "claude_code", "client": "claude", "session_id": "session-one" });
    let daily = json!({ "type": "daily", "time": "08:00" });
    let reminder = json!({ "project_id": PROJECT, "template": "reminder", "title": "d", "params": { "message": "diario" }, "recurrence": daily, "request_id": "z" });
    for (left, runs) in [("America/Buenos_Aires", 1), ("Europe/Madrid", 0)] {
        let left = format!("UPDATE settings SET value='\"{left}\"' WHERE key='schedule_timezone'");
        let steps = [
            json!({ "clock": "2026-09-04T13:20:07.123Z" }),
            json!({ "sql": format!("INSERT INTO entities(id,kind,title) VALUES('{PROJECT}','project','Alfa')") }),
            json!({ "run": "tick" }),
            json!({ "tool": "schedule_create", "agent": agent, "args": reminder }),
            json!({ "sql": left }),
            json!({ "clock": "2026-09-05T11:05:00.000Z" }),
            json!({ "run": "tick" }),
        ];
        let folder = std::env::temp_dir().join(format!("hub-clock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let lines = ours(&folder, &steps, "America/Argentina/Buenos_Aires").await;
        std::fs::remove_dir_all(&folder).unwrap();
        let table: Value = serde_json::from_str(&lines[steps.len() + 1]).unwrap();
        assert_eq!(table.as_array().unwrap().len(), runs, "{left}: {table}");
    }
}

/// Who leaves while the processes of a previous start are looked for does not wait for them.
#[tokio::test]
async fn leaving_does_not_wait_for_the_previous_processes() {
    let agent = json!({ "agent_id": "agent-one", "cli_kind": "claude_code", "client": "claude", "session_id": "session-one" });
    let once = json!({ "type": "once", "at": "2026-09-04T13:21:00.000Z" });
    let reminder = json!({ "project_id": PROJECT, "template": "reminder", "title": "d", "params": { "message": "uno" }, "recurrence": once, "request_id": "z" });
    let left = "INSERT INTO schedule_run_attempts(run_id,generation,phase,profile,cli_pid,cli_started,boot_id,state,started_at,deadline_at) SELECT id,90,'synthesize','synthesis',77,'x','previous','running',created_at,created_at FROM schedule_runs";
    let steps = [
        json!({ "clock": "2026-09-04T13:20:07.123Z" }),
        json!({ "sql": format!("INSERT INTO entities(id,kind,title) VALUES('{PROJECT}','project','Alfa')") }),
        json!({ "tool": "schedule_create", "agent": agent, "args": reminder }),
        json!({ "clock": "2026-09-04T13:22:00.000Z" }),
        json!({ "run": "tick" }),
        json!({ "sql": left }),
        json!({ "process": 77, "started": "x" }),
        json!({ "fake": { "inspect": "never" } }),
        json!({ "run": "leave" }),
    ];
    let folder = std::env::temp_dir().join(format!("hub-clock-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    let lines = ours(&folder, &steps, "UTC").await;
    std::fs::remove_dir_all(&folder).unwrap();
    // The next start finds it as it was.
    assert!(
        lines[steps.len() + 3].contains(r#""state":"running""#),
        "{lines:#?}"
    );
}
