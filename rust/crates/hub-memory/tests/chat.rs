//! The chat between agents with the same operations here and in 1.0.3, each on a memory of its own.
//! Needs `node`, `git` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use common::{Dice, context, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, stringify};
use hub_memory::agents::archive::Timing;
use hub_memory::agents::chat::Chat;
use hub_memory::agents::leadership::Actor;
use hub_memory::agents::runtime::{
    Output, Process, Programs, Reach, Readiness, Runtime, Undelivered, Workers,
};
use hub_memory::agents::sessions::Event;
use hub_memory::sql::jsons;
use hub_memory::store::Store;
use hub_memory::{AgentContext, Cancel, Error, Reply, Signals, Switches};
use hub_store::migrations::{MigrationOptions, migrate_file};
use regress::Regex;
use serde_json::{Value, json};

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

#[derive(Default)]
struct Toggles {
    alone: AtomicBool,
    unmeasured: Arc<AtomicBool>,
}

impl Switches for Toggles {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Sharing || !self.alone.load(Ordering::SeqCst)
    }
    fn collaboration(&self) -> bool {
        true
    }
}

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let id = uuid::Uuid::new_v4();
        let folder = std::env::temp_dir().join(format!("hub-chat-{name}-{id}"));
        std::fs::create_dir_all(&folder).unwrap();
        // The temporary folder is behind a link on macOS.
        Self(std::fs::canonicalize(folder).unwrap())
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The programs of the computer, as the last round found them, and what each one was told.
#[derive(Default)]
struct World {
    state: Mutex<Value>,
    sent: Mutex<Vec<String>>,
}

impl World {
    fn of(&self, key: &str) -> Value {
        self.state.lock().unwrap()[key].clone()
    }

    fn reached(&self, how: &str, to: &str, text: &str) -> Result<(), Undelivered> {
        self.sent.lock().unwrap().push(format!("{to}: {text}"));
        match self.of(how).as_str().unwrap() {
            "busy" => Err(Undelivered::Busy),
            "uncertain" => Err(Undelivered::Uncertain),
            "failed" => Err(Undelivered::Failed),
            _ => Ok(()),
        }
    }

    fn answered(&self, key: &str) -> Result<Value, ContractError> {
        match self.of(key) {
            value if value == "fail" => Err(ContractError::internal()),
            value => Ok(value),
        }
    }
}

impl Programs for World {
    fn queue<'a>(&'a self, conversation: &'a str, text: &'a str) -> Reply<'a, (), Undelivered> {
        Box::pin(async move { self.reached("queue", conversation, text) })
    }
    fn process(&self, _: u32) -> Reply<'_, Process> {
        Box::pin(async {
            Ok(match self.answered("process")?.as_str().unwrap() {
                "unknown" => Process::Unknown,
                "gone" => Process::Gone,
                born => Process::Born(born.to_owned()),
            })
        })
    }
}

impl Workers for World {
    fn wake<'a>(&'a self, session: &'a str, text: &'a str) -> Reply<'a, (), Undelivered> {
        Box::pin(async move { self.reached("wake", session, text) })
    }
    fn is_connected<'a>(&'a self, _: &'a str) -> Reply<'a, bool> {
        Box::pin(async { Ok(self.answered("connected")? == true) })
    }
    fn readiness<'a>(&'a self, _: &'a str) -> Reply<'a, Readiness> {
        Box::pin(async {
            Ok(match self.answered("readiness")?.as_str().unwrap() {
                "idle" => Readiness::Idle,
                "mid_turn" => Readiness::MidTurn,
                "busy" => Readiness::Busy,
                _ => Readiness::Unowned,
            })
        })
    }
    fn output<'a>(&'a self, _: &'a str) -> Reply<'a, Option<Output>> {
        Box::pin(async {
            let output = self.of("output");
            let of = |key: &str| Some(output[key].as_str()?.to_owned());
            Ok(of("at")
                .zip(of("turn"))
                .map(|(at, turn)| Output { at, turn }))
        })
    }
}

struct Side {
    chat: Chat,
    runtime: Runtime,
    world: Arc<World>,
    toggles: Arc<Toggles>,
    agents: Value,
    kept: HashMap<String, Value>,
}

impl Side {
    async fn sql(&self, query: String) -> Result<Vec<JsValue>, Error> {
        let rows = self
            .chat
            .write(move |room| jsons(&room.sql.query(&query, &[])?));
        let JsValue::Array(rows) = rows.await? else {
            panic!()
        };
        Ok(rows)
    }

    async fn lookup(&self, reference: &str) -> Value {
        if let Some(query) = reference.strip_prefix("@sql:") {
            let rows = self.sql(query.to_owned()).await.unwrap();
            let Some(JsValue::Object(row)) = rows.first() else {
                return Value::Null;
            };
            return row[0].1.to_serde();
        }
        let mut parts = reference[1..].split('.');
        let kept = self.kept.get(parts.next().unwrap());
        let start = kept.cloned().unwrap_or(Value::Null);
        parts.fold(start, |value, part| match part.parse::<usize>() {
            Ok(at) => value[at].clone(),
            Err(_) => value[part].clone(),
        })
    }

    async fn fill(&self, value: &Value) -> Value {
        match value {
            Value::String(text) if text.starts_with('@') => self.lookup(text).await,
            Value::Array(items) => {
                let mut filled = Vec::new();
                for item in items {
                    filled.push(Box::pin(self.fill(item)).await);
                }
                Value::Array(filled)
            }
            Value::Object(fields) => {
                let mut filled = serde_json::Map::new();
                for (key, item) in fields {
                    let value = Box::pin(self.fill(item)).await;
                    // What is not there is not asked for.
                    if !(value.is_null() && item.is_string() && key != "expected_leader_id") {
                        filled.insert(key.clone(), value);
                    }
                }
                Value::Object(filled)
            }
            other => other.clone(),
        }
    }

    fn agent(&self, name: &Value) -> Option<AgentContext> {
        let agent = self.agents.get(name.as_str()?)?;
        let text = |key: &str| agent[key].as_str().map(str::to_owned);
        Some(AgentContext {
            agent_id: text("agent_id")?,
            cli_kind: text("cli_kind")?,
            client: text("client")?,
            session_id: text("session_id")?,
            cwd: text("cwd"),
            orca_workspace_id: text("orca_workspace_id"),
        })
    }

    async fn does(&self, agent: &str, operation: &str, input: Value) -> Value {
        let asked = [json!(agent), json!(operation), input];
        self.run("call", &asked).await.unwrap().to_serde()
    }

