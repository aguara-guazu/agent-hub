//! The programs and services of the person against 1.0.3, with programs that stand in for theirs:
//! what each one is given, what is understood of its answer and what the person reads when it
//! fails. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;
#[path = "../../hub-memory/tests/common/files.rs"]
mod files;
#[path = "../../hub-memory/tests/common/stand_in.rs"]
mod stand_in;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use common::Folder;
use hub_core::assembly::Absent;
use hub_engines::{Key, OpenCode, Person, Programs, Services, Session, TeamCatalog};
use hub_js::JsValue;
use hub_memory::agents::teams::Catalog as _;
use hub_memory::ai::{AiConfig, Extracted, Extraction, Infer as _};
use hub_memory::clis::Cli;
use hub_memory::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
use hub_memory::engines::{Engines as _, Program};
use hub_memory::{Cancel, JobFailure, Reply};
use regress::Regex;
use serde_json::{Value, json};

const PROGRAMS: [&str; 4] = ["claude", "codex", "kiro-cli", "opencode"];

type Told = Arc<Mutex<Vec<Value>>>;

/// The answers that the services give, in their order.
struct Fake {
    answers: Mutex<Vec<Value>>,
    told: Told,
    /// For OpenCode, that answers in this computer.
    real: hub_core::web::Network,
}

impl Web for Fake {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        if request.url.starts_with("http://127.0.0.1:") && !request.url.contains(":11434/") {
            return self.real.send(request);
        }
        Box::pin(async move {
            let mut headers = serde_json::Map::new();
            for (name, value) in request.headers {
                headers.insert(name.to_owned(), value.into());
            }
            let body = match request.body {
                Some(WebBody::Json(body)) => {
                    headers.insert("Content-Type".to_owned(), "application/json".into());
                    body.to_serde()
                }
                _ => Value::Null,
            };
            let asked = json!({ "url": request.url, "method": request.method, "headers": headers, "body": body });
            self.told.lock().unwrap().push(asked);
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() {
                return Err(JobFailure {
                    diagnostic: Some("no network".to_owned()),
                    ..JobFailure::default()
                });
            }
            let answer = answers.remove(0);
            let raw = answer["raw"].as_str().map(str::to_owned);
            Ok(WebAnswer {
                status: answer["status"].as_u64().unwrap_or(200) as u16,
                headers: Vec::new(),
                body: raw.unwrap_or_else(|| answer["body"].to_string()).into(),
            })
        })
    }
}

struct Follower(Told);

impl Session for Follower {
    fn required(&self) {
        self.0
            .lock()
            .unwrap()
            .push(json!({ "session": "required" }));
    }
    fn working(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.0.lock().unwrap().push(json!({ "session": "working" }));
        Box::pin(async {})
    }
}

struct Ours {
    folder: PathBuf,
    told: Told,
    web: Arc<Fake>,
    keys: Arc<Mutex<Value>>,
    engines: Person<Absent>,
    catalog: TeamCatalog,
}

fn evidence() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
        "properties": { "code": { "type": "string" } }, "required": ["code"],
        "additionalProperties": false,
    })
}

fn asked(content: Value, schema: &Value) -> Extraction {
    let schema = if schema.is_null() {
        &evidence()
    } else {
        schema
    };
    Extraction {
        system: "Read.".to_owned(),
        content: JsValue::from(&content),
        schema: JsValue::from(schema),
    }
}

fn read(extracted: Extracted) -> Value {
    let usage = extracted.usage;
    json!({ "value": extracted.answer, "usage": { "model": usage.model, "input_tokens": usage.input_tokens, "output_tokens": usage.output_tokens } })
}

fn cli(value: &Value) -> Cli {
    Cli::named(value.as_str().unwrap()).unwrap()
}

/// `work`, with the clock `limit` ahead once the program has had time to get what it is given.
async fn late<T>(limit: u64, work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    tokio::select! {
        done = &mut work => return done,
        () = tokio::time::sleep(Duration::from_millis(1500)) => {}
    }
    ahead(limit * 1000).await;
    work.await
}

async fn ahead(millis: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(millis)).await;
    tokio::time::resume();
}

