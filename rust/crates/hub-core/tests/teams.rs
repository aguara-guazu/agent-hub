//! The teams of agents with the same steps here and in 1.0.3, over programs that only pretend to
//! be Claude Code, Codex and Kiro. Needs `node`, `git` and the compiled packages.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

#[path = "../../hub-memory/tests/common/talk.rs"]
mod talk;

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_fleet::launch::Launcher;
use hub_js::{JsValue, KeyOrder, canonical, stringify};
use hub_memory::agents::allowance::Transition;
use hub_memory::agents::archive::Timing;
use hub_memory::agents::chat::Chat;
use hub_memory::agents::runtime::{Process, Programs, Readiness, Undelivered};
use hub_memory::agents::teams::service::{Fleet, Ground};
use hub_memory::agents::teams::{Catalog, Errand, Recovery, Teams, Which};
use hub_memory::agents::watchdog;
use hub_memory::assistants::teams::AssistantResidents;
use hub_memory::jobs::Wake;
use hub_memory::log::Log;
use hub_memory::module::{Body, Module, Request};
use hub_memory::service::Wiring;
use hub_memory::service::admission::Admission;
use hub_memory::store::Store;
use hub_memory::{
    AgentContext, Cancel, Context, Error, Host, Reply, Signals, Switches, SystemClock,
};
use hub_store::migrations::{MigrationOptions, migrate_file};
use hub_store::snapshot::{SnapshotOptions, SnapshotStore};
use hub_store::vault::Vault;
use hub_store::{Database, DatabaseOptions};
use regress::Regex;
use serde_json::{Value, json};
use talk::{Folder, Talk, git, plain, tables};

const SOON: Duration = Duration::from_secs(20);

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

struct Toggles(AtomicBool);

impl Switches for Toggles {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Agents || self.0.load(Ordering::SeqCst)
    }
    fn collaboration(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Only the terminals of the person are reached by it.
struct Nobody;

impl Programs for Nobody {
    fn queue<'a>(&'a self, _: &'a str, _: &'a str) -> Reply<'a, (), Undelivered> {
        Box::pin(async { Err(Undelivered::Failed) })
    }
    fn process(&self, _: u32) -> Reply<'_, Process> {
        Box::pin(async { Ok(Process::Born("then".to_owned())) })
    }
}

struct Models(Value);

impl Catalog for Models {
    fn view(&self) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(JsValue::from(&self.0)) })
    }
    fn validate<'a>(
        &'a self,
        cli: &'a str,
        model: &'a str,
        effort: Option<&'a str>,
    ) -> Reply<'a, JsValue> {
        let models = self.0["models"].as_array().unwrap().iter();
        let mut found = models.filter(move |known| known["cli"] == cli && known["id"] == model);
        let takes = |known: &Value| {
            effort.is_none_or(|effort| {
                known["efforts"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(effort))
            })
        };
        let found = found.next().filter(|known| takes(known)).cloned();
        let refused = || ContractError::new(409, "El modelo no está disponible.");
        Box::pin(async move { Ok(JsValue::from(&found.ok_or_else(refused)?)) })
    }
}

/// The folder of a run. Both sides have the same one, one after the other: the name of a workspace
/// is made of its path.
struct Place(PathBuf);