    async fn run(&self, name: &str, args: &[Value]) -> Result<JsValue, Error> {
        let text = |at: usize| args.get(at).and_then(Value::as_str).map(str::to_owned);
        let input = args.first().cloned().unwrap_or(Value::Null);
        Ok(match name {
            "call" => {
                let (operation, raw) = (text(1).unwrap(), args.get(2).map(JsValue::from));
                let agent = self.agent(&args[0]);
                let asked = self.chat.call(&operation, raw.as_ref(), agent.as_ref());
                asked.await?
            }
            "hook" => {
                let of = |key: &str| args[1][key].as_str().map(str::to_owned);
                let event = Event {
                    key: of("session_key").unwrap(),
                    native: of("native_id").unwrap(),
                    name: of("event").unwrap(),
                    at: of("at").unwrap(),
                    turn: of("turn_id"),
                    process: args[1]["process_id"].as_f64(),
                    process_started: of("process_started"),
                    transport: of("transport"),
                    model: of("model"),
                    source: of("source"),
                };
                let agent = self.agent(&args[0]).unwrap();
                let told = self.chat.lifecycle(&agent, event).await?.told;
                let names = ["session", "channel", "team", "pending"];
                let told = names.map(|name| Some((name.into(), told.get(name)?.clone())));
                JsValue::Object(told.into_iter().flatten().collect())
            }
            "managed" => {
                let [session, event, at] = [0, 1, 2].map(|at| text(at).unwrap_or_default());
                let turn = text(3);
                let moved = self
                    .chat
                    .write(move |room| room.managed(&session, &event, &at, turn.as_deref()));
                if moved.await? {
                    self.chat.changed();
                }
                JsValue::Null
            }
            "remove" => {
                let user = text(1).unwrap();
                let removed = self
                    .chat
                    .write(move |room| room.delete_channel(&input, Actor::Person(&user)));
                let removed = removed.await?.0;
                self.chat.changed();
                removed
            }
            "restore" => {
                let id = text(0).unwrap_or_default();
                let restored = self.chat.write(move |room| room.restore_channel(&id));
                let restored = restored.await?;
                self.chat.changed();
                restored
            }
            "designate" => {
                let user = text(1).unwrap();
                let named = self.chat.write(move |room| room.designate(&input, &user));
                let named = named.await?.0;
                self.chat.changed();
                named
            }
            "kick" => {
                let user = text(1).unwrap();
                let kicked = self
                    .chat
                    .write(move |room| room.kick(&input, Actor::Person(&user)));
                let kicked = kicked.await?;
                self.chat.changed();
                kicked
            }
            "round" => {
                *self.world.state.lock().unwrap() = input;
                self.world.sent.lock().unwrap().clear();
                let log = self.chat.store.context.log.path().to_owned();
                let lines = || std::fs::read_to_string(&log).unwrap_or_default();
                let before = lines().len();
                self.runtime.round().await?;
                let lines = lines()[before..]
                    .lines()
                    .map(|line| hub_js::parse(line).unwrap())
                    .collect();
                let mut sent = self.world.sent.lock().unwrap().clone();
                sent.sort();
                JsValue::Array(vec![JsValue::from(&json!(sent)), JsValue::Array(lines)])
            }
            "wait" => {
                let (handle, cancel) = Cancel::pair();
                let (session, began) = (text(0).unwrap_or_default(), text(1));
                let waiting = self.runtime.wait(&session, began.as_deref(), &cancel);
                let leave = async {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    handle.cancel();
                };
                tokio::join!(waiting, leave).0?
            }
            "switch" => {
                let toggles = &self.toggles;
                let alone = input["sharing"] == false;
                toggles.alone.store(alone, Ordering::SeqCst);
                let unmeasured = input["usage"] == false;
                toggles.unmeasured.store(unmeasured, Ordering::SeqCst);
                JsValue::from(&json!({ "sharing": !alone, "usage": !unmeasured }))
            }
            "sql" => {
                self.sql(text(0).unwrap()).await?;
                JsValue::Null
            }
            "rows" => JsValue::Array(self.sql(text(0).unwrap()).await?),
            _ => panic!("{name}"),
        })
    }
}

/// How many arguments a step has before the name its answer is kept with.
fn arguments(name: &str) -> usize {
    match name {
        "call" => 3,
        "managed" => 4,
        "hook" | "remove" | "designate" | "kick" | "wait" => 2,
        _ => 1,
    }
}

fn opened(memory: &Path, agents: &Value) -> Side {
    let toggles = Arc::new(Toggles::default());
    let context = context(memory, toggles.clone(), Arc::new(Quiet));
    let unmeasured = toggles.unmeasured.clone();
    let quotas = Arc::new(move |_: &str| !unmeasured.load(Ordering::SeqCst));
    let timing = Timing {
        sweep_ms: 1,
        ..Timing::default()
    };
    let chat = Chat::new(Store::new(context), timing, quotas);
    let world = Arc::new(World::default());
    let seen = world.clone();
    let reach = Reach {
        programs: world.clone(),
        workers: Some(world.clone()),
        neighbours: None,
        allowed: Arc::new(move |agent: &str| {
            let refused = seen.of("refused");
            !refused
                .as_array()
                .is_some_and(|refused| refused.contains(&json!(agent)))
        }),
    };
    Side {
        runtime: Runtime::new(chat.clone(), reach),
        chat,
        world,
        toggles,
        agents: agents.clone(),
        kept: HashMap::new(),
    }
}

async fn ours(memory: &Path, agents: &Value, steps: &[Value]) -> Vec<String> {
    let mut side = opened(memory, agents);
    let mut answers = Vec::new();
    for step in steps {
        let step = step.as_array().unwrap();
        let (name, args) = (step[0].as_str().unwrap(), &step[1..]);
        let (args, keep) = args.split_at(args.len().min(arguments(name)));
        tokio::time::sleep(Duration::from_millis(2)).await;
        let args = side.fill(&json!(args)).await;
        let mut changes = side.chat.changes();
        changes.mark_unchanged();
        let answer = match side.run(name, args.as_array().unwrap()).await {
            Ok(answer) => answer,
            Err(error) => {
                let why = format!("{error:?}");
                let error = hub_contracts::ContractError::from(error);
                let refused = json!([error.status, error.message, error.code]);
                JsValue::from(&match error.status {
                    500 => json!({ "refused": refused, "why": why }),
                    _ => json!({ "refused": refused }),
                })
            }
        };
        let changed = changes.has_changed().unwrap();
        if let Some(keep) = keep.first().and_then(Value::as_str) {
            side.kept.insert(keep.to_owned(), answer.to_serde());
        }
        answers.push(stringify(&JsValue::Array(vec![
            answer,
            JsValue::Bool(changed),
        ])));
    }
    side.chat.store.context.db.close();
    answers
}

fn theirs(memory: &Path, file: &Path) -> Vec<String> {
    let output = Command::new("node")
        .arg(fixtures().join("chat-reference.mjs"))
        .args([memory, file])
        .env("REPOSITORY", repository())
        .envs([
            ("NODE_ENV", "test"),
            ("AGENTHUB_CHAT_ARCHIVE_SWEEP_MS", "1"),
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let answers = hub_js::parse(&String::from_utf8(output.stdout).unwrap()).unwrap();
    let JsValue::Array(answers) = answers else {
        panic!()
    };
    answers.iter().map(stringify).collect()
}

/// Without what is different in every run: the instants of this year, and the ids and hashes by
/// their order of appearance.
fn plain(answers: Vec<String>) -> Vec<String> {
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?<time>202[6-9]-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3,6}Z)",
            r#"|(?<age>(?<="(?:silent|inactive|offline|duration)_ms":)\d+)"#,
            // Both are written at once, in the same millisecond or in the next one.
            r#"|(?<sign>(?<="source":")(?:lease|last_seen)(?="))"#,
            r#"|(?<why>,"why":"(?:[^"\\]|\\.)*")"#,
            r"|(?<id>[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12})",
            r"|(?<hash>[0-9a-f]{64}|(?<=interhub:)[0-9a-f]{40}",
            // It is of who leads, whose id is different.
            r#"|(?<="leader_id":"[^{}]*"linked_team":(?:null|\{[^{}]*\}),"guidance_version":")[0-9a-f]{16})"#,
        ))
        .unwrap()
    });
    let mut known: HashMap<String, usize> = HashMap::new();
    let mut clean = |text: &str, learn: bool| {
        let (mut clean, mut end) = (String::new(), 0);
        for found in VARIABLE.find_iter(text) {
            clean.push_str(&text[end..found.start()]);
            end = found.end();
            let value = &text[found.range()];
            if found.named_group("time").is_some() {
                clean.push_str("TIME");
            } else if found.named_group("sign").is_some() {
                clean.push_str("SIGN");
            } else if found.named_group("age").is_some() {
                // The two sides do not run at the same instant.
                clean.push_str(&(value.parse::<u64>().unwrap() / 60_000).to_string());
            } else if found.named_group("why").is_some() {
                if std::env::var_os("CHAT_TRACE").is_some() {
                    eprintln!("{value}");
                }
            } else {
                let next = known.len();
                let number = match known.get(value) {
                    Some(number) => number.to_string(),
                    None if learn => {
                        known.insert(value.to_owned(), next);
                        next.to_string()
                    }
                    None => "?".to_owned(),
                };
                clean.push_str(&format!("ID{number}"));
            }
        }
        clean + &text[end..]
    };
    let mut plain = Vec::new();
    for answer in answers {
        if !answer.starts_with("[[[") {
            plain.push(clean(&answer, true));
            continue;
        }
        // What a round does at once has the order of ids that nobody chose.
        let Ok(JsValue::Array(parts)) = hub_js::parse(&answer) else {
            panic!()
        };
        let JsValue::Array(lists) = &parts[0] else {
            panic!()
        };
        let mut told = Vec::new();
        for list in lists {
            let JsValue::Array(items) = list else {
                panic!()
            };
            let mut items: Vec<String> = items.iter().map(stringify).collect();
            items.sort_by_cached_key(|item| clean(item, false));
            told.push(
                items
                    .iter()
                    .map(|item| clean(item, true))
                    .collect::<Vec<_>>(),
            );
        }
        plain.push(json!([told, parts[1].to_serde()]).to_string());
    }
    plain
}