impl Ours {
    fn new(folder: &Path) -> Self {
        let told = Told::default();
        let keys = Arc::new(Mutex::new(json!({})));
        let key = |name: &'static str| -> Key {
            let keys = keys.clone();
            Arc::new(move || keys.lock().unwrap()[name].as_str().map(str::to_owned))
        };
        let web = Arc::new(Fake {
            answers: Mutex::default(),
            told: told.clone(),
            real: hub_core::web::Network::new().unwrap(),
        });
        let host = vec![
            env!("CARGO_BIN_EXE_agenthub-core").into(),
            "cli-host".into(),
        ];
        let (home, memory) = (folder.join("home"), folder.join("memory"));
        let programs = Programs::new(host.clone(), &home, &memory, key("kiro"));
        programs.follow(Arc::new(Follower(told.clone())));
        let programs = Arc::new(programs);
        for cli in Cli::ALL {
            let found = programs.executable(cli).unwrap();
            assert!(found.starts_with(folder), "{found:?}");
        }
        Self {
            folder: folder.to_owned(),
            catalog: TeamCatalog(programs.clone()),
            engines: Person {
                programs,
                opencode: OpenCode::new(host, &home, &memory, web.clone()),
                services: Services::new(web.clone(), key("deepseek")),
                native: Absent,
            },
            told,
            web,
            keys,
        }
    }

    /// Cancels `work` once the programs were given `part`.
    async fn cut<T>(&self, part: &str, work: impl AsyncFnOnce(Cancel) -> T) -> T {
        let (handle, cancel) = Cancel::pair();
        let given = async {
            let record = self.folder.join("record.jsonl");
            while !std::fs::read_to_string(&record).is_ok_and(|told| told.contains(part)) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            handle.cancel();
        };
        tokio::join!(work(cancel), given).0
    }

    async fn run(&self, step: &[Value]) -> Result<Value, JobFailure> {
        let never = Cancel::never();
        let (programs, opencode) = (&self.engines.programs, &self.engines.opencode);
        let text = |at: usize| step.get(at).and_then(Value::as_str).unwrap_or_default();
        let whole = |at: usize| step.get(at).cloned().unwrap_or_default();
        let nandu = |schema: &Value| asked(json!({ "text": "ñandú" }), schema);
        let shown = |value: JsValue| Ok(value.to_serde());
        match text(0) {
            "script" => {
                std::fs::write(self.folder.join("script.json"), step[1].to_string()).unwrap();
                Ok(Value::Null)
            }
            "key" => {
                self.keys.lock().unwrap()[text(1)] = whole(2);
                Ok(Value::Null)
            }
            "away" | "back" => {
                let (there, away) = (
                    self.folder.join("bin").join(stand_in::file(text(1))),
                    self.folder.join(text(1)),
                );
                let (from, to) = if text(0) == "away" {
                    (there, away)
                } else {
                    (away, there)
                };
                std::fs::rename(from, to).unwrap();
                Ok(Value::Null)
            }
            "ahead" => {
                ahead(step[1].as_u64().unwrap()).await;
                Ok(Value::Null)
            }
            "status" => {
                let program = Program::named(text(1)).unwrap();
                shown(self.engines.program(program, &never).await?)
            }
            "fleet" => shown(programs.fleet_status(cli(&step[1])).await.json()),
            "test" => shown(
                programs
                    .test(cli(&step[1]), text(2), text(3), &never)
                    .await?,
            ),
            "extract" => {
                let asked = nandu(&whole(4));
                let read_ = programs.extract(cli(&step[1]), (text(2), text(3)), &asked, &never);
                Ok(read(read_.await?))
            }
            "late" => {
                let asked = nandu(&Value::Null);
                let work = programs.extract(cli(&step[1]), (text(2), ""), &asked, &never);
                Ok(read(late(180, work).await?))
            }
            "together" => {
                let all = step[4].as_array().unwrap().iter();
                let all: Vec<_> = all
                    .map(|n| asked(json!({ "n": n }), &Value::Null))
                    .collect();
                let chosen = (text(2), text(3));
                let [one, two, three] =
                    [0, 1, 2].map(|at| programs.extract(cli(&step[1]), chosen, &all[at], &never));
                let (one, two, three) = tokio::join!(one, two, three);
                Ok(json!([read(one?), read(two?), read(three?)]))
            }
            "catalog" => shown(self.catalog.view().await?),
            "choose" => {
                let effort = step.get(3).and_then(Value::as_str);
                shown(self.catalog.validate(text(1), text(2), effort).await?)
            }
            "open status" => shown(opencode.status().await),
            "open silent" => shown(late(60, opencode.status()).await),
            "open test" => shown(opencode.test(text(1), text(2), &never).await?),
            "open extract" => {
                let asked = nandu(&whole(3));
                Ok(read(
                    opencode.extract((text(1), text(2)), &asked, &never).await?,
                ))
            }
            "open rest" => {
                // What closes it was put to sleep by the end of its last use.
                tokio::time::sleep(Duration::from_millis(200)).await;
                ahead(step[1].as_u64().unwrap()).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(Value::Null)
            }
            "open close" => {
                opencode.close().await;
                Ok(Value::Null)
            }
            "cut" => {
                let (asked, cli) = (nandu(&Value::Null), cli(&step[1]));
                let work = async |cancel: Cancel| {
                    programs.extract(cli, (text(2), ""), &asked, &cancel).await
                };
                Ok(read(self.cut(text(3), work).await?))
            }
            "open cut" => {
                let asked = nandu(&Value::Null);
                let work =
                    async |cancel: Cancel| opencode.extract((text(1), ""), &asked, &cancel).await;
                Ok(read(self.cut(text(2), work).await?))
            }
            "web" => {
                *self.web.answers.lock().unwrap() = step[2].as_array().unwrap().clone();
                self.keys.lock().unwrap()["deepseek"] = whole(3);
                let config = AiConfig {
                    extraction: step[1]["extraction"].as_str().unwrap_or("disabled").into(),
                    extraction_model: step[1]["extraction_model"]
                        .as_str()
                        .unwrap_or_default()
                        .into(),
                    ollama_url: step[1]["ollama_url"]
                        .as_str()
                        .unwrap_or("http://127.0.0.1:11434")
                        .into(),
                    embedding_model: step[1]["embedding_model"]
                        .as_str()
                        .unwrap_or_default()
                        .into(),
                    ..AiConfig::default()
                };
                if !config.embedding_model.is_empty() {
                    let texts = vec!["uno".to_owned(), "dos".to_owned()];
                    let told = self.engines.embed(&config, texts, false, &never).await?;
                    return Ok(json!({ "model": told.model, "vectors": told.vectors }));
                }
                let asked = nandu(&Value::Null);
                Ok(read(self.engines.extract(&config, &asked, &never).await?))
            }
            other => panic!("unknown step {other}"),
        }
    }
}

fn answered(answer: Result<Value, JobFailure>) -> Value {
    match answer {
        Ok(answer) => json!({ "ok": answer }),
        Err(JobFailure {
            error: Some(error), ..
        }) => {
            json!({ "status": error.status, "message": error.message, "code": error.code, "transient": error.transient })
        }
        Err(JobFailure {
            diagnostic: None, ..
        }) => json!({ "other": "cut" }),
        Err(_) => json!({ "other": "unknown" }),
    }
}

/// Runs in a process of its own, whose environment has nothing of the person.
#[test]
#[ignore = "it is the other half of the comparison"]
fn the_engines_of_this_side() {
    let folder = PathBuf::from(std::env::var_os("STAND_IN").unwrap());
    let steps = std::fs::read_to_string(folder.join("steps.json")).unwrap();
    let steps: Vec<Vec<Value>> = serde_json::from_str(&steps).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let results = runtime.block_on(async {
        let ours = Ours::new(&folder);
        let mut results = Vec::new();
        for step in &steps {
            let answer = answered(ours.run(step).await);
            let mut told: Vec<Value> = std::mem::take(&mut ours.told.lock().unwrap());
            let record = folder.join("record.jsonl");
            if let Ok(lines) = std::fs::read_to_string(&record) {
                told.extend(
                    lines
                        .lines()
                        .map(|line| serde_json::from_str(line).unwrap()),
                );
                std::fs::remove_file(record).unwrap();
            }
            results.push(json!({ "answer": answer, "told": told }));
        }
        ours.engines.opencode.close().await;
        results
    });
    let results = Value::Array(results).to_string();
    std::fs::write(folder.join("ours.json"), results).unwrap();
}

