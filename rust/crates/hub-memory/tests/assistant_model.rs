//! The project model of the assistants against 1.0.3: who may run a turn, what is asked and what is
//! accepted. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;
#[path = "common/stand_in.rs"]
mod stand_in;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, reference};
use hub_contracts::ContractError;
use hub_contracts::assistants::PROFILE;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse_date, stringify};
use hub_memory::ai::{AiConfig, Embeddings, Extracted, Extraction, Infer, PdfPage, Usage};
use hub_memory::assistants::model::{AgentModel, Expected, Turn};
use hub_memory::assistants::project_model::{Gap, ProjectModel};
use hub_memory::assistants::sessions::{AssistantSessions, Ports};
use hub_memory::assistants::terminal::{Terminal, TerminalAnswer, TerminalInput};
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{Cancel, Clock, Error, JobFailure, Reply};
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    stopped: AtomicBool,
    script: Mutex<Value>,
    calls: Mutex<Vec<Value>>,
}

impl World {
    fn call(&self, name: &str, value: Value) {
        self.calls.lock().unwrap().push(json!([name, value]));
    }

    fn script(&self) -> Value {
        self.script.lock().unwrap().clone()
    }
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

impl Infer for World {
    fn embed<'a>(
        &'a self,
        _: &'a AiConfig,
        _: Vec<String>,
        _: bool,
        _: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }

    fn extract<'a>(
        &'a self,
        _: &'a AiConfig,
        asked: &'a Extraction,
        _: &'a Cancel,
    ) -> Reply<'a, Extracted, JobFailure> {
        Box::pin(async move {
            // What comes before the instructions of the turn is the same for every extraction.
            let (_, prompt) = asked.system.rsplit_once("}. ").unwrap();
            self.call(
                "extract",
                json!({ "prompt": prompt, "input": asked.content.to_serde(), "schema": stringify(&asked.schema) }),
            );
            let script = self.script();
            if let Some(message) = script["fail"].as_str() {
                return Err(ContractError::new(502, message.to_owned()).into());
            }
            let usage = Usage {
                input_tokens: 7.0,
                output_tokens: 8.0,
                model: "api-model".to_owned(),
            };
            Ok(Extracted {
                answer: script["value"].clone(),
                usage,
            })
        })
    }

    fn pdf_page<'a>(&'a self, _: Vec<u8>, _: u32, _: &'a Cancel) -> Reply<'a, PdfPage> {
        Box::pin(async { Err(ContractError::internal()) })
    }
}

struct Scripted(Arc<World>);

impl Terminal for Scripted {
    fn run<'a>(&'a self, input: TerminalInput, _: &'a Cancel) -> Reply<'a, TerminalAnswer, Error> {
        Box::pin(async move {
            // The client of Claude Code is not given the dialect.
            let dialect = "\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",";
            let schema = stringify(&input.schema).replacen(dialect, "", 1);
            self.0.call(
                "claude",
                json!({ "prompt": input.prompt, "schema": schema }),
            );
            let value = JsValue::from(&self.0.script()["value"]);
            if !(input.accepts)(&value) {
                let message =
                    "La respuesta de Claude Code no cumple el esquema solicitado por el asistente.";
                return Err(ContractError::new(502, message).into());
            }
            Ok(TerminalAnswer {
                value,
                session: Some("s1".to_owned()),
                input_tokens: 3.0,
                output_tokens: 4.0,
            })
        })
    }
}

const PROJECT: &str = "11111111-1111-4111-8111-111111111111";
const LOCAL: &str = "22222222-2222-4222-8222-222222222222";

fn settings(value: Value) -> Value {
    json!({ "sql": format!("INSERT INTO settings(key,value) VALUES('ai','{value}') ON CONFLICT(key) DO UPDATE SET value=excluded.value") })
}

fn turn(project: &str, expected: Value, remote: bool, value: Value) -> Value {
    json!({
        "turn": {
            "role": "secretary", "project": project, "prompt": "Indicación del turno",
            "input": { "question": "¿Sale?", "evidence": [{ "id": "m1" }] },
            "expected": expected, "remote": remote, "owner": remote,
        },
        "script": { "value": value },
    })
}