const TABLES: [&str; 19] = [
    "chat_authority_events",
    "chat_channels",
    "chat_deliveries",
    "chat_messages",
    "chat_read_grants",
    "chat_read_receipts",
    "chat_read_requests",
    "chat_sessions",
    "chat_status_notices",
    "chat_team_events",
    "chat_team_members",
    "chat_team_plans",
    "chat_threads",
    "chat_turn_alerts",
    "chat_turns",
    "chat_work_events",
    "chat_work_state",
    "interhub_local_agents",
    "usage_quota_notices",
];

fn tables() -> Vec<Value> {
    let table = |table| {
        let order = match table {
            "chat_status_notices" => "created_at,rowid",
            _ => "rowid",
        };
        json!(["rows", format!("SELECT * FROM {table} ORDER BY {order}")])
    };
    TABLES.into_iter().map(table).collect()
}

fn git(folder: &Path, arguments: &[&str]) {
    let mut git = Command::new("git");
    git.arg("-C").arg(folder).args(arguments);
    let done = git.env("GIT_CONFIG_GLOBAL", "").output().unwrap();
    assert!(done.status.success(), "{done:?}");
}

const PEOPLE: [&str; 7] = ["ana", "beto", "caro", "dani", "eva", "gabi", "hugo"];

/// A repository, a worktree of it, a folder of it and others that Git does not know.
fn agents(folder: &Path) -> Value {
    let uno = folder.join("uno");
    std::fs::create_dir_all(uno.join("sub")).unwrap();
    git(&uno, &["init", "-q", "-b", "main"]);
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let commit = ["commit", "-q", "--allow-empty", "-m", "uno"];
    git(&uno, &[&who[..], &commit[..]].concat());
    git(
        &uno,
        &["worktree", "add", "-q", "-b", "rama", "../uno-rama"],
    );
    for name in ["dos", "otra"] {
        std::fs::create_dir_all(folder.join(name)).unwrap();
    }
    let agent = |name: &str, cli: &str, cwd: Option<&str>| {
        json!({
            "agent_id": format!("agent-{name}"),
            "cli_kind": cli,
            "client": cli,
            "session_id": format!("gateway-{name}"),
            "cwd": cwd.map(|cwd| folder.join(cwd)),
        })
    };
    json!({
        "ana": agent("ana", "claude_code", Some("uno")),
        "beto": agent("beto", "codex_cli", Some("uno")),
        "caro": agent("caro", "kiro", Some("dos")),
        "dani": agent("dani", "opencode", Some("uno/sub")),
        "eva": agent("eva", "gemini_cli", Some("otra")),
        "fede": agent("fede", "claude_code", Some("uno-rama")),
        "gabi": agent("gabi", "claude_code", None),
        "hugo": agent("hugo", "claude_code", Some("uno-rama")),
        "nadie": agent("nadie", "claude_code", Some("nothing/here")),
        "resident": { "agent_id": "resident-notifications", "cli_kind": "claude_code", "client": "claude_code", "session_id": "gateway-resident", "cwd": folder.join("uno") },
    })
}

fn call(agent: &str, operation: &str, input: Value) -> Value {
    json!(["call", agent, operation, input])
}

fn session_of(agent: &str) -> String {
    format!("(SELECT id FROM chat_sessions WHERE agent_id='agent-{agent}' ORDER BY rowid LIMIT 1)")
}

fn at_minutes(minutes: i64) -> String {
    format!("strftime('%Y-%m-%dT%H:%M:%fZ','now','{minutes} minutes')")
}

fn moment(seconds: i64) -> String {
    format!("@sql:SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now','{seconds} seconds')")
}

/// Projects, and who is where before anything else.
fn opening(folder: &Path) -> Vec<Value> {
    let project = |id: usize, title: &str, folders: Value| {
        let data = json!({ "folders": folders }).to_string();
        json!([
            "sql",
            format!(
                "INSERT INTO entities(id,kind,title,data) VALUES('00000000-0000-4000-8000-00000000000{id}','project','{title}','{data}')"
            )
        ])
    };
    let inside = |name: &str| folder.join(name).to_string_lossy().replace('\\', "\\\\");
    let mut own = vec![inside("uno")];
    // There 1.0.3 does not see that a worktree is of the repository of a project.
    own.extend(cfg!(windows).then(|| inside("uno-rama")));
    let mut steps = vec![
        project(1, "Uno", json!(own)),
        project(2, "Dos", json!([inside("dos"), "/synthetic/nowhere"])),
        project(3, "Tres", json!([])),
        json!([
            "sql",
            "INSERT INTO tasks(id,project_id,title,status,kind,created_by,updated_by) VALUES('00000000-0000-4000-8000-000000000011','00000000-0000-4000-8000-000000000001','Tarea','todo','pending','user','user')"
        ]),
        call("ana", "chat_inbox", json!({})),
        call("nadie", "chat_join", json!({})),
        call("resident", "chat_join", json!({})),
        call("gabi", "chat_join", json!({})),
        json!(["call", null, "chat_join", {}]),
        json!(["call", null, "chat_channels", {}]),
        call("ana", "chat_nothing", json!({})),
        call("ana", "chat_join", json!({ "session_key": "short" })),
        call("gabi", "chat_join", json!({ "path": folder.join("dos") })),
        call("eva", "chat_join", json!({ "path": folder.join("uno") })),
        call(
            "dani",
            "chat_join",
            json!({ "path": folder.join("uno/sub") }),
        ),
    ];
    for name in ["ana", "beto", "caro", "fede"] {
        steps.push(json!(["call", name, "chat_join", {}, name]));
    }
    for (name, path) in [("dani", "uno/sub"), ("gabi", "dos")] {
        let input = json!({ "path": folder.join(path) });
        steps.push(json!(["call", name, "chat_join", input, name]));
    }
    let hook = json!({ "session_key": "hugo".repeat(10), "native_id": "native-hugo", "event": "SessionStart", "at": moment(0), "source": "startup", "model": "some-model" });
    steps.push(json!(["hook", "hugo", hook, "hugo"]));
    for (name, nickname) in [
        ("ana", "Ana"),
        ("beto", "ANA"),
        ("beto", " Beto  Dos "),
        ("caro", "x"),
        ("caro", "native:caro"),
        ("caro", "\u{ff23}aro"),
        ("fede", "00000000-0000-4000-8000-000000000001"),
        ("fede", "Fe\u{200b}de"),
        ("fede", "Fede"),
        ("dani", "Dani"),
        ("gabi", "Gabi"),
    ] {
        let key = format!("@{name}.session_key");
        steps.push(call(name, "chat_channels", json!({ "session_key": key })));
        let input = json!({ "session_key": key, "nickname": nickname });
        steps.push(call(name, "chat_set_nick", input));
    }
    let hugo = "hugo".repeat(10);
    steps.extend([
        call("ana", "chat_join", json!({ "session_key": "@ana.session_key" })),
        call("beto", "chat_join", json!({ "session_key": "@ana.session_key" })),
        call("hugo", "chat_set_nick", json!({ "session_key": hugo, "nickname": "Hugo" })),
        call("hugo", "chat_join", json!({})),
        call("eva", "chat_set_nick", json!({ "nickname": "Eva" })),
        json!(["call", "eva", "chat_join", {}, "eva"]),
        call("eva", "chat_set_nick", json!({ "session_key": "@eva.session_key", "nickname": "Eva" })),
        json!(["call", "ana", "chat_create_channel", { "session_key": "@ana.session_key", "task_key": "tarea", "name": "Canal de Ana", "description": "Para probar" }, "canal"]),
        call("ana", "chat_create_channel", json!({ "session_key": "@ana.session_key", "task_key": "tarea" })),
        json!(["call", "caro", "chat_create_channel", { "session_key": "@caro.session_key" }, "canal-caro"]),
        json!(["call", "fede", "chat_create_channel", { "session_key": "@fede.session_key", "name": "Canal de Fede" }, "canal-fede"]),
        call("dani", "chat_create_channel", json!({ "session_key": "@dani.session_key", "task_key": "de-dani" })),
        call("gabi", "chat_create_channel", json!({ "session_key": "@gabi.session_key", "name": "Canal de Gabi" })),
    ]);
    steps
}