fn step(what: &str, rest: Value) -> Value {
    let mut step = vec![json!(what)];
    step.extend(rest.as_array().unwrap().iter().cloned());
    Value::Array(step)
}

fn claude_models(answer: &Value) -> Value {
    json!({ "when": "--input-format", "talk": [["initialize", [
        { "type": "system" }, "\n",
        { "type": "control_response", "response": { "request_id": "another" } },
        { "type": "control_response", "response": answer },
    ]]] })
}

fn claude_says(result: &str) -> Value {
    json!({ "type": "result", "subtype": "success", "is_error": false, "result": result, "usage": {
        "input_tokens": 10, "cache_read_input_tokens": 5, "cache_creation_input_tokens": 1, "output_tokens": 3,
    }, "modelUsage": { "claude-x": {} } })
}

fn kiro_says(text: &str) -> Value {
    json!({ "type": "runFinished", "data": { "status": "success", "stopReason": "end_turn", "sessionId": "ses-1", "finalText": text } })
}

const GOOD: &str = r#"{"code":"AGENTHUB_OK"}"#;

fn known_models() -> Value {
    json!({
        "claude": [claude_models(&json!({ "request_id": "models", "subtype": "success", "response": { "models": [
            { "value": "default", "resolvedModel": "claude-x", "displayName": "X", "description": "  The one  ", "supportsEffort": true, "supportedEffortLevels": ["low", "high", "high", "odd"], "context_window_tokens": 200000 },
            { "value": "opus", "isDefault": true, "supportedEffortLevels": ["low"], "context_window_tokens": 1.5, "rate_multiplier": "2" },
            { "value": "large", "context_window_tokens": 9_007_199_254_740_991_u64, "rate_multiplier": 0 },
            { "value": "endless", "context_window_tokens": 9_007_199_254_740_992_u64, "rate_multiplier": "Infinity" },
            { "value": "-bad" }, { "value": 7 }, { "value": "two words" },
            { "value": "again", "resolvedModel": "claude-x", "displayName": "X two" },
        ] } })), { "when": "", "out": [claude_says(GOOD)] }],
        "codex": [{ "when": "app-server", "talk": [
            ["\"initialize\"", [{ "method": "note" }, { "id": 0, "result": {} }]],
            ["cursor", [{ "id": 2, "result": { "data": [{ "id": "second", "hidden": false, "inputModalities": ["text"] }], "nextCursor": null } }]],
            ["model/list", [{ "id": 77, "result": {} }, { "id": 1, "result": { "nextCursor": "more", "data": [
                { "model": "gpt", "displayName": "GPT", "isDefault": true, "supportedReasoningEfforts": [{ "reasoningEffort": "low" }, { "reasoningEffort": "xhigh" }] },
                { "model": "hidden", "hidden": true }, { "model": "draws", "inputModalities": ["image"] },
            ] } }]],
        ] }, { "when": "", "out": [
            { "type": "item.completed", "item": { "type": "agent_message", "text": "before" } },
            { "type": "item.completed", "item": { "type": "agent_message", "text": GOOD } },
            { "type": "turn.completed", "usage": { "input_tokens": 15, "output_tokens": 3 } },
        ] }],
        "kiro-cli": [
            { "when": "acp", "talk": [
                ["\"initialize\"", [{ "jsonrpc": "2.0", "id": 0, "result": { "protocolVersion": 1 } }]],
                ["session/new", [{ "jsonrpc": "2.0", "id": 1, "result": { "sessionId": "sess_1", "configOptions": [
                    { "id": "mode", "options": [{ "value": "vibe" }] },
                    { "id": "model", "currentValue": "auto", "options": [
                        { "value": "auto", "name": "Auto", "description": " Native ", "_meta": { "kiro": { "rateMultiplier": 1, "hasEffort": false } } },
                        { "value": "claude-opus-5.5", "name": "Opus", "_meta": { "kiro": { "rateMultiplier": 2.2, "effortLevels": ["low", "max", 3] } } },
                        { "value": "claude-sonnet-5" }, { "value": "gpt-5.6-luna", "name": "" }, { "value": "--unsafe" }, { "value": "" },
                    ] },
                ] } }]],
            ] },
            { "when": "--list-models", "out": [{ "models": [
                { "model_id": "sonnet", "model_name": "Sonnet", "model_description": "Reads", "context_window_tokens": 1000, "rate_multiplier": 1.5, "supported_effort_levels": ["low", "high"] },
                { "model_id": "claude-opus-4.6" }, { "model_id": "gpt-5.6-sol", "model_name": null }, { "model_name": "nameless" },
            ] }] },
            { "when": "--delete-session" },
            { "when": "", "out": [{ "type": "metadata", "data": { "sessionId": "ses-1" } }, kiro_says(GOOD)] },
        ],
        "opencode": {
            "provider": { "body": { "connected": ["zen", "own"], "all": [
                { "id": "zen", "name": "Zen", "models": {
                    "chat/nested": { "name": "Ñandú", "variants": { "low": {}, "off": { "disabled": true }, "a b": {} } },
                    "old": { "status": "deprecated" }, "plain": { "capabilities": { "toolcall": false } },
                    "draws": { "capabilities": { "input": { "text": false } } }, "zeta": {},
                } },
                { "id": "own", "models": { "alfa": { "name": "Nadie" } } }, { "id": "away", "models": { "one": {} } },
            ] } },
            "turns": [{ "body": { "info": { "structured": { "code": "AGENTHUB_OK" }, "tokens": { "input": 10, "output": 5, "cache": { "read": 2, "write": 3 } } } } }],
        },
    })
}

/// The usual programs with other parts for one of them.
fn with(program: &str, parts: Value) -> Value {
    let mut script = known_models();
    let parts = parts.as_array().unwrap().iter().cloned();
    let usual = script[program].as_array().unwrap().iter().cloned();
    script[program] = parts.chain(usual).collect();
    step("script", json!([script]))
}

fn open_with(changes: Value) -> Value {
    let mut script = known_models();
    for (key, value) in changes.as_object().unwrap() {
        script["opencode"][key] = value.clone();
    }
    step("script", json!([script]))
}

const NAMES: [(&str, &str); 3] = [
    ("claude_code", "claude"),
    ("codex_cli", "codex"),
    ("kiro", "kiro-cli"),
];