impl Place {
    fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// Without anything of who was there before.
    fn clean(&self) {
        for entry in std::fs::read_dir(&self.0).unwrap() {
            let path = entry.unwrap().path();
            let _ = match path.is_dir() {
                true => std::fs::remove_dir_all(path),
                false => std::fs::remove_file(path),
            };
        }
        for name in ["bin", "fake", "home", "memory", "suelta", "uno", "tmp"] {
            std::fs::create_dir_all(self.at(name)).unwrap();
        }
        let uno = self.at("uno");
        git(&uno, &["init", "-q", "-b", "main"]);
        commit(&uno, "uno");
        commit(&uno, "dos");
        let node = node();
        let worker = fixtures().join("worker.mjs");
        for name in ["claude", "codex", "kiro-cli"] {
            let (path, node) = (self.at("bin").join(name), node.display());
            let script = format!(
                "#!/bin/sh\nexec '{node}' '{}' {name} \"$@\"\n",
                worker.display()
            );
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// The hub has variables that the programs should not see.
    fn environment(&self) -> Vec<(OsString, OsString)> {
        let bin = self.at("bin");
        let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display());
        let mut given = vec![
            ("PATH".into(), path.into()),
            ("HOME".into(), self.at("home").into()),
            ("TMPDIR".into(), self.at("tmp").into()),
            ("FAKE_DIR".into(), self.at("fake").into()),
            ("AGENTHUB_JWT_SECRET".into(), "private".into()),
            ("ORCA_WORKTREE_ID".into(), "of-the-hub".into()),
            ("GIT_DIR".into(), "/nowhere/at/all".into()),
            ("CLAUDECODE".into(), "1".into()),
            ("ELECTRON_RUN_AS_NODE".into(), "1".into()),
            ("NODE_ENV".into(), "test".into()),
        ];
        for name in ["TZ", "LC_ALL"] {
            given.extend(std::env::var_os(name).map(|value| (name.into(), value)));
        }
        given
    }
}

/// The same one in both sides.
fn commit(folder: &Path, name: &str) {
    let mut git = Command::new("git");
    git.arg("-C").arg(folder);
    git.args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]);
    git.args(["commit", "-q", "--allow-empty", "-m", name]);
    for of in ["GIT_AUTHOR_DATE", "GIT_COMMITTER_DATE"] {
        git.env(of, "2026-01-02T03:04:05Z");
    }
    let done = git.env("GIT_CONFIG_GLOBAL", "").output().unwrap();
    assert!(done.status.success(), "{done:?}");
}