const ROOT: &str = "@sql:SELECT root_thread_id AS id FROM chat_team_plans ORDER BY digest LIMIT 1";

fn key_of(name: &str) -> Value {
    match name {
        "hugo" => json!("hugo".repeat(10)),
        name => json!(format!("@{name}.session_key")),
    }
}

/// A team of Ana with two members, and one of Caro that ended.
fn teams() -> Vec<Value> {
    let mut steps = vec![
        call(
            "ana",
            "chat_send",
            json!({ "session_key": "@ana.session_key", "channel_id": "@canal.channel.id", "title": "Equipo", "text": "Arranca el equipo", "request_id": "root" }),
        ),
        call(
            "caro",
            "chat_send",
            json!({ "session_key": "@caro.session_key", "channel_id": "@canal-caro.channel.id", "title": "Otro equipo", "text": "Arranca otro", "request_id": "root" }),
        ),
    ];
    let plans = [
        ("a", "ana", "Equipo", "active"),
        ("c", "caro", "Otro equipo", "completed"),
    ];
    for (id, leader, title, state) in plans {
        let who = session_of(leader);
        steps.push(json!(["sql", format!("INSERT INTO chat_team_plans(id,master_channel_id,root_thread_id,created_by,objective,parent,base_revision,plan,digest,state) SELECT '{id}0000000-0000-4000-8000-000000000000',channel_id,id,{who},'Un  objetivo\nlargo','{{}}','r','{{}}','{id}','{state}' FROM chat_threads WHERE title='{title}'")]));
    }
    let members = [("1", "beto", "a", "Equipo"), ("2", "hugo", "a", "Equipo")];
    for (id, name, team, title) in members {
        let who = session_of(name);
        steps.push(json!(["sql", format!("INSERT INTO chat_team_members(id,team_id,ordinal,worktree_name,cli,model,role,task,prompt,state,session_id,channel_id,work_thread_id,runtime) SELECT '{id}0000000-0000-4000-8000-000000000000','{team}0000000-0000-4000-8000-000000000000',{id},'worker-{name}','claude_code','m','role','task','prompt','joined',{who},(SELECT channel_id FROM chat_sessions WHERE id={who}),(SELECT id FROM chat_threads WHERE title='{title}'),'{{\"generation\":\"g{id}\",\"state\":\"idle\"}}'")]));
        steps.push(json!(["sql", format!("UPDATE chat_channels SET activated_at=now(),leader_id={who},kind='virtual' WHERE id=(SELECT channel_id FROM chat_sessions WHERE id={who})")]));
    }
    for (at, name) in ["ana", "ana", "caro", "fede", "hugo", "beto"]
        .into_iter()
        .enumerate()
    {
        let input = json!({ "session_key": key_of(name), "channel_id": format!("@sql:SELECT channel_id FROM chat_sessions WHERE id={}", session_of(name)), "title": format!("Tema {at}"), "text": "Un primer mensaje", "request_id": format!("first-{at}") });
        steps.push(call(name, "chat_send", input));
    }
    // Eva works in the channel of Ana, outside the team.
    steps.push(json!(["sql", format!("UPDATE chat_sessions SET channel_id=(SELECT channel_id FROM chat_sessions WHERE id={}) WHERE agent_id='agent-eva' AND nickname IS NOT NULL", session_of("ana"))]));
    // A channel with another hub, led by Fede, with a session of each side.
    let fede = session_of("fede");
    steps.extend([
        json!(["sql", format!("INSERT INTO chat_channels(id,project_id,scope_key,name,kind,leader_id,activated_at) VALUES('e0000000-0000-4000-8000-000000000000','00000000-0000-4000-8000-000000000001','inter-hub:1','Entre hubs','inter-hub',{fede},now())")]),
        json!(["sql", format!("INSERT INTO interhub_channels(channel_id,creator_hub_id,creator_session_id,code_hash) VALUES('e0000000-0000-4000-8000-000000000000','hub-otro',{fede},'c')")]),
        json!(["sql", "INSERT INTO interhub_members(channel_id,hub_id,peer_identity,leader_label) VALUES('e0000000-0000-4000-8000-000000000000','hub-otro','{\"name\":\"Hub de otro\"}','Lejos')"]),
        json!(["sql", "INSERT INTO chat_sessions(id,agent_id,key_hash,label,nickname,nickname_key,cli_kind,channel_id,event_at,lease_until) VALUES('interhub:0123456789012345678901234567890123456789','interhub','lejos','Lejos','Lejos','lejos','kiro','e0000000-0000-4000-8000-000000000000',now(),strftime('%Y-%m-%dT%H:%M:%fZ','now','90 seconds'))"]),
        json!(["sql", "INSERT INTO interhub_remote_sessions(channel_id,hub_id,session_id,label,cli_kind,role,state,peer_id,occurred_at) VALUES('e0000000-0000-4000-8000-000000000000','hub-otro','lejos','Lejos','kiro','leader','online','p',now())"]),
        json!(["sql", format!("INSERT INTO interhub_local_agents(channel_id,session_id,added_by) VALUES('e0000000-0000-4000-8000-000000000000',{},'fede')", session_of("eva"))]),
    ]);
    let mentions = json!(["interhub:0123456789012345678901234567890123456789"]);
    let shared = json!({ "session_key": key_of("fede"), "channel_id": "e0000000-0000-4000-8000-000000000000", "title": "Entre los dos", "text": "Hola a todos", "mentions": mentions, "request_id": "shared" });
    steps.push(call("fede", "chat_send", shared));
    for name in ["ana", "beto", "hugo"] {
        let mentions = json!([format!("@sql:SELECT {} AS id", session_of("ana"))]);
        let input = json!({ "session_key": key_of(name), "team_root_thread_id": ROOT, "title": "Del equipo", "text": "Algo", "mentions": mentions, "response_required": true, "request_id": "team" });
        steps.push(call(name, "chat_send", input));
    }
    steps
}

/// Any operation of anybody, more or less reasonable.
struct Player<'a> {
    dice: Dice,
    folder: &'a Path,
    request: usize,
}