/// Whether this computer has the program where both sides look for it besides `PATH`: without its
/// stand-in, the one of the person would run.
fn is_here(program: &str) -> bool {
    let mut folders = ["/opt/homebrew/bin", "/usr/local/bin"].iter();
    folders.any(|folder| Path::new(folder).join(program).exists())
}

/// What earlier runs left in the folder of the programs, of which one is old enough to go.
fn leave(folder: &Path) {
    let folder = folder.join("memory/cli-extraction");
    let old = std::time::SystemTime::now() - Duration::from_secs(3 * 3600);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("run-file"), "").unwrap();
    for name in ["run-old", "run-new", "kept"] {
        std::fs::create_dir(folder.join(name)).unwrap();
    }
    for name in ["run-old", "run-file", "kept"] {
        files::dated(&folder.join(name), old);
    }
}

fn names(folder: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut names: Vec<_> = entries
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Each side in a process of its own: what the person has here never gets in.
fn command(program: &Path, folder: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(stand_in::of_the_system(
            &folder.join("home"),
            &folder.join("tmp"),
        ))
        .env("PATH", stand_in::search_path(&folder.join("bin")))
        .env("STAND_IN", folder)
        .env("CLAUDECODE", "1")
        .env("CLAUDE_CODE_ENTRYPOINT", "cli")
        .env("CODEX_THREAD_ID", "another")
        .env("CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "another")
        .env("CLAUDE_CODE_EFFORT_LEVEL", "max")
        .env("AGENTHUB_JWT_SECRET", "synthetic")
        .env("OPENCODE_CONFIG", "/another")
        .env("OPENCODE_CONFIG_DIR", "/another")
        .env("KIRO_API_KEY", " of the environment ");
    command
}

fn prepare(folder: &Path) {
    for name in ["bin", "home", "memory", "tmp"] {
        std::fs::create_dir_all(folder.join(name)).unwrap();
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/engine.mjs");
    for name in PROGRAMS {
        stand_in::stand_in(&folder.join("bin"), name, &script);
    }
}

/// Numbers as JavaScript has them, keys in one order, and nothing of the folder of each side nor
/// of what comes before the instructions in every request to a service.
fn even(value: &Value) -> Value {
    match value {
        Value::Number(number) => {
            JsValue::from(&json!(number.to_string().parse::<f64>().unwrap())).to_serde()
        }
        Value::String(text) => {
            static OWN: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"^Business memory extractor[\s\S]*\}\. |^\S*[/\\]run-[\w-]+$").unwrap()
            });
            OWN.replace_all(text, "").into()
        }
        Value::Array(items) => items.iter().map(even).collect(),
        Value::Object(fields) => {
            let fields: BTreeMap<_, _> = fields.iter().map(|(key, it)| (key, even(it))).collect();
            json!(fields)
        }
        other => other.clone(),
    }
}

/// Without the instants, and with what several programs told at once in one order.
fn plain(steps: &[Value], results: &Value) -> Vec<String> {
    let results = results.as_array().unwrap().iter().zip(steps);
    let told = results.map(|(result, step)| {
        let mut result = even(result);
        if ["together", "catalog"].contains(&step[0].as_str().unwrap()) {
            let told = result["told"].as_array_mut().unwrap();
            told.sort_by_key(Value::to_string);
        }
        serde_json::to_string_pretty(&result).unwrap()
    });
    common::plain(told, false)
}

fn is_of_opencode(step: &Value) -> bool {
    step[0] == "script" || step[0].as_str().unwrap().starts_with("open ")
}

fn check(name: &str, steps: Vec<Value>) {
    let run = |side: &str, program: &Path, arguments: &[&std::ffi::OsStr]| {
        let place = Folder::new(&format!("engines-{name}-{side}"));
        // The home of a process on macOS is told without its links.
        let folder = hub_js::path::realpath_promises(&place.0).unwrap();
        prepare(&folder);
        leave(&folder);
        std::fs::write(folder.join("steps.json"), json!(steps).to_string()).unwrap();
        let output = command(program, &folder)
            .args(arguments)
            .args(
                (side == "theirs")
                    .then_some(
                        [folder.as_os_str(), folder.join("steps.json").as_os_str()]
                            .map(ToOwned::to_owned),
                    )
                    .into_iter()
                    .flatten(),
            )
            .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{errors}");
        let results = match side {
            "ours" => std::fs::read(folder.join("ours.json")).unwrap(),
            _ => output.stdout,
        };
        let pids = std::fs::read_to_string(folder.join("pids")).unwrap_or_default();
        let still = || -> Vec<String> {
            let noted = pids.lines().map(|line| line.split_once(' ').unwrap());
            noted
                .filter_map(|(pid, at)| stand_in::still(pid, at.parse().unwrap()))
                .collect()
        };
        let mut left = still();
        for _ in 0..50 {
            if left.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            left = still();
        }
        // `taskkill` does not reach all of them.
        let may_leave = cfg!(windows) && side == "theirs";
        assert!(left.is_empty() || may_leave, "{side} left {left:?} running");
        let mut left = names(&folder.join("memory/cli-extraction"));
        // Only the first program that runs removes it.
        if steps
            .iter()
            .all(|step| step[0] == "web" || is_of_opencode(step))
        {
            left.retain(|name| name != "run-old");
        }
        assert_eq!(left, ["kept", "run-file", "run-new"], "{side}");
        assert!(names(&folder.join("memory/opencode")).is_empty(), "{side}");
        let results = String::from_utf8(results).unwrap();
        plain(&steps, &serde_json::from_str(&results).unwrap())
    };
    let reference =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/engines-reference.mjs");
    let theirs = run("theirs", &stand_in::found("node"), &[reference.as_os_str()]);
    let own = ["--exact", "the_engines_of_this_side", "--ignored"].map(AsRef::as_ref);
    let ours = run("ours", &std::env::current_exe().unwrap(), &own);
    let mut different = Vec::new();
    for (step, (ours, theirs)) in steps.iter().zip(ours.iter().zip(&theirs)) {
        if ours != theirs {
            let told: String = step.to_string().chars().take(200).collect();
            let lines = ours.lines().zip(theirs.lines());
            let lines = lines.filter(|(ours, theirs)| ours != theirs).take(8);
            let lines: Vec<_> = lines
                .map(|(ours, theirs)| format!("  ours   {ours}\n  1.0.3  {theirs}"))
                .collect();
            different.push(format!("== {told}\n{}", lines.join("\n")));
        }
    }
    assert_eq!(theirs.len(), steps.len());
    assert!(
        different.is_empty(),
        "{} of {}\n{}",
        different.len(),
        steps.len(),
        different.join("\n")
    );
    if let Some(kept) = std::env::var_os("ENGINES_TRACE") {
        let all = steps.iter().zip(&ours);
        let all: String = all
            .map(|(step, told)| format!("== {step}\n{told}\n"))
            .collect();
        std::fs::write(Path::new(&kept).join(name), all).unwrap();
    }
}