fn output(folder: &Path, asked: &[&str]) -> String {
    let told = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(asked)
        .output();
    String::from_utf8(told.unwrap().stdout).unwrap()
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn node() -> PathBuf {
    let asked = ["-p", "process.execPath"];
    let node = Command::new("node").args(asked).output().unwrap();
    String::from_utf8(node.stdout).unwrap().trim().into()
}

struct Side {
    talk: Talk,
    wiring: Wiring,
    toggles: Arc<Toggles>,
    priority: Arc<AtomicBool>,
    fleet: Fleet,
    place: Arc<Place>,
    catalog: Value,
}

fn told(recovery: Vec<Recovery>) -> JsValue {
    let one = |it: &Recovery| json!({ "member_id": it.member, "team_id": it.team, "worktree_name": it.worktree, "cli": it.cli, "model": it.model, "generation": it.generation, "result": it.result.as_str(), "reason": it.reason });
    let told: Vec<Value> = recovery.iter().map(one).collect();
    JsValue::from(&json!(told))
}

fn lines(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    let lines = whole.lines().filter(|line| !line.is_empty());
    lines
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn launched(chat: &Chat, wiring: &Wiring, side: (&Place, &Arc<AtomicBool>, &Value)) -> Fleet {
    let (place, priority, catalog) = side;
    let priority = priority.clone();
    let ground = Ground {
        launcher: Launcher {
            host: vec![
                env!("CARGO_BIN_EXE_agenthub-core").into(),
                "fleet-host".into(),
            ],
        },
        environment: place.environment().into_iter().collect(),
        home: place.at("home"),
        directory: place.at("memory"),
        programs: Arc::new(Nobody),
        catalog: Arc::new(Models(catalog.clone())),
        priority: Arc::new(move || priority.load(Ordering::SeqCst)),
        residents: Some(Arc::new(AssistantResidents)),
    };
    Fleet::new(chat.clone(), wiring, ground)
}

impl Side {
    async fn open(place: Arc<Place>, agents: &Value, catalog: &Value) -> Self {
        let memory = place.at("memory");
        let file = memory.join("memory-v1.sqlite");
        migrate_file(&file, MigrationOptions::default()).unwrap();
        let toggles = Arc::new(Toggles(AtomicBool::new(true)));
        let context = Context {
            db: Database::open(&file, DatabaseOptions::default()).unwrap(),
            directory: memory.clone(),
            vault: Arc::new(Vault::new(&memory)),
            clock: Arc::new(SystemClock),
            signals: Arc::new(Quiet),
            switches: toggles.clone(),
            host: Arc::new(Host {
                version: "1.0.3".to_owned(),
                system: "synthetic".to_owned(),
                home: place.at("home"),
            }),
            log: Arc::new(Log::new(&memory.join("logs/hub.log"))),
        };
        let store = Store::new(context.clone());
        let options = SnapshotOptions::default();
        let wiring = Wiring {
            store: store.clone(),
            snapshots: Arc::new(SnapshotStore::new(&memory, &memory, options)),
            admission: Arc::new(Admission::new(context)),
            sharing: Arc::new(Wake::default()),
        };
        let chat = Chat::new(store, Timing::default(), Arc::new(|_: &str| true));
        let priority = Arc::new(AtomicBool::new(false));
        let fleet = launched(&chat, &wiring, (&place, &priority, catalog));
        fleet.prepare().await.unwrap();
        Self {
            talk: Talk {
                chat,
                agents: agents.clone(),
                kept: HashMap::new(),
            },
            wiring,
            toggles,
            priority,
            fleet,
            place,
            catalog: catalog.clone(),
        }
    }

    fn teams(&self) -> Teams {
        self.fleet.teams()
    }

    async fn first(&self, query: String) -> Option<Value> {
        let rows = self.talk.sql(query).await.unwrap();
        rows.first().map(JsValue::to_serde)
    }

    async fn member(&self, name: &str) -> Option<Value> {
        let query = format!(
            "SELECT * FROM chat_team_members WHERE worktree_name='{name}' ORDER BY rowid DESC LIMIT 1"
        );
        self.first(query).await
    }

    async fn session_of(&self, name: &str) -> String {
        let member = self.member(name).await.unwrap();
        member["session_id"].as_str().unwrap().to_owned()
    }

    async fn beside(&self, name: &str, kind: &str) -> PathBuf {
        let member = self.member(name).await.unwrap();
        let folder = Path::new(member["workspace_path"].as_str().unwrap());
        let own = folder.file_name().unwrap().to_str().unwrap();
        self.place.at("fake").join(format!("{own}.{kind}"))
    }

    async fn within(&self, what: String, looked: impl AsyncFn() -> bool) -> Value {
        let limit = Instant::now() + SOON;
        while !looked().await {
            if Instant::now() > limit {
                return json!(format!("never: {what}"));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Value::Null
    }

    async fn asks(&self, path: &str, params: &[(&str, &str)]) -> Result<JsValue, Error> {
        let mut routes = self.fleet.routes().iter();
        let route = routes.find(|route| route.path == path && route.method == "GET");
        let request = Request {
            params: params
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            query: JsValue::Object(Vec::new()),
            headers: Vec::new(),
            body: None,
            actor: None,
            cancel: Cancel::never(),
        };
        match self.fleet.handle(route.unwrap(), request).await?.body {
            Body::Json(told) => Ok(told),
            other => panic!("{other:?}"),
        }
    }

    async fn run(&mut self, name: &str, args: &[Value]) -> Result<JsValue, Error> {
        let text = |at: usize| args.get(at).and_then(Value::as_str).map(str::to_owned);
        let first = text(0).unwrap_or_default();
        let teams = self.teams();
        Ok(JsValue::from(&match name {
            "team" => {
                let (raw, agent) = (JsValue::from(&args[2]), self.talk.agent(&args[0]));
                let operation = text(1).unwrap();
                return teams.call(&operation, Some(&raw), agent.as_ref()).await;
            }
            "works" => {
                let member = self.member(&first).await.unwrap();
                let of = |key: &str| member[key].as_str().unwrap().to_owned();
                let agent = json!({ "agent_id": format!("worker-{first}"), "cli_kind": of("cli"), "client": of("cli"), "session_id": format!("gateway-{first}"), "cwd": of("workspace_path") });
                self.talk.agents[&first] = agent;
                let operation = text(1).unwrap();
                if operation == "hook" {
                    let args = [args[0].clone(), args[2].clone()];
                    return self.talk.run("hook", &args).await;
                }
                let raw = JsValue::from(&args[2]);
                let agent: Option<AgentContext> = self.talk.agent(&args[0]);
                return match operation.starts_with("team_") {
                    true => teams.call(&operation, Some(&raw), agent.as_ref()).await,
                    false => {
                        let asked = self.talk.chat.call(&operation, Some(&raw), agent.as_ref());
                        asked.await
                    }
                };
            }
            "resident" => {
                let current = args[2] == true;
                let is_current = move || match current {
                    true => Ok(()),
                    false => Err(ContractError::new(409, "El turno terminó.").into()),
                };
                let errand = Errand {
                    project: first,
                    folder: text(1).unwrap(),
                    is_current: Arc::new(is_current),
                };
                let operation = text(3).unwrap();
                return teams
                    .for_resident(errand, &operation, args[4].clone())
                    .await;
            }
            "order" => {
                use std::io::Write;
                let path = self.beside(&first, "orders").await;
                let mut file = std::fs::OpenOptions::new();
                let mut file = file.create(true).append(true).open(path).unwrap();
                writeln!(file, "{}", args[1]).unwrap();
                Value::Null
            }
            "until" => {
                let state = args[1].clone();
                let looked = async || {
                    let member = self.member(&first).await.unwrap();
                    let runtime = &member["runtime"];
                    let runtime = match runtime.as_str() {
                        Some(text) => serde_json::from_str(text).unwrap(),
                        None => runtime.clone(),
                    };
                    runtime["state"] == state
                };
                self.within(format!("{first} {state}"), looked).await
            }
            "heard" => json!(lines(&self.beside(&first, "log").await)),
            "invitation" => {
                let heard = json!(lines(&self.beside(&first, "log").await)).to_string();
                let token = Regex::new(r"invitation=([\w-]{43})").unwrap();
                let found = token.find_iter(&heard).last();
                json!({ "private": found.map(|found| heard[found.group(1).unwrap()].to_owned()) })
            }
            "happened" => {
                let (kind, many) = (text(1).unwrap(), args[2].as_u64().unwrap());
                let query = format!(
                    "SELECT count(*) AS n FROM chat_team_events e JOIN chat_team_members m ON m.id=e.member_id WHERE m.worktree_name='{first}' AND e.type='{kind}'"
                );
                let looked = async || {
                    let count = self.first(query.clone()).await.unwrap();
                    count["n"].as_f64().unwrap() as u64 >= many
                };
                self.within(format!("{first} {kind}"), looked).await
            }
            "writes" => {
                let member = self.member(&first).await.unwrap();
                let folder = Path::new(member["workspace_path"].as_str().unwrap());
                std::fs::write(folder.join(text(1).unwrap()), "algo").unwrap();
                Value::Null
            }
            "commits" => {
                let member = self.member(&first).await.unwrap();
                let folder = Path::new(member["workspace_path"].as_str().unwrap());
                git(folder, &["add", "-A"]);
                commit(folder, &first);
                Value::Null
            }
            "disk" => {
                let folders = std::fs::read_dir(self.place.at("memory/fleet-worktrees"));
                let folders = folders.map_or(0, Iterator::count);
                let trees = output(&self.place.at("uno"), &["worktree", "list", "--porcelain"]);
                let trees = trees
                    .lines()
                    .filter(|line| line.starts_with("worktree "))
                    .count();
                let branches = output(&self.place.at("uno"), &["branch", "--list"]);
                json!([folders, trees, branches.lines().count()])
            }
            "settings" => {
                let file = self.place.at("fake").join("settings.json");
                std::fs::write(file, args[0].to_string()).unwrap();
                Value::Null
            }
            "switch" => {
                if let Some(priority) = args[0]["priority"].as_bool() {
                    self.priority.store(priority, Ordering::SeqCst);
                }
                if let Some(agents) = args[0]["agents"].as_bool() {
                    self.toggles.0.store(agents, Ordering::SeqCst);
                    self.fleet.modules_changed(ModuleId::Agents).await?;
                }
                Value::Null
            }
            "quota" => {
                let (binding, seen) = (args[0].clone(), args[1].clone());
                let moved = self.talk.chat.write(move |room| {
                    let quotas = hub_memory::agents::allowance::Allowance {
                        sql: room.sql,
                        now: room.now,
                    };
                    let bound = quotas.bind(&binding)?.to_serde();
                    Ok(quotas.ingest(&seen, &bound)?.transitions)
                });
                let moved: Vec<Transition> = moved.await?;
                return Ok(told(teams.quota_changed(&moved).await?));
            }
            "recover" => return Ok(told(teams.recover_all().await?)),
            "look" => {
                watchdog::look_once(&self.talk.chat).await?;
                Value::Null
            }
            "plan" => return teams.plan_for_person(&first).await,
            "prefer" => {
                teams.prefer(&first).await?;
                json!(teams.preferred().await?)
            }
            "finish" => {
                let which = match first.as_str() {
                    "resident" => Which::Resident(text(1)),
                    _ => Which::Derived(text(1)),
                };
                let closed = teams.close_all(which, &text(2).unwrap_or_default()).await?;
                json!({ "closed": closed.closed, "failed": closed.failed })
            }
            "activity" => {
                let session = self.session_of(&first).await;
                let path = "/api/memory/chat/agents/:sessionId/activity";
                return self.asks(path, &[("sessionId", &session)]).await;
            }
            "ready" => {
                let (session, workers) = (self.session_of(&first).await, teams.workers());
                let readiness = match workers.readiness(&session).await? {
                    Readiness::Idle => "idle",
                    Readiness::MidTurn => "mid_turn",
                    Readiness::Busy => "busy",
                    Readiness::Unowned => "unowned",
                };
                let turn = workers.output(&session).await?.map(|output| output.turn);
                json!([readiness, turn, self.fleet.busy().await?.fleet])
            }
            "wake" => {
                let session = self.session_of(&first).await;
                json!(
                    match teams.workers().wake(&session, &text(1).unwrap()).await {
                        Ok(()) => "told",
                        Err(Undelivered::Busy) => "busy",
                        Err(Undelivered::Uncertain) => "uncertain",
                        Err(Undelivered::Failed) => "failed",
                    }
                )
            }
            "restart" => {
                self.fleet.close().await?;
                let side = (&*self.place, &self.priority, &self.catalog);
                self.fleet = launched(&self.talk.chat, &self.wiring, side);
                self.fleet.prepare().await?;
                Value::Null
            }
            _ => return self.talk.run(name, args).await,
        }))
    }
}

/// How many arguments a step has before the name that its answer is kept with.
fn arguments(name: &str) -> usize {
    match name {
        "team" | "works" | "happened" | "finish" => 3,
        "resident" => 5,
        "order" | "until" | "quota" | "wake" => 2,
        "recover" | "look" | "restart" | "disk" => 0,
        "writes" => 2,
        name => talk::arguments(name),
    }
}

async fn ours(place: Arc<Place>, agents: &Value, catalog: &Value, steps: &[Value]) -> Vec<String> {
    let mut side = Side::open(place, agents, catalog).await;
    let mut answers = Vec::new();
    for step in steps {
        let step = step.as_array().unwrap();
        let (name, args) = (step[0].as_str().unwrap(), &step[1..]);
        let (args, keep) = args.split_at(args.len().min(arguments(name)));
        tokio::time::sleep(Duration::from_millis(2)).await;
        let args = side.talk.fill(&json!(args)).await;
        let answer = match side.run(name, args.as_array().unwrap()).await {
            Ok(answer) => answer,
            Err(error) => {
                let why = format!("{error:?}");
                let error = ContractError::from(error);
                let refused = json!([error.status, error.message, error.code]);
                JsValue::from(&match error.status {
                    500 => json!({ "refused": refused, "why": why }),
                    _ => json!({ "refused": refused }),
                })
            }
        };
        let private = answer.get("private").map(JsValue::to_serde);
        if let Some(keep) = keep.first().and_then(Value::as_str) {
            let kept = private.clone().unwrap_or_else(|| answer.to_serde());
            side.talk.kept.insert(keep.to_owned(), kept);
        }
        answers.push(match private {
            Some(_) => "\"private\"".to_owned(),
            None => stringify(&answer),
        });
    }
    side.fleet.close().await.unwrap();
    side.talk.chat.store.context.db.close();
    answers
}

fn theirs(place: &Place, given: &Value) -> Vec<String> {
    let file = place.at("steps.json");
    std::fs::write(&file, given.to_string()).unwrap();
    let mut command = Command::new(node());
    command
        .arg(fixtures().join("teams-reference.mjs"))
        .args([place.at("memory"), file])
        .env_clear();
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let output = command
        .envs(place.environment())
        .env("REPOSITORY", repository.canonicalize().unwrap())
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

/// Without the processes and the invitations, which are others, and with the path that the name of
/// a workspace has inside.
fn compared(steps: &[Value], answers: Vec<String>) -> Vec<String> {
    let other = Regex::new(concat!(
        r#"(?<="(?:pid|process_id)":)\d+|(?<="process_started":")[^"]*"#,
        r"|(?<=invitation=)[\w-]{43}"
    ));
    let named = Regex::new(r"(?<=hub(?:-repo|-virtual)?:)[\w-]{12,}").unwrap();
    let other = other.unwrap();
    let one = |answer: &String| {
        let answer = other.replace_all(answer, "OTHER");
        named.replace_all_with(&answer, |found| {
            let path = URL_SAFE_NO_PAD.decode(&answer[found.range()]).ok();
            let path = path.and_then(|path| String::from_utf8(path).ok());
            path.unwrap_or_else(|| answer[found.range()].to_owned())
        })
    };
    let answers = steps.iter().zip(answers).map(|(step, answer)| {
        // What is kept of a process has its fields in the order in which they came.
        one(&match step[0] == "rows" {
            true => canonical(&hub_js::parse(&answer).unwrap(), KeyOrder::CodeUnits),
            false => answer,
        })
    });
    plain(answers.collect())
}

/// Around the first thing that is different.
fn around(text: &str, other: &str) -> String {
    let same = text
        .chars()
        .zip(other.chars())
        .take_while(|(one, two)| one == two);
    let same = same.count();
    text.chars()
        .skip(same.saturating_sub(160))
        .take(520)
        .collect()
}

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn check(name: &str, script: impl Fn(&Path) -> Vec<Value>) {
    let _alone = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|held| held.into_inner());
    let folder = Folder::new(name);
    let place = Arc::new(Place(folder.0.clone()));
    let agents = json!({
        "ana": { "agent_id": "agent-ana", "cli_kind": "claude_code", "client": "claude_code", "session_id": "gateway-ana", "cwd": place.at("uno") },
        "beto": { "agent_id": "agent-beto", "cli_kind": "codex_cli", "client": "codex_cli", "session_id": "gateway-beto", "cwd": place.at("suelta") },
    });
    let model = |cli: &str, id: &str, efforts: &[&str]| json!({ "cli": cli, "id": id, "efforts": efforts, "source": "cli_reported" });
    let catalog = json!({
        "generated_at": "2026-12-01T00:00:00.000Z",
        "clis": [
            { "id": "claude_code", "launchable": true }, { "id": "codex_cli", "launchable": true },
            { "id": "kiro", "launchable": true }, { "id": "gemini_cli", "launchable": true },
            { "id": "opencode", "launchable": false, "launch_reason": "No." },
        ],
        "models": [
            model("claude_code", "opus", &["high", "low"]), model("codex_cli", "gpt", &["high"]),
            model("kiro", "sol", &["high"]), model("kiro", "luna", &[]), model("gemini_cli", "pro", &[]),
        ],
    });
    let mut steps = script(&place.0);
    steps.extend(tables());
    steps.push(json!([
        "rows",
        "SELECT * FROM process_incidents ORDER BY rowid"
    ]));
    let given = json!({ "agents": agents, "steps": steps, "catalog": catalog });
    place.clean();
    let theirs = compared(&steps, theirs(&place, &given));
    place.clean();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let ours = runtime.block_on(ours(place.clone(), &agents, &catalog, &steps));
    let ours = compared(&steps, ours);
    if let Ok(kept) = std::env::var("TEAMS_TRACE") {
        let all = steps.iter().zip(ours.iter().zip(&theirs));
        let all = all.map(|(step, (ours, theirs))| format!("== {step}\n{ours}\n{theirs}\n"));
        std::fs::write(kept, all.collect::<String>()).unwrap();
    }
    let mut different = Vec::new();
    for (step, (ours, theirs)) in steps.iter().zip(ours.iter().zip(&theirs)) {
        if ours != theirs {
            let step: String = step.to_string().chars().take(300).collect();
            let (ours, theirs) = (around(ours, theirs), around(theirs, ours));
            different.push(format!("== {step}\n-- ours\n{ours}\n-- 1.0.3\n{theirs}"));
        }
    }
    let (count, all) = (different.len(), steps.len());
    different.truncate(12);
    assert!(count == 0, "{count} of {all}\n{}", different.join("\n"));
}

fn team(agent: &str, operation: &str, mut input: Value) -> Value {
    input["session_key"] = json!(format!("@{agent}.session_key"));
    json!(["team", agent, operation, input])
}

fn chat(agent: &str, operation: &str, mut input: Value) -> Value {
    input["session_key"] = json!(format!("@{agent}.session_key"));
    json!(["call", agent, operation, input])
}

fn kept(mut step: Value, name: &str) -> Value {
    step.as_array_mut().unwrap().push(json!(name));
    step
}

/// Who coordinates, in a channel of its own.
fn leader(agent: &str) -> Vec<Value> {
    vec![
        kept(json!(["call", agent, "chat_join", {}]), agent),
        chat(
            agent,
            "chat_set_nick",
            json!({ "nickname": format!("Nick {agent}") }),
        ),
        chat(
            agent,
            "chat_create_channel",
            json!({ "task_key": format!("tarea-{agent}"), "name": "Canal" }),
        ),
    ]
}

fn member(name: &str, cli: &str, model: &str, effort: Option<&str>) -> Value {
    let mut member = json!({ "worktree_name": name, "cli": cli, "model": model, "role": "Quien hace", "task": format!("La parte de {name}"), "prompt": format!("Hacé la parte de {name}") });
    if let Some(effort) = effort {
        member["effort"] = json!(effort);
    }
    member
}

/// A plan that the person confirmed.
fn launch(agent: &str, members: Value) -> Vec<Value> {
    vec![
        kept(
            team(
                agent,
                "team_prepare",
                json!({ "objective": "Probar", "members": members }),
            ),
            "plan",
        ),
        kept(
            team(
                agent,
                "team_launch",
                json!({ "plan_id": "@plan.id", "digest": "@plan.digest", "human_instruction": "dale" }),
            ),
            "plan",
        ),
    ]
}

fn works(name: &str, operation: &str, mut input: Value) -> Value {
    input["session_key"] = json!(format!("@{name}.session_key"));
    json!(["works", name, operation, input])
}

/// The hook of its program tells the hub of the conversation, except in Kiro, which has none.
fn hook(name: &str, event: &str) -> Value {
    let key: String = name.repeat(40).chars().take(40).collect();
    let native = format!(
        "@sql:SELECT runtime->>'native_id' FROM chat_team_members WHERE worktree_name='{name}'"
    );
    let now = "@sql:SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')";
    json!(["works", name, "hook", { "session_key": key, "native_id": native, "event": event, "at": now, "source": "startup" }])
}

/// The member of this name joins with what it was told.
fn joins(name: &str, hooked: bool) -> Vec<Value> {
    let mut steps = vec![
        json!(["until", name, "busy"]),
        json!(["invitation", name, "invitation"]),
    ];
    let mut input = json!({});
    if hooked {
        steps.push(hook(name, "SessionStart"));
        let key: String = name.repeat(40).chars().take(40).collect();
        input["session_key"] = json!(key);
    }
    let invited = json!({ "invitation": "@invitation" });
    let named = json!({ "nickname": format!("Nick {name}") });
    steps.extend([
        json!(["works", name, "chat_join", input, name]),
        works(name, "team_join", invited.clone()),
        works(name, "chat_set_nick", named),
        works(name, "team_join", invited),
    ]);
    steps
}

#[test]
fn a_team_from_its_plan_to_its_end() {
    check("whole", |_| {
        let mut steps = leader("ana");
        steps.push(team("ana", "team_catalog", json!({})));
        let members = json!([
            member("uno", "claude_code", "opus", Some("high")),
            member("dos", "codex_cli", "gpt", Some("high")),
            member("tres", "kiro", "sol", Some("high")),
        ]);
        steps.extend(launch("ana", members));
        for name in ["uno", "dos", "tres"] {
            steps.extend(joins(name, name != "tres"));
            steps.push(json!(["heard", name]));
        }
        steps.push(team("ana", "team_status", json!({ "plan_id": "@plan.id" })));
        steps.push(json!(["plan", "@plan.id"]));
        for name in ["uno", "dos", "tres"] {
            steps.push(json!(["ready", name]));
            steps.push(json!(["order", name, ["says", "Listo el pollo"]]));
            steps.push(json!(["order", name, ["ends"]]));
            steps.push(json!(["until", name, "idle"]));
            steps.push(json!(["activity", name]));
            steps.push(json!(["ready", name]));
        }
        steps.push(team("ana", "team_status", json!({ "plan_id": "@plan.id" })));
        steps.push(team(
            "ana",
            "team_close",
            json!({ "plan_id": "@plan.id", "digest": "@plan.digest", "reason": "Terminamos" }),
        ));
        steps.push(team("ana", "team_status", json!({ "plan_id": "@plan.id" })));
        for name in ["uno", "dos", "tres"] {
            steps.push(json!(["heard", name]));
        }
        steps
    });
}