impl Player<'_> {
    fn chance(&mut self, of: usize) -> bool {
        self.dice.roll(of) == 0
    }

    /// One of the last rows, if there is any.
    fn some(&mut self, table: &str, column: &str, filter: &str) -> Value {
        let at = self.dice.roll(8);
        json!(format!(
            "@sql:SELECT {column} FROM {table} WHERE {filter} ORDER BY rowid DESC LIMIT 1 OFFSET \
             {at}%max(1,min(8,(SELECT count(*) FROM {table} WHERE {filter})))"
        ))
    }

    fn channel(&mut self, who: &str) -> Value {
        let own = format!(
            "id=(SELECT channel_id FROM chat_sessions WHERE id={})",
            session_of(who)
        );
        match self.dice.roll(8) {
            0 => json!("e0000000-0000-4000-8000-000000000000"),
            1 | 2 => self.some("chat_channels", "id", "activated_at IS NOT NULL"),
            3 => self.some("chat_channels", "id", "1=1"),
            4 => json!("99999999-0000-4000-8000-000000000000"),
            _ => json!(format!(
                "@sql:SELECT id FROM chat_channels WHERE {own} LIMIT 1"
            )),
        }
    }

    /// Most of the times one where `who` may write.
    fn thread(&mut self, who: &str) -> Value {
        let who = session_of(who);
        let own = format!(
            "(channel_id=(SELECT channel_id FROM chat_sessions WHERE id={who}) OR \
             COALESCE(team_root_thread_id,id) IN (SELECT p.root_thread_id FROM chat_team_plans p \
             JOIN chat_team_members m ON m.team_id=p.id WHERE m.session_id={who}))"
        );
        match self.dice.roll(12) {
            0 => self.some("chat_threads", "id", "1=1"),
            1 => {
                let shared = "channel_id='e0000000-0000-4000-8000-000000000000'";
                self.some("chat_threads", "id", shared)
            }
            2 => json!(ROOT),
            _ => {
                let own = self.some("chat_threads", "id", &own);
                let (own, last) = (own.as_str().unwrap(), "ORDER BY rowid DESC LIMIT 1");
                let own = own.trim_start_matches("@sql:");
                json!(format!(
                    "@sql:SELECT COALESCE(({own}),(SELECT id FROM chat_threads WHERE team_root_thread_id IS NULL {last})) AS id"
                ))
            }
        }
    }

    /// Somebody of the channel of `who`, most of the times.
    fn companion(&mut self, who: &str) -> Value {
        let own = session_of(who);
        let near = format!(
            "cli_kind<>'hub' AND id<>{own} AND (channel_id=(SELECT channel_id FROM chat_sessions \
             WHERE id={own}) OR id IN (SELECT session_id FROM chat_team_members UNION SELECT \
             created_by FROM chat_team_plans WHERE state='active'))"
        );
        match self.dice.roll(5) {
            0 => self.person(),
            _ => self.some("chat_sessions", "id", &near),
        }
    }

    fn person(&mut self) -> Value {
        match self.dice.roll(9) {
            0 => json!("interhub:0123456789012345678901234567890123456789"),
            1 => json!("nobody-at-all"),
            2 => self.some("chat_sessions", "id", "1=1"),
            _ => {
                let name = self.dice.pick(&PEOPLE);
                json!(format!("@sql:SELECT {} AS id", session_of(name)))
            }
        }
    }

    fn project(&mut self) -> Value {
        json!(format!(
            "00000000-0000-4000-8000-00000000000{}",
            self.dice.roll(4) + 1
        ))
    }

    fn maybe(&mut self, input: &mut Value, of: usize, key: &str, value: Value) {
        if self.chance(of) {
            input[key] = value;
        }
    }

    fn flags(&mut self, input: &mut Value, keys: &[&str]) {
        for key in keys {
            let value = json!(self.chance(2));
            self.maybe(input, 4, key, value);
        }
    }

    fn request(&mut self) -> Value {
        // Some repeat a request, with the same content or with another.
        match self.chance(12) {
            true => json!(format!("request-{}", self.request)),
            false => {
                self.request += 1;
                json!(format!("request-{}", self.request))
            }
        }
    }

    fn event(&mut self, who: &str) -> Value {
        let name = self.dice.pick(&[
            "SessionStart",
            "UserPromptSubmit",
            "UserPromptSubmit",
            "Stop",
            "Stop",
            "StopFailure",
            "Interrupt",
            "SessionEnd",
            "Heartbeat",
            "Watch",
            "PostModelSwitch",
            "PermissionRequest",
            "HubPromptSubmit",
            "BeforeAgent",
            "AfterAgent",
        ]);
        let when = moment(self.dice.pick(&[0, 0, 0, 0, -1, -30, -400]));
        let mut event = json!({ "session_key": who.repeat(10), "native_id": format!("native-{who}"), "event": name, "at": when });
        let turn = json!(format!("turn-{}", self.dice.roll(12)));
        self.maybe(&mut event, 2, "turn_id", turn);
        self.maybe(&mut event, 4, "process_id", json!(4242));
        self.maybe(&mut event, 4, "process_started", json!("earlier"));
        self.maybe(&mut event, 5, "transport", json!("tui_prompt"));
        self.maybe(&mut event, 5, "model", json!("another-model"));
        self.maybe(&mut event, 5, "source", json!("resume"));
        event
    }

    /// Time that goes by, and what the person or the other parts of the hub do.
    fn outside(&mut self) -> Value {
        let who = session_of(self.dice.pick(&PEOPLE));
        let ago = self.dice.pick(&[-2, -25, -500, -3000]);
        let then = at_minutes(ago);
        let user = json!("user-1");
        let query = |query: String| json!(["sql", query]);
        match self.dice.roll(31) {
            // One after another, as they were.
            22 => query(format!("UPDATE chat_messages SET created_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','{ago} minutes',seq||' seconds')")),
            23 => query("UPDATE chat_deliveries SET next_attempt_at=now()".to_owned()),
            24 => query("UPDATE chat_status_notices SET next_attempt_at=now()".to_owned()),
            25 => {
                let then = format!("strftime('%Y-%m-%dT%H:%M:%fZ','now','{ago} minutes',rowid||' seconds')");
                query(format!("UPDATE chat_turns SET opened_at={then},last_event_at={then},terminal_at={then},terminal_cause='Stop' WHERE alerted_at IS NULL"))
            }
            26 | 27 => {
                let capability = self.dice.pick(&["codex_queue", "hub_fleet", "hook"]);
                query(format!("UPDATE chat_sessions SET capability='{capability}',native_id='native-'||agent_id WHERE id={who}"))
            }
            28 => {
                let state = self.dice.pick(&["failed", "stopped", "running", "idle"]);
                let recovery = self.dice.pick(&["none", "resume_unsupported", "load_failed"]);
                let error = self.dice.pick(&["fleet_kiro_auth_required", "other"]);
                let generation = self.dice.roll(1000);
                query(format!("UPDATE chat_team_members SET runtime=json_object('generation','g{generation}','state','{state}','updated_at',{then},'recovery_state','{recovery}','error_code','{error}','exit_code',1)"))
            }
            29 => query(format!("UPDATE chat_sessions SET team_seen=0,bootstrap_attempts=0,bootstrap_sent_at={then},state='idle' WHERE id={who}")),
            30 => query(format!("UPDATE chat_sessions SET process_id=4242,process_started='earlier' WHERE id={who}")),
            0 | 1 => query(format!("UPDATE chat_sessions SET last_seen_at={then},event_at={then},lease_until={then},activity_at={then},output_at=NULL WHERE id={who}")),
            2 => query(format!("UPDATE chat_sessions SET activity_at={then},created_at={then} WHERE id={who}")),
            3 => query(format!("UPDATE chat_sessions SET closed_at=now(),state='offline' WHERE id={who}")),
            4 | 5 => query("UPDATE chat_sessions SET closed_at=NULL,state='idle',removed_at=NULL,dismissed_at=NULL".to_owned()),
            6 => query(format!("UPDATE chat_channels SET leader_changed_at={then},created_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','{ago} minutes',rowid||' seconds')")),
            7 => query(format!("UPDATE chat_authority_events SET created_at={then}")),
            8 => query("UPDATE chat_channels SET closed_at=NULL,deleted_at=NULL,archived_at=NULL".to_owned()),
            9 => query(format!("UPDATE chat_channels SET archived_at=now(),archive_cause='idle' WHERE leader_id={who} AND kind<>'inter-hub'")),
            10 => query(format!("UPDATE chat_team_plans SET state='{}' WHERE digest='a'", self.dice.pick(&["active", "active", "active", "paused", "completed"]))),
            11 => query("UPDATE chat_team_members SET state='joined'".to_owned()),
            12 => query(format!("UPDATE chat_read_requests SET state='pending_leader' WHERE requester_session_id={who} AND state='pending_person'")),
            13 => query(format!("INSERT INTO usage_quota_notices(id,event_key,recipient_id,channel_id,payload) SELECT 'n-'||(SELECT count(*) FROM usage_quota_notices),'k'||(SELECT count(*) FROM usage_quota_notices),leader_id,id,'{{\"kind\":\"claude_session\",\"routing\":{{\"direct_channel\":true,\"team_ids\":[]}}}}' FROM chat_channels WHERE leader_id={who} LIMIT 1")),
            14 => query(format!("INSERT OR IGNORE INTO chat_status_notices(id,session_id,turn_id,cause,channel_id,recipient_id,text) SELECT '3'||substr('0000000'||(SELECT count(*) FROM chat_status_notices),-7)||'-0000-4000-8000-000000000000',{who},'t'||(SELECT count(*) FROM chat_status_notices),'{}',c.id,c.leader_id,'Un aviso' FROM chat_channels c WHERE c.leader_id IS NOT NULL ORDER BY c.rowid LIMIT 1", self.dice.pick(&["Stop", "liveness", "read_interest", "response_due", "hub_stop"]))),
            15 => json!(["switch", { "sharing": !self.chance(3), "usage": !self.chance(3) }]),
            16 => {
                let channel = self.channel("ana");
                json!(["remove", { "channel_id": channel, "reason": "sobra" }, user])
            }
            17 => json!(["restore", self.some("chat_channels", "id", "deleted_at IS NOT NULL")]),
            18 => {
                let channel = self.channel("ana");
                let leader = match self.chance(4) {
                    true => Value::Null,
                    false => json!(format!("@sql:SELECT leader_id FROM chat_channels WHERE id=(SELECT channel_id FROM chat_sessions WHERE id={})", session_of("ana"))),
                };
                json!(["designate", { "channel_id": channel, "participant_id": self.person(), "expected_leader_id": leader }, user])
            }
            19 => {
                let channel = self.channel("ana");
                json!(["kick", { "channel_id": channel, "participant_id": self.person(), "reason": "se va" }, user])
            }
            _ => {
                let event = self.dice.pick(&["UserPromptSubmit", "Stop", "SessionEnd", "StopFailure", "RequestUserInput", "Other"]);
                let turn = format!("turn-{}", self.dice.roll(12));
                let turn = self.dice.pick(&[Some(turn.as_str()), None]).map(str::to_owned);
                let when = moment(self.dice.pick(&[0, 0, -100]));
                json!(["managed", format!("@sql:SELECT {who} AS id"), event, when, turn])
            }
        }
    }

    /// A round, with what it did at once put in an order that does not come from ids.
    fn look_after(&mut self) -> [Value; 3] {
        // What a round does is of the same instant, and what follows would order it by
        // ids that nobody chose.
        let notices = "SELECT n.id AS which,max(n.created_at) OVER () AS base,row_number() OVER (ORDER BY s.agent_id,r.agent_id,n.cause,n.rowid) AS place FROM chat_status_notices n LEFT JOIN chat_sessions s ON s.id=n.session_id LEFT JOIN chat_sessions r ON r.id=n.recipient_id WHERE length(n.created_at)=24";
        let channels = "SELECT id AS which,max(archived_at) OVER () AS base,row_number() OVER (ORDER BY rowid) AS place FROM chat_channels WHERE length(archived_at)=24";
        let apart = |table: &str, time: &str, order: &str| {
            json!([
                "sql",
                format!(
                    "UPDATE {table} SET {time}=substr(base,1,23)||printf('%03dZ',place) FROM ({order}) WHERE id=which"
                )
            ])
        };
        [
            self.round(),
            apart("chat_status_notices", "created_at", notices),
            apart("chat_channels", "archived_at", channels),
        ]
    }

    /// The hub looks after the sessions, with the programs of the computer in any state.
    fn round(&mut self) -> Value {
        let ways = ["ok", "ok", "ok", "busy", "uncertain", "failed"];
        let at = moment(self.dice.pick(&[0, -20]));
        let output = json!({ "at": at, "turn": format!("turn-{}", self.dice.roll(12)) });
        let refused = match self.chance(8) {
            true => json!([format!("agent-{}", self.dice.pick(&PEOPLE))]),
            false => json!([]),
        };
        json!(["round", {
            "queue": self.dice.pick(&ways),
            "wake": self.dice.pick(&ways),
            "connected": match self.dice.roll(6) {
                0 => json!("fail"),
                value => json!(value > 1),
            },
            "readiness": self.dice.pick(&["idle", "idle", "mid_turn", "busy", "unowned", "fail"]),
            "process": self.dice.pick(&["earlier", "earlier", "later", "gone", "unknown", "linux:1", "fail"]),
            "output": output,
            "refused": refused,
        }])
    }

    /// Everybody is there again, in channels that are open and that somebody leads.
    fn repair(&self) -> [Value; 4] {
        let caro = session_of("caro");
        [
            "UPDATE chat_sessions SET closed_at=NULL,state='idle',removed_at=NULL,dismissed_at=NULL,\
             event_at=now(),last_seen_at=now(),lease_until=strftime('%Y-%m-%dT%H:%M:%fZ','now',\
             '90 seconds')"
                .to_owned(),
            "UPDATE chat_team_plans SET state='active' WHERE digest='a'".to_owned(),
            "UPDATE chat_team_members SET state='joined'".to_owned(),
            format!(
                "UPDATE chat_channels SET closed_at=NULL,deleted_at=NULL,leader_id=COALESCE((SELECT \
                 created_by FROM chat_team_plans p WHERE p.master_channel_id=chat_channels.id AND \
                 p.state='active'),leader_id,{caro})"
            ),
        ]
        .map(|query| json!(["sql", query]))
    }

    fn step(&mut self) -> Vec<Value> {
        match self.dice.roll(24) {
            0 | 1 => return self.repair().to_vec(),
            2 | 3 => return vec![self.outside()],
            4 | 5 => return vec![json!(["hook", "hugo", self.event("hugo")])],
            6 => return self.look_after().to_vec(),
            7 if self.chance(2) => {
                let who = format!("@sql:SELECT {} AS id", session_of(self.dice.pick(&PEOPLE)));
                let wait = json!(["wait", who, moment(self.dice.pick(&[0, 0, -30]))]);
                // 1.0.3 also cancels, while it waits, what is of others. Here a round does.
                return [vec![wait], self.look_after().to_vec()].concat();
            }
            _ => (),
        }
        let who = self.dice.pick(&PEOPLE);
        let talk = [
            "chat_send",
            "chat_send",
            "chat_send",
            "chat_read",
            "chat_inbox",
            "chat_ack",
            "chat_work_update",
            "chat_work_update",
            "chat_resolve",
            "chat_work_list",
        ];
        let look = [
            "chat_channels",
            "chat_agents",
            "chat_threads",
            "chat_resolve_target",
            "chat_read_interest",
            "chat_read_request",
            "chat_read_decide",
            "chat_read_decide",
            "chat_read_revoke",
            "chat_take_leadership",
        ];
        let rule = [
            "chat_join",
            "chat_set_nick",
            "chat_kick",
            "chat_clean_agents",
            "chat_propose_archive",
            "chat_create_channel",
            "chat_close_channel",
            "chat_delete_channel",
        ];
        let operation = match self.dice.roll(12) {
            0..=6 => self.dice.pick(&talk),
            7..=10 => self.dice.pick(&look),
            _ => self.dice.pick(&rule),
        };
        let mut input = json!({});
        match operation {
            "chat_channels" | "chat_agents" | "chat_threads" => {
                let (project, channel) = (self.project(), self.channel(who));
                self.maybe(&mut input, 4, "project_id", project);
                self.maybe(&mut input, 5, "channel_id", channel);
                self.maybe(&mut input, 8, "unassigned", json!(true));
                self.maybe(&mut input, 5, "limit", json!(2));
                self.maybe(&mut input, 6, "offset", json!(1));
                match operation {
                    "chat_channels" => self.flags(
                        &mut input,
                        &[
                            "deleted",
                            "include_workers",
                            "include_interhub",
                            "archived",
                            "include_archived",
                        ],
                    ),
                    "chat_agents" => self.flags(
                        &mut input,
                        &[
                            "active_only",
                            "include_removed",
                            "include_closed",
                            "include_team_history",
                            "include_pending",
                            "include_dismissed",
                        ],
                    ),
                    _ => {
                        let (state, author) =
                            (self.dice.pick(&["open", "resolved"]), self.person());
                        self.maybe(&mut input, 4, "state", json!(state));
                        self.maybe(&mut input, 5, "author_id", author);
                        self.maybe(&mut input, 5, "query", json!("MENSAJE"));
                    }
                }
            }
            "chat_read" => {
                input["thread_id"] = self.thread(who);
                let (project, channel) = (self.project(), self.channel(who));
                self.maybe(&mut input, 5, "project_id", project);
                self.maybe(&mut input, 6, "channel_id", channel);
                self.maybe(&mut input, 10, "unassigned", json!(true));
                self.maybe(&mut input, 4, "limit", json!(2));
                self.maybe(&mut input, 6, "offset", json!(1));
                self.flags(&mut input, &["unread_only"]);
            }
            "chat_resolve_target" => {
                let (channel, thread) = (self.channel(who), self.thread(who));
                self.maybe(&mut input, 2, "channel_id", channel);
                self.maybe(&mut input, 2, "thread_id", thread);
            }
            "chat_send" => {
                input["text"] = json!(format!("Mensaje {}", self.dice.roll(1000)));
                input["request_id"] = self.request();
                let known = self.dice.roll(4);
                if known > 0 {
                    input["thread_id"] = self.thread(who);
                }
                if known == 0 || self.chance(10) {
                    let (channel, root) = (self.channel(who), self.thread(who));
                    input["title"] = json!("Un tema");
                    self.maybe(&mut input, 1 + known, "channel_id", channel);
                    self.maybe(&mut input, 3, "team_root_thread_id", root);
                    self.maybe(
                        &mut input,
                        5,
                        "task_id",
                        json!("00000000-0000-4000-8000-000000000011"),
                    );
                }
                let mentions: Vec<Value> = (0..self.dice.roll(3))
                    .map(|_| self.companion(who))
                    .collect();
                input["mentions"] = json!(mentions);
                let reply = self.some(
                    "chat_deliveries",
                    "message_id",
                    &format!("recipient_id={}", session_of(who)),
                );
                if self.chance(3) {
                    let same = reply.as_str().unwrap().trim_start_matches("@sql:");
                    let thread =
                        format!("@sql:SELECT thread_id FROM chat_messages WHERE id=({same})");
                    input = json!({ "text": input["text"], "request_id": input["request_id"], "mentions": input["mentions"], "thread_id": thread, "reply_to": reply });
                } else {
                    self.maybe(&mut input, 12, "reply_to", reply);
                }
                self.maybe(&mut input, 3, "response_required", json!(true));
                let kind = self.dice.pick(&["proposal", "question", "fact"]);
                self.maybe(&mut input, 4, "kind", json!(kind));
                self.maybe(&mut input, 6, "directive", json!(true));
            }
            "chat_inbox" => {
                self.flags(&mut input, &["unread_only", "unread_only"]);
                self.maybe(&mut input, 4, "limit", json!(3));
                self.maybe(&mut input, 6, "offset", json!(1));
            }
            "chat_ack" => {
                let own = format!("recipient_id={}", session_of(who));
                input["message_id"] = match self.dice.roll(5) {
                    0 => self.some("chat_status_notices", "id", "1=1"),
                    1 => self.some("chat_status_notices", "id", &own),
                    2 => self.some("chat_messages", "id", "1=1"),
                    _ => self.some("chat_deliveries", "message_id", &own),
                };
            }
            "chat_resolve" => {
                input["thread_id"] = self.thread(who);
                input["state"] = json!(self.dice.pick(&["open", "resolved"]));
            }
            "chat_work_update" => {
                let work = format!("work-{}", self.dice.roll(3));
                let event =
                    self.dice
                        .pick(&["started", "progress", "progress", "waiting", "completed"]);
                let version = format!(
                    "@sql:SELECT COALESCE((SELECT version FROM chat_work_state WHERE session_id={} AND work_id='{work}'),0) AS version",
                    session_of(who)
                );
                let state = format!(
                    "FROM chat_work_state WHERE session_id={} AND work_id='{work}'",
                    session_of(who)
                );
                let thread = match event == "started" || self.chance(8) {
                    true => self.thread(who),
                    false => {
                        let other = self.thread(who);
                        let other = other.as_str().unwrap().trim_start_matches("@sql:");
                        json!(format!(
                            "@sql:SELECT COALESCE((SELECT thread_id {state}),({other})) AS id"
                        ))
                    }
                };
                input = json!({ "thread_id": thread, "work_id": work, "request_id": self.request(), "expected_version": version, "event": event, "summary": "Un avance" });
                self.maybe(&mut input, 10, "expected_version", json!(7));
                if event == "waiting" {
                    let reason =
                        self.dice
                            .pick(&["human", "permission", "agent", "tool", "schedule"]);
                    input["waiting_for"] = json!(reason);
                }
                if event == "completed" {
                    let own = format!(
                        "author_id={} AND ({} OR thread_id=(SELECT thread_id {state}))",
                        session_of(who),
                        self.chance(6)
                    );
                    input["report_message_id"] = self.some("chat_messages", "id", &own);
                }
            }
            "chat_work_list" => input["thread_id"] = self.thread(who),
            "chat_kick" => {
                input = json!({ "channel_id": self.channel(who), "participant_id": self.companion(who), "reason": "se va" })
            }
            "chat_take_leadership" => {
                let channel = self.channel(who);
                let query = channel
                    .as_str()
                    .unwrap()
                    .strip_prefix("@sql:")
                    .map(|query| {
                        format!("@sql:SELECT leader_id FROM chat_channels WHERE id=({query})")
                    });
                let leader = query.map_or(json!(null), |query| json!(query));
                input = json!({ "channel_id": channel, "expected_leader_id": leader, "reason": "está en silencio" });
                let other = self.person();
                self.maybe(&mut input, 8, "expected_leader_id", other);
            }
            "chat_read_interest" => {
                input = json!({ "channel_id": self.channel(who), "reason": "me sirve" })
            }
            "chat_read_request" => {
                input = json!({ "project_id": self.project(), "reason": "me sirve" })
            }
            "chat_read_decide" => {
                input = json!({ "request_id": self.some("chat_read_requests", "id", "1=1"), "decision": self.dice.pick(&["grant", "grant", "reject"]) });
                self.maybe(
                    &mut input,
                    1,
                    "person_instruction",
                    json!("la persona dijo que sí"),
                );
                self.maybe(&mut input, 2, "reason", json!("porque sí"));
            }
            "chat_read_revoke" => {
                input = json!({ "grant_id": self.some("chat_read_grants", "id", "1=1"), "reason": "ya no" })
            }
            "chat_clean_agents" => {
                let channel = self.channel(who);
                self.maybe(&mut input, 3, "channel_id", channel);
                self.maybe(&mut input, 2, "apply", json!(true));
                self.maybe(&mut input, 1, "reason", json!("terminaron"));
                let people = [self.person(), self.person()];
                self.maybe(&mut input, 3, "finished_ids", json!(people));
                let people = [self.person(), self.person()];
                self.maybe(&mut input, 4, "participant_ids", json!(people));
            }
            "chat_propose_archive" => {
                let channel = self.channel(who);
                self.maybe(&mut input, 3, "channel_id", channel);
                input["reason"] = json!("terminado");
            }
            "chat_create_channel" => {
                let task = format!("tarea-{}", self.dice.roll(4));
                self.maybe(&mut input, 2, "task_key", json!(task));
                self.maybe(&mut input, 2, "name", json!("Un canal"));
                self.maybe(&mut input, 4, "description", json!("Con descripción"));
            }
            "chat_close_channel" => {
                let channel = self.channel(who);
                self.maybe(&mut input, 2, "channel_id", channel);
            }
            "chat_delete_channel" => {
                input = json!({ "channel_id": self.channel(who), "reason": "sobra" })
            }
            "chat_set_nick" => {
                let name = self.dice.pick(&["Ana", "Beto", "Otro nombre", "Hugo"]);
                input["nickname"] = json!(name);
            }
            _ => {
                let path = self.folder.join(self.dice.pick(&["uno", "dos", "uno/sub"]));
                self.maybe(&mut input, 3, "path", json!(path));
            }
        }
        if !self.chance(15) {
            input["session_key"] = key_of(who);
        }
        // The person asks for the same without being anybody.
        vec![match self.chance(15) {
            true => json!(["call", null, operation, input]),
            false => call(who, operation, input),
        }]
    }
}