#[test]
fn the_models_of_each_program() {
    let mut steps = vec![with("claude", json!([]))];
    for (cli, _) in NAMES {
        steps.extend([step("status", json!([cli])), step("fleet", json!([cli]))]);
    }
    steps.push(step("catalog", json!([])));
    for chosen in [
        json!(["claude_code", "claude-x", "high"]),
        json!(["claude_code", "opus"]),
        json!(["claude_code", "opus", "low"]),
        json!(["claude_code", "none"]),
        json!(["codex_cli", "gpt", "low"]),
        json!(["codex_cli", "second", ""]),
        json!(["kiro", "claude-sonnet-5", "max"]),
        json!(["kiro", "auto", "low"]),
        json!(["kiro", "gpt-5.6-luna"]),
        json!(["gemini_cli", "pro"]),
        json!(["opencode", "zen/zeta"]),
    ] {
        steps.push(step("choose", chosen));
    }
    let failed = |request: &str, answer: Value| json!({ "request_id": "models", "subtype": request, "response": answer });
    for (program, cli, part) in [
        (
            "claude",
            "claude_code",
            claude_models(&failed("error", json!({ "models": [] }))),
        ),
        (
            "claude",
            "claude_code",
            claude_models(&failed("success", json!({}))),
        ),
        (
            "claude",
            "claude_code",
            json!({ "when": "--input-format", "talk": [["initialize", ["not json\n"]]] }),
        ),
        (
            "claude",
            "claude_code",
            json!({ "when": "--input-format", "talk": [["initialize", ["null\n"]]] }),
        ),
        (
            "claude",
            "claude_code",
            json!({ "when": "--input-format", "talk": [], "leaves": "initialize", "exit": 1 }),
        ),
        (
            "claude",
            "claude_code",
            json!({ "when": "--input-format", "talk": [], "leaves": "initialize" }),
        ),
        (
            "codex",
            "codex_cli",
            json!({ "when": "app-server", "talk": [["initialize", [{ "id": 0, "error": { "message": "no" } }]]] }),
        ),
        (
            "codex",
            "codex_cli",
            json!({ "when": "app-server", "talk": [["\"initialize\"", [{ "id": 0, "result": {} }]], ["model/list", [{ "id": 1, "result": { "data": 4 } }]]] }),
        ),
        (
            "kiro-cli",
            "kiro",
            json!({ "when": "--list-models", "out": ["what"] }),
        ),
        (
            "kiro-cli",
            "kiro",
            json!({ "when": "--list-models", "out": [{ "models": 1 }] }),
        ),
        (
            "kiro-cli",
            "kiro",
            json!({ "when": "--list-models", "err": "please log in SECRET", "exit": 1 }),
        ),
    ] {
        steps.extend([
            with(program, json!([part])),
            step("status", json!([cli])),
            step("choose", json!([cli, "claude-x"])),
        ]);
    }
    steps.push(step("catalog", json!([])));
    for (cli, program) in NAMES {
        if !is_here(program) {
            steps.extend([
                step("away", json!([program])),
                step("status", json!([cli])),
                step("fleet", json!([cli])),
                step("choose", json!([cli, "claude-x"])),
                step("catalog", json!([])),
                step("back", json!([program])),
            ]);
        }
    }
    check("models", steps);
}

#[test]
fn the_models_of_kiro_for_a_team() {
    let acp = |greeting: Value, opened: Value| json!({ "when": "acp", "talk": [["\"initialize\"", greeting], ["session/new", opened]] });
    let fine = json!([{ "id": 0, "result": { "protocolVersion": 1 } }]);
    let error = |code: Value, message: &str| json!([{ "id": 0, "error": { "code": code, "message": message } }]);
    let update = |session: &str, models: Value| {
        json!({ "method": "session/update", "params": { "sessionId": session, "update": {
            "sessionUpdate": "config_option_update", "configOptions": [{ "id": "model", "options": models }],
        } } })
    };
    let list = |models: Value| json!({ "when": "--agent-engine v3 --list-models", "out": [{ "models": models }] });
    let one =
        json!([{ "model_id": "of the list" }, { "model_id": "listed", "model_name": "Listed" }]);
    let parts = [
        json!([acp(error(json!(-32000), "SECRET"), json!([]))]),
        json!([acp(error(json!(-32602), "Invalid SECRET"), json!([]))]),
        json!([acp(error(json!(-32603), "Session expired"), json!([]))]),
        json!([
            acp(error(json!(-32603), "unknown"), json!([])),
            list(one.clone())
        ]),
        json!([
            acp(error(json!(-32603), "unknown"), json!([])),
            list(json!([]))
        ]),
        json!([acp(
            json!([{ "id": 0, "result": { "protocolVersion": 2 } }]),
            json!([])
        )]),
        json!([acp(json!([{ "id": 0, "error": {} }]), json!([]))]),
        json!([acp(
            fine.clone(),
            json!([{ "id": 1, "error": { "code": -32000 } }])
        )]),
        json!([
            acp(fine.clone(), json!([{ "id": 1, "result": {} }])),
            list(one.clone())
        ]),
        // The models come apart, before or after the answer that names the session.
        json!([acp(
            fine.clone(),
            json!([
                update("sess_9", json!([{ "value": "another" }])), update("sess_1", json!([])), update("sess_1", json!([{ "value": "early" }])),
                { "id": 1, "result": { "sessionId": "sess_1", "configOptions": [{ "id": "model", "options": [{ "value": "late" }] }] } },
            ])
        )]),
        json!([acp(
            fine,
            json!([
                { "id": 1, "result": { "sessionId": "sess_1" } }, { "method": "session/update" },
                { "method": "session/update", "params": { "sessionId": "sess_1", "update": { "sessionUpdate": "config_option_update", "configOptions": "none" } } },
                { "method": "session/update", "params": { "sessionId": "sess_1", "update": { "sessionUpdate": "another", "configOptions": [{ "id": "model", "options": [{ "value": "of another" }] }] } } },
                update("sess_9", json!([{ "value": "another" }])), update("sess_1", json!([{ "value": "after" }])),
            ])
        )]),
        json!([{ "when": "acp", "talk": [], "leaves": "initialize", "exit": 2 }, { "when": "v3 --list-models", "err": "unknown option --agent-engine", "exit": 2 }]),
        json!([{ "when": "acp", "talk": [], "leaves": "initialize" }, { "when": "v3 --list-models", "err": "You are not logged in", "exit": 1 }]),
    ];
    let mut steps = vec![with("kiro-cli", json!([])), step("fleet", json!(["kiro"]))];
    for part in parts {
        // The last list is kept for a minute, and a failure leaves it until the next time.
        steps.extend([
            with("kiro-cli", part.clone()),
            step("fleet", json!(["kiro"])),
            step("ahead", json!([61_000])),
            step("fleet", json!(["kiro"])),
            step("fleet", json!(["kiro"])),
            step("ahead", json!([16_000])),
            step("fleet", json!(["kiro"])),
            with("kiro-cli", json!([])),
            step("ahead", json!([61_000])),
            step("fleet", json!(["kiro"])),
        ]);
    }
    // Installed, and without a model to choose.
    steps.extend([
        with(
            "kiro-cli",
            json!([acp(error(json!(-32000), "SECRET"), json!([]))]),
        ),
        step("ahead", json!([61_000])),
        step("catalog", json!([])),
        step("choose", json!(["kiro", "listed"])),
    ]);
    check("kiro", steps);
}