fn steps() -> Vec<Value> {
    let project = |id: &str, data: Value| json!({ "sql": format!("INSERT INTO entities(id,kind,title,data) VALUES('{id}','project','Proyecto \"Uno\"','{data}')") });
    let mut steps = vec![
        json!({ "clock": "2026-09-06T01:30:00.000Z" }),
        project(PROJECT, json!({})),
        project(LOCAL, json!({ "remote_processing": false })),
    ];
    let assessment = |citations: Value| json!({ "kind": "assessment", "citations": citations });
    let assessed = |citations: Value| json!({ "relevant": true, "status": "supported", "explanation": "Sí", "draft": "Va", "citations": citations, "urgency": 4, "extra": 1 });
    let work = json!({ "kind": "work", "citations": ["m1", "m2"] });
    let worked = |citations: Value| json!({ "summary": "Hecho", "criteria": [], "missing": [], "citations": citations, "delegate": [] });
    let edits = json!({ "ready": false, "criteria": ["a"], "summary": "Falta", "changes": [] });
    let chat = json!({ "reply": "Hola", "delegate": null });
    let answers = |remote: bool| {
        vec![
            turn(
                PROJECT,
                assessment(json!(["m1"])),
                remote,
                assessed(json!(["m1"])),
            ),
            turn(
                PROJECT,
                assessment(json!(["m1"])),
                remote,
                assessed(json!(["m1", "zz"])),
            ),
            turn(PROJECT, assessment(json!([])), remote, assessed(json!([]))),
            turn(
                PROJECT,
                assessment(json!([])),
                remote,
                assessed(json!(["m1"])),
            ),
            turn(PROJECT, work.clone(), remote, worked(json!(["m2"]))),
            turn(PROJECT, work.clone(), remote, worked(json!(["no"]))),
            turn(PROJECT, json!({ "kind": "edits" }), remote, edits.clone()),
            turn(
                PROJECT,
                json!({ "kind": "edits" }),
                remote,
                json!({ "ready": "no" }),
            ),
            turn(PROJECT, json!({ "kind": "chat" }), remote, chat.clone()),
            turn(
                PROJECT,
                json!({ "kind": "chat" }),
                remote,
                json!({ "reply": "" }),
            ),
        ]
    };
    let gaps = [
        json!({ "gap": PROJECT }),
        json!({ "gap": LOCAL }),
        json!({ "external": true }),
    ];
    let usage = json!({ "dump": "SELECT project_id,role,model,input,output,at,local_day,owner_turn,measured FROM assistant_usage ORDER BY rowid" });

    for stored in [
        json!({ "extraction": "disabled" }),
        json!({ "extraction": "ollama", "extraction_model": "llama", "ollama_url": "http://127.0.0.1:11434" }),
        json!({ "extraction": "ollama", "extraction_model": "llama", "ollama_url": "http://models.example.test" }),
        json!({ "extraction": "deepseek", "extraction_model": "ds", "remote_processing_enabled": false }),
        json!({ "extraction": "deepseek", "extraction_model": "ds", "remote_processing_enabled": true }),
    ] {
        steps.push(settings(stored));
        steps.extend(gaps.clone());
        steps.push(turn(
            PROJECT,
            assessment(json!(["m1"])),
            true,
            assessed(json!(["m1"])),
        ));
        steps.push(turn(
            PROJECT,
            assessment(json!(["m1"])),
            false,
            assessed(json!(["m1"])),
        ));
        steps.push(turn(
            LOCAL,
            assessment(json!(["m1"])),
            true,
            assessed(json!(["m1"])),
        ));
    }
    steps.extend(answers(true));
    let mut failed = turn(PROJECT, assessment(json!([])), true, json!({}));
    failed["script"] = json!({ "fail": "No respondió" });
    steps.push(failed);
    steps.push(json!({ "allowed": false }));
    steps.push(turn(
        PROJECT,
        assessment(json!([])),
        true,
        assessed(json!([])),
    ));
    steps.push(json!({ "allowed": true }));
    steps.push(usage.clone());

    steps.push(settings(json!({ "extraction": "claude_code", "extraction_model": "sonnet", "remote_processing_enabled": true })));
    steps.extend(answers(true));
    steps.push(turn(
        "33333333-3333-4333-8333-333333333333",
        assessment(json!([])),
        true,
        json!({}),
    ));
    steps.push(usage);
    steps
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<Value> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let store = Store::new(context);
    let sessions = AssistantSessions::new(
        store.clone(),
        Arc::new(Scripted(world.clone())),
        Ports::default(),
    );
    let flag = world.clone();
    let allowed = Arc::new(move || !flag.stopped.load(Ordering::SeqCst));
    let model = ProjectModel::new(store.clone(), world.clone(), sessions, allowed);
    let profile = PROFILE.parse(Some(&json!({}))).unwrap();
    let db = &store.context.db;
    let mut lines = Vec::new();
    for step in steps {
        *world.script.lock().unwrap() = step["script"].clone();
        world.calls.lock().unwrap().clear();
        let answer: Result<Value, Error> = async {
            if let Some(time) = step["clock"].as_str() {
                world.now.store(parse_date(time).unwrap(), Ordering::SeqCst);
            } else if let Some(query) = step["sql"].as_str() {
                let query = query.to_owned();
                write(db, move |sql| Ok(sql.query(&query, &[]).map(drop)?)).await?;
            } else if let Some(query) = step["dump"].as_str() {
                let query = query.to_owned();
                let rows = write(db, move |sql| jsons(&sql.query(&query, &[])?)).await?;
                return Ok(rows.to_serde());
            } else if let Some(allowed) = step["allowed"].as_bool() {
                world.stopped.store(!allowed, Ordering::SeqCst);
            } else if let Some(project) = step["gap"].as_str() {
                return Ok(match model.gap(project).await? {
                    Some(Gap::Disabled) => json!("disabled"),
                    Some(Gap::Local) => json!("local"),
                    None => Value::Null,
                });
            } else if step["external"] == true {
                return Ok(json!(model.external().await?));
            } else {
                let asked = &step["turn"];
                let ids = asked["expected"]["citations"].as_array();
                let citations: Vec<String> = ids
                    .into_iter()
                    .flatten()
                    .map(|id| id.as_str().unwrap().to_owned())
                    .collect();
                let expected = match asked["expected"]["kind"].as_str().unwrap() {
                    "assessment" => Expected::Assessment { citations },
                    "work" => Expected::Work { citations },
                    "edits" => Expected::Edits,
                    _ => Expected::Chat,
                };
                let turn = Turn {
                    role: asked["role"].as_str().unwrap(),
                    project: asked["project"].as_str().unwrap(),
                    profile: &profile,
                    prompt: asked["prompt"].as_str().unwrap(),
                    input: JsValue::from(&asked["input"]),
                    expected,
                    remote_allowed: asked["remote"] == true,
                    owner: asked["owner"] == true,
                    conversation: None,
                    team: false,
                    worktree: None,
                };
                return Ok(model.run(turn, &Cancel::never()).await?.to_serde());
            }
            Ok(Value::Null)
        }
        .await;
        let answer = answer.unwrap_or_else(|error| json!({ "error": error.to_string() }));
        let calls = world.calls.lock().unwrap().clone();
        lines.push(json!({ "answer": answer, "calls": calls }));
    }
    lines
}

#[tokio::test(flavor = "multi_thread")]
async fn turns_of_the_project_model_match() {
    let folder = std::env::temp_dir().join(format!("hub-model-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    let programs = folder.join("programs");
    for path in [&mine, &theirs, &programs] {
        std::fs::create_dir_all(path).unwrap();
    }
    // It leaves what it was asked beside itself.
    let claude = programs.join("claude.cjs");
    std::fs::copy(fixtures().join("assistant-model-claude.cjs"), &claude).unwrap();
    stand_in::stand_in(&programs, "claude", &claude);
    let file = folder.join("steps.json");
    let steps = steps();
    std::fs::write(&file, serde_json::to_vec(&steps).unwrap()).unwrap();
    let output = reference(
        "assistant-model-reference.mjs",
        &[&theirs, &file, &programs],
    );
    let ours = ours(&mine, &steps).await;
    std::fs::remove_dir_all(&folder).unwrap();
    let expected: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(ours, expected, "line {at}: {}", steps[at]);
    }
    assert_eq!(ours.len(), expected.len());
}