fn compare(name: &str, seed: u64, count: usize) {
    let folder = Folder::new(name);
    let agents = agents(&folder.0);
    let mut player = Player {
        dice: Dice(seed),
        folder: &folder.0,
        request: 0,
    };
    let mut steps = opening(&folder.0);
    steps.extend(teams());
    steps.extend(tables());
    for at in 0..count {
        steps.extend(player.step());
        if at % 40 == 39 {
            steps.extend(tables());
        }
    }
    steps.extend(tables());
    let file = folder.0.join("steps.json");
    let asked = json!({ "agents": agents, "steps": steps });
    std::fs::write(&file, asked.to_string()).unwrap();
    let [mine, others] = ["ours", "theirs"].map(|side| {
        let memory = folder.0.join(side);
        std::fs::create_dir_all(memory.join("logs")).unwrap();
        memory
    });
    let theirs = std::thread::spawn(move || theirs(&others, &file));
    migrate_file(&mine.join("memory-v1.sqlite"), MigrationOptions::default()).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let ours = plain(runtime.block_on(ours(&mine, &agents, &steps)));
    let theirs = plain(theirs.join().unwrap());
    if let Ok(kept) = std::env::var("CHAT_TRACE") {
        let lines = steps.iter().zip(ours.iter().zip(&theirs));
        let lines = lines.map(|(step, (ours, theirs))| format!("{step}\n  {ours}\n  {theirs}\n"));
        std::fs::write(kept, lines.collect::<String>()).unwrap();
    }
    assert_eq!(ours.len(), theirs.len());
    for (at, (ours, theirs)) in ours.iter().zip(&theirs).enumerate() {
        assert_eq!(ours, theirs, "{name}: step {at}: {}", steps[at]);
    }
    let prepared = steps.iter().zip(&ours);
    for (step, answer) in
        prepared.filter(|(step, _)| ["sql", "rows"].contains(&step[0].as_str().unwrap()))
    {
        assert!(!answer.contains("\"refused"), "{step}: {answer}");
    }
    let done = steps.iter().zip(&ours);
    let done =
        done.filter(|(step, answer)| step[0] == "call" && !answer.starts_with("[{\"refused"));
    let done = done.count();
    assert!(done > count / 6, "only {done} were accepted");
}