#[test]
fn what_each_program_reads() {
    let mut steps = vec![with("claude", json!([]))];
    for (cli, model, effort) in [
        ("claude_code", "claude-x", "high"),
        ("codex_cli", "gpt", "xhigh"),
        ("kiro", "sonnet", "low"),
    ] {
        steps.extend([
            step("test", json!([cli, model, ""])),
            step("extract", json!([cli, model, ""])),
            step("extract", json!([cli, model, effort])),
            step("extract", json!([cli, model, "medium"])),
            step("extract", json!([cli, "-model", ""])),
            step("ahead", json!([61_000])),
            step("together", json!([cli, model, effort, [1, 2, 3]])),
            step("extract", json!([cli, model, "", { "type": "object", "properties": { "code": { "type": "integer" } } }])),
        ]);
    }
    for key in ["\u{20}of the person ", "  ", ""] {
        steps.extend([
            step("key", json!(["kiro", key])),
            step("test", json!(["kiro", "sonnet", ""])),
        ]);
    }
    check("reads", steps);
}

#[test]
fn what_is_understood_of_each_answer() {
    let mut steps = Vec::new();
    let mut claude = |out: Value, model: &str| {
        steps.push(with("claude", json!([{ "when": "--model", "out": out }])));
        steps.push(step("extract", json!(["claude_code", model, ""])));
    };
    let changed = |change: Value| {
        let mut said = claude_says(GOOD);
        for (key, value) in change.as_object().unwrap() {
            said[key] = value.clone();
        }
        json!([said])
    };
    claude(json!([]), "claude-x");
    claude(
        json!(["text\n", { "type": "assistant" }, "[1]\n"]),
        "claude-x",
    );
    claude(
        changed(json!({ "is_error": true, "result": "usage limit reached" })),
        "claude-x",
    );
    claude(changed(json!({ "subtype": "error_max_turns" })), "claude-x");
    claude(
        changed(json!({ "structured_output": { "code": "of the output" } })),
        "claude-x",
    );
    claude(changed(json!({ "structured_output": null })), "claude-x");
    claude(changed(json!({ "result": 4 })), "claude-x");
    claude(changed(json!({ "result": "not json" })), "claude-x");
    claude(
        changed(json!({ "result": "```json\n{\"code\":\"fenced\"}\n```" })),
        "claude-x",
    );
    claude(
        changed(json!({ "result": " \n```\n{\"code\":\"fenced\"}\n```\n" })),
        "claude-x",
    );
    claude(
        changed(json!({ "result": "Here:\n```\n{\"code\":\"fenced\"}\n```" })),
        "claude-x",
    );
    claude(changed(json!({ "result": "{\"code\":4}" })), "claude-x");
    claude(
        changed(json!({ "result": "{\"code\":\"a\",\"more\":1}" })),
        "claude-x",
    );
    claude(
        changed(json!({ "usage": { "input_tokens": -1, "output_tokens": "3" } })),
        "claude-x",
    );
    claude(
        changed(json!({ "usage": null, "modelUsage": null })),
        "claude-x",
    );
    claude(
        changed(json!({ "modelUsage": { "a": {}, "b": {} } })),
        "claude-x",
    );
    for model in ["claude-y", "sonnet", "opus[1m]", "claude-x[1m]", "default"] {
        claude(json!([claude_says(GOOD)]), model);
    }
    claude(
        json!([{ "type": "assistant", "error": "authentication_failed" }, claude_says(GOOD)]),
        "claude-x",
    );
    claude(
        json!([{ "type": "assistant", "error": "authentication_failed" }, { "type": "result", "is_error": true }]),
        "claude-x",
    );
    let mut other = |cli: &str, program: &str, out: Value| {
        steps.push(with(program, json!([{ "when": "--model", "out": out }])));
        steps.push(step("extract", json!([cli, "gpt", ""])));
    };
    let message =
        json!({ "type": "item.completed", "item": { "type": "agent_message", "text": GOOD } });
    let done = json!({ "type": "turn.completed", "usage": {} });
    for out in [
        json!([]),
        json!(["what\n"]),
        json!([message]),
        json!([done]),
        json!([message, done, { "type": "item.completed", "item": { "type": "reasoning" } }]),
        json!([{ "type": "turn.failed", "error": "429" }, message, done]),
        json!([message, { "type": "error", "message": "stream failed" }, done]),
        json!([{ "type": "item.completed", "item": { "type": "agent_message" } }, done]),
    ] {
        other("codex_cli", "codex", out);
    }
    let finished = |change: Value| {
        let mut said = kiro_says(GOOD);
        for (key, value) in change.as_object().unwrap() {
            said["data"][key] = value.clone();
        }
        said
    };
    for out in [
        json!([]),
        json!(["what\n"]),
        json!([finished(
            json!({ "status": "error", "message": "quota was exceeded" })
        )]),
        json!([finished(json!({ "stopReason": "max_tokens" }))]),
        json!([finished(json!({ "finalTextTruncated": true }))]),
        json!([finished(json!({ "finalText": null }))]),
        json!([{ "type": "runFinished" }]),
        json!([finished(json!({ "sessionId": "not valid" }))]),
        json!([{ "data": { "sessionId": "first" } }, finished(json!({ "sessionId": "last_1" })), { "data": {} }]),
    ] {
        other("kiro", "kiro-cli", out);
    }
    // The session that stays is a failure even when the answer was good.
    steps.push(with(
        "kiro-cli",
        json!([{ "when": "--delete-session", "exit": 1, "err": "overloaded" }]),
    ));
    steps.push(step("extract", json!(["kiro", "gpt", ""])));
    check("answers", steps);
}