#[test]
fn the_same_answers_as_1_0_3() {
    // With `CHAT_SEEDS=1,2,3` and `CHAT_STEPS` it plays others.
    let seeds = std::env::var("CHAT_SEEDS").unwrap_or("7,11,23".to_owned());
    let count = std::env::var("CHAT_STEPS").map_or(700, |count| count.parse().unwrap());
    for seed in seeds.split(',') {
        compare(&format!("seed {seed}"), seed.parse().unwrap(), count);
    }
}

/// The hook of a program may leave at any moment, also while it takes what there is for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_leaves_loses_no_message() {
    let folder = Folder::new("leaves");
    let memory = folder.0.join("memory");
    std::fs::create_dir_all(&memory).unwrap();
    migrate_file(
        &memory.join("memory-v1.sqlite"),
        MigrationOptions::default(),
    )
    .unwrap();
    let mut side = opened(&memory, &agents(&folder.0));
    for (agent, nick) in [("ana", "Ana"), ("beto", "Beto")] {
        let joined = side.does(agent, "chat_join", json!({})).await;
        side.kept.insert(agent.to_owned(), joined.clone());
        let name = json!({ "session_key": joined["session_key"], "nickname": nick });
        side.does(agent, "chat_set_nick", name).await;
    }
    let ana = side.kept["ana"]["session_key"].clone();
    let beto = side.kept["beto"]["session"]["id"].clone();
    let channel = json!({ "session_key": ana, "task_key": "t", "name": "Canal" });
    let made = side.does("ana", "chat_create_channel", channel).await;
    let channel = made["channel"]["id"].clone();
    let together = format!(
        "UPDATE chat_sessions SET channel_id='{}',capability='hook',state='idle',team_seen=1",
        channel.as_str().unwrap()
    );
    side.sql(together).await.unwrap();
    let mut told = 0;
    for turn in 0..150_u64 {
        let message = json!({
            "session_key": ana,
            "channel_id": channel,
            "title": "Tema",
            "text": "Hola",
            "request_id": format!("r{turn}"),
            "mentions": [beto],
        });
        side.does("ana", "chat_send", message).await;
        let (handle, client) = Cancel::pair();
        let leaves = async {
            tokio::time::sleep(Duration::from_micros(turn * 20)).await;
            handle.cancel();
        };
        let waiting = side.runtime.wait(beto.as_str().unwrap(), None, &client);
        let answer = tokio::join!(waiting, leaves).0.unwrap().to_serde();
        let last = "SELECT message_id,notified_at FROM chat_deliveries ORDER BY rowid DESC LIMIT 1";
        // What the hook had begun may still be on its way to the database.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let last = side.sql(last.to_owned()).await.unwrap()[0].to_serde();
        let heard = answer["messages"].as_array().unwrap();
        let heard = heard.contains(&last["message_id"]);
        assert_eq!(
            heard,
            last["notified_at"].is_string(),
            "turn {turn}: {last}"
        );
        told += usize::from(heard);
    }
    assert!(told > 0);
    side.chat.store.context.db.close();
}