#[test]
fn why_each_program_fails() {
    let mut steps = Vec::new();
    for (cli, program) in NAMES {
        for said in [
            "rate limit SECRET",
            "You have hit your weekly limit",
            "usage limit",
            "quota has been exceeded",
            "Too many requests",
            "HTTP 429",
            "overloaded",
            "temporarily down",
            "502",
            "ECONNRESET",
            "timed out",
            "please log-in",
            "Sign in",
            "bad credentials",
            "API key",
            "403",
            "Unauthorized",
            "Forbidden",
            "model gone",
            "not found",
            "unknown option --effort",
            "unexpected argument",
            "set CLAUDE_CODE_GIT_BASH_PATH: 429",
            "boom SECRET",
            "",
        ] {
            steps.push(with(
                program,
                json!([{ "when": "--model", "err": said, "exit": 1 }]),
            ));
            steps.push(step("extract", json!([cli, "gpt", ""])));
        }
        steps.push(with(
            program,
            json!([{ "when": "--model", "err": "429", "exit": 1 }]),
        ));
        steps.push(step("test", json!([cli, "gpt", ""])));
        steps.push(with(program, json!([{ "when": "--model", "out": ["in what it writes: overloaded\n"], "err": "x", "exit": 3 }])));
        steps.push(step("extract", json!([cli, "gpt", ""])));
    }
    steps.push(with("claude", json!([{ "when": "--model", "exit": 1, "out": [{ "type": "assistant", "text": "429" }, { "type": "result", "text": "nothing" }] }])));
    steps.push(step("extract", json!(["claude_code", "gpt", ""])));
    steps.push(with("claude", json!([{ "when": "--model", "exit": 1, "out": [{ "type": "assistant", "error": "authentication_failed" }] }])));
    steps.push(step("test", json!(["claude_code", "gpt", ""])));
    steps.push(with("claude", json!([{ "when": "--model", "many": 9 }])));
    steps.push(step("extract", json!(["claude_code", "gpt", ""])));
    // Without its models nothing is known of an effort.
    steps.push(with(
        "claude",
        json!([{ "when": "--input-format", "talk": [], "leaves": "initialize", "exit": 1 }]),
    ));
    steps.push(step("extract", json!(["claude_code", "claude-x", "high"])));
    for (cli, program) in NAMES {
        steps.push(with(program, json!([{ "when": "--model", "hang": true }])));
        steps.push(step("late", json!([cli, "gpt"])));
        steps.push(step("cut", json!([cli, "gpt", "\"input\""])));
    }
    check("failures", steps);
}

#[test]
fn opencode_as_a_server() {
    let mut steps = vec![
        open_with(json!({})),
        step("open status", json!([])),
        step("open test", json!(["zen/chat/nested", ""])),
        step("open test", json!(["zen/chat/nested", "low"])),
        step("open test", json!(["zen/chat/nested", "off"])),
        step("open extract", json!(["away/one", ""])),
        step("open extract", json!(["own/alfa", ""])),
        step(
            "open extract",
            json!(["own/alfa", "", { "type": "string" }]),
        ),
        step("open close", json!([])),
    ];
    // A new server reads its part again.
    let mut turn = |turns: Value| {
        steps.extend([
            open_with(json!({ "turns": turns })),
            step("open extract", json!(["zen/zeta", ""])),
            step("open close", json!([])),
        ]);
    };
    let text = |text: &str, error: Value| json!({ "body": { "info": { "error": error, "tokens": { "input": 1 } }, "parts": [{ "type": "step" }, { "type": "text", "text": text }] } });
    let picky = json!({ "name": "APIError", "data": { "statusCode": 400, "message": "tool_choice is not supported" } });
    let omitted = json!({ "name": "StructuredOutputError" });
    turn(json!([{ "body": { "info": { "structured_output": { "code": "old" } } } }]));
    turn(json!([{ "body": { "info": {} } }]));
    turn(json!([{ "body": {} }]));
    turn(json!([text(GOOD, omitted.clone())]));
    turn(json!([
        text("no", omitted.clone()),
        text(GOOD, Value::Null)
    ]));
    turn(json!([
        text("no", omitted.clone()),
        text("{\"code\":1}", Value::Null)
    ]));
    turn(json!([
        text("no", omitted.clone()),
        text("still no", Value::Null)
    ]));
    turn(json!([
        text(GOOD, picky.clone()),
        text("```json\n{\"code\":\"fenced\"}\n```", Value::Null)
    ]));
    turn(json!([text(GOOD, picky), text(GOOD, omitted)]));
    turn(
        json!([{ "asks": [{ "id": "per_other", "sessionID": "ses_other" }, { "id": "per/1", "permission": "bash" }], "body": { "info": { "structured": { "code": "refused" } } } }]),
    );
    turn(json!([{ "asks": [{ "id": 4 }], "body": {} }]));
    turn(json!([{ "status": 500 }]));
    turn(json!([{ "status": 204 }]));
    turn(json!([{ "raw": "not json" }]));
    turn(json!([{ "crash": true }]));
    // The ones that only write are remembered while the hub lives.
    steps.extend([
        open_with(json!({})),
        step("open extract", json!(["zen/zeta", ""])),
        step("open close", json!([])),
        open_with(json!({ "turns": [{ "hang": true }] })),
        step("open cut", json!(["zen/chat/nested", "/message"])),
    ]);
    for part in [
        json!({ "provider": { "body": { "all": [] } } }),
        json!({ "provider": { "status": 401 } }),
        json!({ "provider": { "raw": "what" } }),
        json!({ "provider": { "body": { "all": [], "connected": [] } } }),
        json!({ "session": { "body": { "id": "another" } } }),
        json!({ "session": { "body": { "id": "ses_" } } }),
        json!({ "permission": { "body": {} }, "turns": [{ "hang": true }] }),
        json!({ "deleted": { "status": 500 } }),
        json!({ "leaves": true }),
    ] {
        steps.extend([
            open_with(part),
            step("open status", json!([])),
            step("open extract", json!(["zen/chat/nested", ""])),
            step("open close", json!([])),
        ]);
    }
    steps.extend([
        open_with(json!({ "silent": true })),
        step("open silent", json!([])),
    ]);
    check("opencode", steps);
}

#[test]
fn opencode_leaves_when_nobody_uses_it() {
    let read = || step("open extract", json!(["own/alfa", ""]));
    let steps = vec![
        open_with(json!({})),
        read(),
        step("open rest", json!([16_000])),
        read(),
        step("open rest", json!([16_000])),
        read(),
        step("open rest", json!([31_000])),
        read(),
        step("open close", json!([])),
    ];
    check("opencode-idle", steps);
}

#[test]
fn why_opencode_fails() {
    let mut turns = Vec::new();
    let error = |name: &str, data: Value| json!({ "body": { "info": { "error": { "name": name, "data": data } } } });
    for status in [400, 401, 402, 403, 404, 429, 500, 599, 600] {
        turns.push(error("APIError", json!({ "statusCode": status })));
    }
    for message in [
        "Streaming response failed: [503] Upstream error SECRET",
        "HTTP 429 now",
        "{\"status\": 402}",
        "{\"statusCode\":401}",
        "[200] fine",
        "overloaded",
        "try again",
        "socket hang up",
        "This free tier can only be used from within OpenCode",
        "boom SECRET",
    ] {
        turns.push(error("UnknownError", json!({ "message": message })));
    }
    for (name, data) in [
        ("ProviderAuthError", json!({})),
        ("ContextOverflowError", json!({})),
        ("MessageAbortedError", json!({})),
        ("Bad name", json!({})),
        ("APIError", json!({ "isRetryable": true })),
        (
            "APIError",
            json!({ "isRetryable": false, "statusCode": 418 }),
        ),
        ("APIError", json!({ "statusCode": "503" })),
        (
            "APIError",
            json!({ "statusCode": 400, "message": "tool_choice" }),
        ),
        ("APIError", json!(null)),
    ] {
        turns.push(error(name, data));
    }
    let mut steps = Vec::new();
    for turn in turns {
        steps.extend([
            open_with(json!({ "turns": [turn] })),
            step("open extract", json!(["zen/chat/nested", ""])),
            step("open close", json!([])),
        ]);
    }
    steps.extend([
        open_with(json!({ "turns": [error("APIError", json!({ "statusCode": 503 }))] })),
        step("open test", json!(["zen/chat/nested", ""])),
        step("open close", json!([])),
        open_with(
            json!({ "turns": [{ "body": { "info": { "structured": { "code": "ANOTHER" } } } }] }),
        ),
        step("open test", json!(["zen/chat/nested", ""])),
    ]);
    check("opencode-failures", steps);
}

#[test]
fn the_services() {
    let deepseek = json!({ "extraction": "deepseek", "extraction_model": "deepseek-flash" });
    let ollama = json!({ "extraction": "ollama", "extraction_model": "qwen", "ollama_url": "http://localhost:11434/" });
    let vectors = json!({ "embedding_model": "nomic" });
    let said = |reason: &str, content: Value| json!({ "body": { "model": "deepseek-flash-2", "choices": [{ "finish_reason": reason, "message": { "content": content } }], "usage": { "prompt_tokens": 7, "completion_tokens": 2 } } });
    let mut steps = Vec::new();
    let mut web = |config: &Value, answers: Value| {
        steps.push(step("web", json!([config, answers, "synthetic"])))
    };
    for answers in [
        json!([said("stop", json!(GOOD))]),
        json!([said("length", json!(GOOD))]),
        json!([said("stop", json!("no"))]),
        json!([said("stop", json!(null))]),
        json!([{ "body": {} }]),
        json!([{ "raw": "no" }]),
        json!([]),
        json!([{ "status": 429 }]),
        json!([{ "status": 500 }]),
        json!([{ "status": 402 }]),
        json!([{ "body": { "choices": [{ "finish_reason": "stop", "message": { "content": GOOD } }] } }]),
    ] {
        web(&deepseek, answers);
    }
    for answers in [
        json!([{ "body": { "model": "qwen:7b", "message": { "content": GOOD }, "prompt_eval_count": 9, "eval_count": 4 } }]),
        json!([{ "body": { "message": { "content": GOOD } } }]),
        json!([{ "body": {} }]),
        json!([]),
        json!([{ "status": 429 }]),
        json!([{ "status": 500 }]),
    ] {
        web(&ollama, answers);
    }
    web(
        &json!({ "extraction": "ollama", "ollama_url": "http://example.test:11434" }),
        json!([]),
    );
    for answers in [
        json!([{ "body": { "embeddings": [[0.5, 1], [2, -3.25]] } }]),
        json!([{ "body": { "embeddings": [[0.5]] } }]),
        json!([{ "body": { "embeddings": [[], []] } }]),
        json!([{ "body": { "embeddings": [[1, 2], [1]] } }]),
        json!([{ "body": { "embeddings": [[1], ["a"]] } }]),
        json!([{ "body": {} }]),
        json!([{ "status": 404 }]),
        json!([]),
        json!([{ "body": { "embeddings": [vec![0.5; 16_001], vec![0.5; 16_001]] } }]),
        json!([{ "body": { "embeddings": [vec![0.5; 16_000], vec![0.5; 16_000]] } }]),
    ] {
        web(&vectors, answers);
    }
    steps.push(step("web", json!([deepseek, [], null])));
    check("services", steps);
}
