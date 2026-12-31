//! The teams of agents with the same steps here and in 1.0.3, over programs that only pretend to
//! be Claude Code, Codex and Kiro. Needs `node`, `git` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

#[path = "../../hub-memory/tests/common/stand_in.rs"]
mod stand_in;
#[path = "../../hub-memory/tests/common/talk.rs"]
mod talk;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_core::companions::Nearby;
use hub_fleet::launch::Launcher;
use hub_js::{JsValue, KeyOrder, canonical, stringify};
use hub_memory::agents::allowance::Transition;
use hub_memory::agents::archive::Timing;
use hub_memory::agents::chat::Chat;
use hub_memory::agents::operations::{Agents, Clients};
use hub_memory::agents::runtime::{Process, Programs, Reach, Readiness, Undelivered};
use hub_memory::agents::teams::service::{Fleet, Ground};
use hub_memory::agents::teams::{Catalog, Errand, Recovery, Teams, Which};
use hub_memory::agents::watchdog;
use hub_memory::assistants::teams::AssistantResidents;
use hub_memory::jobs::Wake;
use hub_memory::log::Log;
use hub_memory::module::{Body, Module, Request};
use hub_memory::registry::Registry;
use hub_memory::schedules::runtime::{Ports, Runtime as Clock};
use hub_memory::service::Wiring;
use hub_memory::service::admission::Admission;
use hub_memory::service::backups::Backups;
use hub_memory::stop::drain::Drain;
use hub_memory::stop::{Arrival, Stops};
use hub_memory::store::Store;
use hub_memory::system::StopConfirmation;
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

/// The key of the copies is not asked to the keychain of the person.
const COPIES: &str = "AGENTHUB_BACKUP_AUTH_KEY";
const SOON: Duration = Duration::from_secs(20);

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
    fn log(&self, line: &str) {
        eprintln!("{line}");
    }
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

/// No program comes in through a route here.
impl Clients for Nobody {
    fn enter<'a>(&'a self, _: &'a Request, _: &'a str) -> Reply<'a, String> {
        Box::pin(async { Err(ContractError::new(403, "Nadie")) })
    }
    fn report<'a>(&'a self, request: &'a Request, agent: &'a str) -> Reply<'a, String> {
        self.enter(request, agent)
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
        for name in ["claude", "codex", "kiro-cli"] {
            stand_in::stand_in(&self.at("bin"), name, &fixtures().join("worker.mjs"));
        }
    }

    /// The hub has variables that the programs should not see.
    fn environment(&self) -> Vec<(OsString, OsString)> {
        let mut given = stand_in::of_the_system(&self.at("home"), &self.at("tmp"));
        given.extend([
            ("PATH".into(), stand_in::search_path(&self.at("bin"))),
            ("FAKE_DIR".into(), self.at("fake").into()),
            ("AGENTHUB_JWT_SECRET".into(), "private".into()),
            ("ORCA_WORKTREE_ID".into(), "of-the-hub".into()),
            ("GIT_DIR".into(), "/nowhere/at/all".into()),
            ("CLAUDECODE".into(), "1".into()),
            ("ELECTRON_RUN_AS_NODE".into(), "1".into()),
            ("NODE_ENV".into(), "test".into()),
        ]);
        for name in ["TZ", "LC_ALL"] {
            given.extend(std::env::var_os(name).map(|value| (name.into(), value)));
        }
        given
    }
}

/// The same one in both sides.
fn commit(folder: &Path, name: &str) {
    let mut git = dated(folder);
    git.args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]);
    git.args(["commit", "-q", "--allow-empty", "-m", name]);
    let done = git.output().unwrap();
    assert!(done.status.success(), "{done:?}");
}

fn dated(folder: &Path) -> Command {
    let mut git = Command::new("git");
    git.arg("-C").arg(folder).env("GIT_CONFIG_GLOBAL", "");
    for of in ["GIT_AUTHOR_DATE", "GIT_COMMITTER_DATE"] {
        git.env(of, "2026-01-02T03:04:05Z");
    }
    git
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
    toggles: Arc<Toggles>,
    priority: Arc<AtomicBool>,
    life: Life,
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

/// What a process of the hub has and the next one does not.
struct Life {
    fleet: Arc<Fleet>,
    stops: Arc<Stops>,
    drain: Arc<Drain>,
    /// The copies only have it borrowed.
    _registry: Arc<Registry>,
}

impl Life {
    async fn begin(
        chat: &Chat,
        arrival: Arrival,
        side: (&Place, &Arc<AtomicBool>, &Value),
    ) -> Self {
        let store = chat.store.clone();
        let context = store.context.clone();
        let memory = side.0.at("memory");
        let options = SnapshotOptions::default();
        let snapshots = Arc::new(SnapshotStore::new(&memory, &memory, options));
        let admission = Arc::new(Admission::new(context.clone()));
        let copies = Backups::new(store.clone(), snapshots.clone(), admission.clone());
        let wiring = Wiring {
            store: store.clone(),
            snapshots,
            admission,
            backups: Arc::new(copies),
            drain: Arc::new(Drain::new(context.clock.clone(), context.signals.clone())),
            arrival,
            sharing: Arc::new(Wake::default()),
        };
        let fleet = Arc::new(launched(chat, &wiring, side));
        let stops = Stops::new(chat.clone(), fleet.runtime().clone(), &wiring);
        let modules: Vec<Arc<dyn Module>> = vec![stops.clone(), fleet.clone()];
        let switches = context.switches.clone();
        let registry = Registry::new(modules, Arc::new(store.clone()), switches, || {});
        let registry = Arc::new(registry.unwrap());
        wiring.backups.watch(&registry);
        let applied = "SELECT apply_transaction_id AS id FROM hub_stops WHERE state='applied' AND reason='update'";
        let applied = context.db.query_writer(applied, Vec::new()).await.unwrap();
        let applied = applied
            .first()
            .and_then(|row| row.text("id"))
            .map(str::to_owned);
        if let Some(transaction) = applied.or(wiring.arrival.transaction.clone()) {
            wiring.drain.begin_startup(&transaction);
        }
        wiring.drain.attach(&wiring.backups).await;
        registry.prepare().await.unwrap();
        Self {
            fleet,
            stops,
            drain: wiring.drain,
            _registry: registry,
        }
    }

    async fn end(&self) {
        self.fleet.close().await.unwrap();
        Module::close(&*self.stops).await.unwrap();
    }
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
        let chat = Chat::new(
            Store::new(context),
            Timing::default(),
            Arc::new(|_: &str| true),
        );
        let priority = Arc::new(AtomicBool::new(false));
        let side = (&*place, &priority, catalog);
        let life = Life::begin(&chat, Arrival::default(), side).await;
        Self {
            talk: Talk {
                chat,
                agents: agents.clone(),
                kept: HashMap::new(),
            },
            toggles,
            priority,
            life,
            place,
            catalog: catalog.clone(),
        }
    }

    fn teams(&self) -> Teams {
        self.life.fleet.teams()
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

    async fn stop_status(&self, id: Option<&str>) -> Result<JsValue, Error> {
        let query = JsValue::from(&match id {
            Some(id) => json!({ "stop_id": id }),
            None => json!({}),
        });
        self.asks_with("GET", &format!("{STOP}/status"), &[], (query, None))
            .await
    }

    async fn asks(
        &self,
        method: &str,
        path: &str,
        params: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<JsValue, Error> {
        let given = (JsValue::Object(Vec::new()), body);
        self.asks_with(method, path, params, given).await
    }

    async fn asks_with(
        &self,
        method: &str,
        path: &str,
        params: &[(&str, &str)],
        (query, body): (JsValue, Option<&Value>),
    ) -> Result<JsValue, Error> {
        let reach = Reach {
            programs: Arc::new(Nobody),
            workers: Some(self.teams().workers()),
            neighbours: None,
            allowed: Arc::new(|_: &str| true),
        };
        let agents = Agents::new(
            self.talk.chat.clone(),
            reach,
            Arc::new(Nobody),
            self.teams(),
        );
        let modules: [&dyn Module; 3] = [&*self.life.fleet, &agents, &*self.life.stops];
        let served = modules.into_iter().find_map(|module| {
            let mut routes = module.routes().iter();
            let route = routes.find(|route| route.path == path && route.method == method);
            route.map(|route| (module, route))
        });
        let (module, route) = served.unwrap();
        let request = Request {
            params: params
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            query,
            headers: Vec::new(),
            body: body.map(JsValue::from),
            actor: body.map(|_| "la-persona".to_owned()),
            cancel: Cancel::never(),
        };
        match module.handle(route, request).await?.body {
            Body::Json(told) => Ok(told),
            other => panic!("{other:?}"),
        }
    }

    async fn run(&mut self, name: &str, args: &[Value]) -> Result<JsValue, Error> {
        let text = |at: usize| args.get(at).and_then(Value::as_str).map(str::to_owned);
        let first = text(0).unwrap_or_default();
        let teams = self.teams();
        if OF_A_MEMBER.contains(&name) {
            let member = self.member(&first).await.unwrap_or_default();
            let needs = match ["activity", "ready", "wake"].contains(&name) {
                true => "session_id",
                false => "workspace_path",
            };
            if member[needs].is_null() {
                return Ok(JsValue::from(&json!("nobody")));
            }
        }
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
                    self.life.fleet.modules_changed(ModuleId::Agents).await?;
                }
                Value::Null
            }
            "person" => {
                let path = format!("/api/memory/chat/{first}");
                return self.asks("POST", &path, &[], Some(&args[1])).await;
            }
            "git" => {
                let asked = args[1].as_array().unwrap().iter();
                let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
                let asked: Vec<&str> = who
                    .into_iter()
                    .chain(asked.map(|it| it.as_str().unwrap()))
                    .collect();
                let mut git = dated(&self.place.at(&first));
                assert!(git.args(asked).output().unwrap().status.success());
                Value::Null
            }
            "rest" => {
                tokio::time::sleep(Duration::from_millis(args[0].as_u64().unwrap())).await;
                Value::Null
            }
            "alive" => {
                let alive = async || json!(self.life.fleet.busy().await.unwrap().fleet) == args[0];
                self.within(format!("{} alive", args[0]), alive).await
            }
            "base" => {
                let told = output(&self.place.at(&first), &["rev-parse", &text(1).unwrap()]);
                json!(told.trim())
            }
            "branches" => {
                let asked = ["for-each-ref", "--format=%(subject)", "refs/heads"];
                let told = output(&self.place.at(&first), &asked);
                let mut told: Vec<_> = told.lines().collect();
                told.sort_unstable();
                json!(told)
            }
            "file" => {
                std::fs::write(self.place.at(&first), text(1).unwrap()).unwrap();
                Value::Null
            }
            "quota" | "sees" => {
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
                if name == "sees" {
                    return Ok(JsValue::from(&json!(moved.len())));
                }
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
                    _ => Which::Derived {
                        project: text(1),
                        reason: text(2).unwrap_or_default(),
                    },
                };
                let closed = teams.close_all(which).await?;
                json!({ "closed": closed.closed, "failed": closed.failed })
            }
            "activity" => {
                let session = self.session_of(&first).await;
                let path = "/api/memory/chat/agents/:sessionId/activity";
                let params = [("sessionId", session.as_str())];
                return self.asks("GET", path, &params, None).await;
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
                json!([readiness, turn, self.life.fleet.busy().await?.fleet])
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
            "prepares" => {
                let (raw, agent) = (JsValue::from(&args[1]), self.talk.agent(&args[0]));
                loop {
                    let plan = teams
                        .call("team_prepare", Some(&raw), agent.as_ref())
                        .await?;
                    let id = plan.to_serde()["id"].as_str().unwrap().to_owned();
                    if json!(*id < *"8") == args[2] {
                        return Ok(plan);
                    }
                    let root = plan.to_serde()["root_thread_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    for query in FORGETS {
                        let query = query.replace("PLAN", &id).replace("ROOT", &root);
                        self.talk.sql(query).await?;
                    }
                }
            }
            "copied" => {
                let looked = async || {
                    let told = self.stop_status(Some(&first)).await.unwrap();
                    told.to_serde()["backup_pending"] == false
                };
                self.within("copied".to_owned(), looked).await
            }
            "orphans" => {
                let ports = Ports {
                    effects: None,
                    synthesizer: None,
                    quota: None,
                    processes: Arc::new(Nearby::here(&self.place.at("home"))),
                    teams: None,
                    events: None,
                    admission: None,
                    owner_id: "owner".to_owned(),
                };
                let (store, zone) = (self.talk.chat.store.clone(), || "UTC".to_owned());
                let clock = Clock::new(store, Arc::default(), Arc::new(zone), ports);
                clock.reconcile_orphans().await.unwrap();
                Value::Null
            }
            "restart" => {
                self.life.end().await;
                let given = |name: &str| {
                    let given = args.first().and_then(|given| given[name].as_str());
                    given.map(str::to_owned)
                };
                let arrival = Arrival {
                    transaction: given("transaction"),
                    previous_stop: given("previous_stop"),
                };
                let side = (&*self.place, &self.priority, &self.catalog);
                self.life = Life::begin(&self.talk.chat, arrival, side).await;
                Value::Null
            }
            "stop" => {
                let door = match first.as_str() {
                    "doors" => {
                        return Ok(JsValue::from(&self.life.drain.status().await));
                    }
                    "admit" => "/api/internal/update-admit".to_owned(),
                    "request" => STOP.to_owned(),
                    door => format!("{STOP}/{door}"),
                };
                if first == "status" {
                    return self.stop_status(args[1]["stop_id"].as_str()).await;
                }
                return self.asks("POST", &door, &[], Some(&args[1])).await;
            }
            "reaches" => {
                let state = args[1].clone();
                let looked = async || {
                    let told = self.stop_status(Some(&first)).await.unwrap();
                    told.to_serde()["state"] == state
                };
                self.within(text(1).unwrap(), looked).await
            }
            "confirm" => {
                let agent: AgentContext = self.talk.agent(&args[0]).unwrap();
                let of = |name: &str| args[1][name].as_str().unwrap();
                let (key, stop) = (of("session_key"), of("stop_id"));
                let stops: &dyn StopConfirmation = &*self.life.stops;
                return Ok(stops.confirm(&agent, key, stop).await?);
            }
            _ => return self.talk.run(name, args).await,
        }))
    }
}

/// Of a plan, as if it had not been prepared.
const FORGETS: [&str; 7] = [
    "DELETE FROM chat_team_events WHERE team_id='PLAN'",
    "DELETE FROM chat_team_members WHERE team_id='PLAN'",
    "DELETE FROM chat_team_plans WHERE id='PLAN'",
    "DELETE FROM chat_messages WHERE thread_id IN (SELECT id FROM chat_threads WHERE 'ROOT' IN (id,team_root_thread_id))",
    "DELETE FROM chat_threads WHERE 'ROOT' IN (id,team_root_thread_id)",
    "UPDATE sqlite_sequence SET seq=(SELECT coalesce(max(seq),0) FROM chat_team_events) WHERE name='chat_team_events'",
    "UPDATE sqlite_sequence SET seq=(SELECT coalesce(max(seq),0) FROM chat_messages) WHERE name='chat_messages'",
];

const STOP: &str = "/api/internal/hub-stop";

const OF_A_MEMBER: [&str; 10] = [
    "activity",
    "commits",
    "heard",
    "invitation",
    "order",
    "ready",
    "until",
    "wake",
    "works",
    "writes",
];

/// How many arguments a step has before the name that its answer is kept with.
fn arguments(name: &str) -> usize {
    match name {
        "team" | "works" | "happened" | "finish" | "prepares" => 3,
        "copied" => 1,
        "resident" => 5,
        "order" | "until" | "quota" | "sees" | "wake" | "person" | "git" | "file" => 2,
        "recover" | "look" | "disk" | "orphans" => 0,
        "restart" => 1,
        "stop" | "reaches" | "confirm" => 2,
        "writes" | "base" => 2,
        "call" => 3,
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
    side.life.end().await;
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
    let repository = Path::new(env!("AGENTHUB_REFERENCE"));
    let output = command
        .envs(place.environment())
        .env(
            "REPOSITORY",
            hub_js::path::realpath_promises(repository).unwrap(),
        )
        .env(COPIES, std::env::var_os(COPIES).unwrap())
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

const SAID: &str = "Listo el pollo";

/// Each program that 1.0.3 starts on Windows takes a PowerShell, with a limit.
fn alone() -> Option<MutexGuard<'static, ()>> {
    static ALONE: Mutex<()> = Mutex::new(());
    cfg!(windows).then(|| ALONE.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Without the processes and the invitations, which are others, and with the path that the name of
/// a workspace has inside.
fn compared(steps: &[Value], answers: Vec<String>) -> Vec<String> {
    let other = Regex::new(concat!(
        r#"(?<="(?:pid|process_id|expires_in_ms|remaining_ms)":)\d+|(?<="process_started":")[^"]*"#,
        r"|(?<=invitation=)[\w-]{43}",
        // It is of the ids of who came back.
        r"|(?<=(?:fleet_resumption|leader_closed):[\w:-]+:)[0-9a-f]{16}\b",
    ));
    let named = Regex::new(r"(?<=hub(?:-repo|-virtual)?:)[\w-]{12,}").unwrap();
    let other = other.unwrap();
    // On Windows 1.0.3 asks PowerShell when a process began, and does not wait long for it. There
    // a program that has lost its input is either still leaving when the signal arrives, or gone.
    let by_chance = Regex::new(concat!(
        r#""process_started":(?:null|"OTHER"),?"#,
        r#"|"(?:exit_signal|hub_signal|hub_signal_order)":"[^"]*",?|"hub_requested":(?:true|false),?"#,
    ));
    let by_chance = by_chance.unwrap();
    let one = |answer: &String| {
        let mut answer = other.replace_all(answer, "OTHER");
        if cfg!(windows) {
            answer = by_chance.replace_all(&answer, "");
        }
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
    let answers = plain(answers.collect());
    answers.iter().map(|answer| in_order(answer)).collect()
}

/// What comes by an id that is another in each side.
fn in_order(answer: &str) -> String {
    let lists = r#"(?<="receipts":)\[[^\]]*\]|(?<="confirmed_members":)\[\[.*?\]\]"#;
    let lists = Regex::new(lists).unwrap();
    lists.replace_all_with(answer, |found| {
        let mut list: Vec<Value> = serde_json::from_str(&answer[found.range()]).unwrap();
        list.sort_by_key(|it| (it["attempt"].as_u64(), it.to_string()));
        json!(list).to_string()
    })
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

fn agents(place: &Place) -> Value {
    json!({
        "ana": { "agent_id": "agent-ana", "cli_kind": "claude_code", "client": "claude_code", "session_id": "gateway-ana", "cwd": place.at("uno") },
        "carla": { "agent_id": "agent-carla", "cli_kind": "codex_cli", "client": "codex_cli", "session_id": "gateway-carla", "cwd": place.at("uno") },
        "beto": { "agent_id": "agent-beto", "cli_kind": "codex_cli", "client": "codex_cli", "session_id": "gateway-beto", "cwd": place.at("suelta") },
    })
}

fn catalog() -> Value {
    let model = |cli: &str, id: &str, efforts: &[&str]| json!({ "cli": cli, "id": id, "efforts": efforts, "source": "cli_reported" });
    json!({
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
    })
}

fn check(name: &str, script: impl Fn(&Path) -> Vec<Value>) {
    let _alone = alone();
    let folder = Folder::new(name);
    let place = Arc::new(Place(folder.0.clone()));
    let (agents, catalog) = (agents(&place), catalog());
    let mut steps = script(&place.0);
    steps.extend(tables());
    for table in [
        "process_incidents",
        "hub_stops",
        "hub_stop_targets",
        "hub_stop_events",
        "hub_stop_member_receipts",
    ] {
        steps.push(json!([
            "rows",
            format!("SELECT * FROM {table} ORDER BY rowid")
        ]));
    }
    let given = json!({ "agents": agents, "steps": steps, "catalog": catalog, "forgets": FORGETS });
    place.clean();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let ours = runtime.block_on(ours(place.clone(), &agents, &catalog, &steps));
    let ours = compared(&steps, ours);
    let told = || {
        place.clean();
        compared(&steps, theirs(&place, &given))
    };
    let mut theirs = told();
    // On a loaded machine 1.0.3 may give up a member that is starting, and what follows is lost.
    let never = |answer: &String| answer.starts_with("\"never: ");
    for _ in 0..2 {
        let mut both = ours.iter().zip(&theirs);
        if !both.any(|(ours, theirs)| never(theirs) && !never(ours)) {
            break;
        }
        theirs = told();
    }
    // 1.0.3 may lose the last letter of what Kiro says.
    for answer in &mut theirs {
        let cut = format!("{:?}", &SAID[..SAID.len() - 1]);
        *answer = answer.replace(&cut, &format!("{SAID:?}"));
    }
    if let Ok(kept) = std::env::var("TEAMS_TRACE") {
        let all = steps.iter().zip(ours.iter().zip(&theirs));
        let all = all.map(|(step, (ours, theirs))| format!("== {step}\n{ours}\n{theirs}\n"));
        let kept = Path::new(&kept).join(name);
        std::fs::write(kept, all.collect::<String>()).unwrap();
    }
    let mut different = Vec::new();
    for (step, (ours, theirs)) in steps.iter().zip(ours.iter().zip(&theirs)) {
        if ours != theirs {
            let step: String = step.to_string().chars().take(300).collect();
            let (mut ours, mut theirs) = (ours.clone(), theirs.clone());
            // The rest usually comes from the first one, which is told whole.
            if !different.is_empty() {
                (ours, theirs) = (around(&ours, &theirs), around(&theirs, &ours));
            }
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

/// The plan of who is first is told before the one of the other.
fn launch_in(agent: &str, members: Value, first: bool) -> Vec<Value> {
    let mut steps = launch(agent, members);
    let input = steps[0][3].clone();
    steps[0] = json!(["prepares", agent, input, first, "plan"]);
    steps
}

fn works(name: &str, operation: &str, mut input: Value) -> Value {
    input["session_key"] = json!(format!("@{name}.session_key"));
    json!(["works", name, operation, input])
}

/// The hook of its program tells the hub of the conversation, except in Kiro, which has none.
fn hook(name: &str, event: &str) -> Value {
    let now = "@sql:SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')";
    let native = of_member(name, "runtime->>'native_id'");
    json!(["works", name, "hook", { "session_key": native, "native_id": native, "event": event, "at": now, "source": "startup" }])
}

/// The member of this name joins with what it was told.
fn joins(name: &str, hooked: bool) -> Vec<Value> {
    joins_as(name, hooked, "Nick")
}

fn joins_as(name: &str, hooked: bool, nick: &str) -> Vec<Value> {
    let mut steps = vec![
        json!(["until", name, "busy"]),
        json!(["invitation", name, "invitation"]),
    ];
    let mut input = json!({});
    if hooked {
        steps.push(hook(name, "SessionStart"));
        input["session_key"] = of_member(name, "runtime->>'native_id'");
    }
    let invited = json!({ "invitation": "@invitation" });
    let named = json!({ "nickname": format!("{nick} {name}") });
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
            steps.push(json!(["order", name, ["says", SAID]]));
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

fn of_member(name: &str, what: &str) -> Value {
    json!(format!(
        "@sql:SELECT {what} FROM chat_team_members WHERE worktree_name='{name}' ORDER BY rowid DESC LIMIT 1"
    ))
}

fn generation(name: &str) -> Value {
    of_member(name, "runtime->>'generation'")
}

fn control(agent: &str, name: &str, action: &str, more: Value) -> Value {
    let mut input = json!({ "plan_id": "@plan.id", "member_id": of_member(name, "id"), "expected_generation": generation(name), "action": action });
    for (key, value) in more.as_object().unwrap() {
        input[key] = value.clone();
    }
    team(agent, "team_control", input)
}

fn status(agent: &str) -> Value {
    team(agent, "team_status", json!({ "plan_id": "@plan.id" }))
}

fn close(agent: &str) -> Value {
    let input = json!({ "plan_id": "@plan.id", "digest": "@plan.digest", "reason": "Terminamos" });
    team(agent, "team_close", input)
}

fn order(name: &str, order: Value, state: &str) -> [Value; 2] {
    [json!(["order", name, order]), json!(["until", name, state])]
}

/// Lets what comes after the state of a process be written down.
fn settled(name: &str) -> Value {
    json!(["ready", name])
}

#[test]
fn a_leader_controls_its_members() {
    check("control", |_| {
        let mut steps = [leader("ana"), leader("beto")].concat();
        let members = json!([
            member("uno", "claude_code", "opus", None),
            member("dos", "codex_cli", "gpt", Some("high")),
        ]);
        steps.extend(launch("ana", members));
        steps.extend(joins("uno", true));
        steps.extend(joins("dos", true));
        steps.extend([
            control("ana", "uno", "start", json!({})),
            control("ana", "uno", "send", json!({})),
            control("ana", "uno", "send", json!({ "text": "Más", "role": "otro" })),
            control("ana", "uno", "edit", json!({})),
            control("ana", "uno", "stop", json!({ "text": "x" })),
            control("ana", "uno", "send", json!({ "text": "Más", "expected_generation": "other" })),
            control("ana", "uno", "send", json!({ "text": "Más", "member_id": "other" })),
            control("ana", "uno", "send", json!({ "text": "Más", "plan_id": "other" })),
            control("beto", "uno", "send", json!({ "text": "Más" })),
            control("beto", "uno", "stop", json!({})),
            works("dos", "team_control", json!({ "plan_id": "@plan.id", "member_id": of_member("uno", "id"), "expected_generation": generation("uno"), "action": "stop" })),
            control("ana", "uno", "send", json!({ "text": "Mientras trabaja" })),
            control("ana", "dos", "send", json!({ "text": "Mientras trabaja" })),
            status("ana"),
        ]);
        steps.extend(order("uno", json!(["ends"]), "idle"));
        steps.extend([
            control("ana", "uno", "send", json!({ "text": "  Otra cosa  " })),
            json!(["until", "uno", "busy"]),
            control("ana", "uno", "interrupt", json!({})),
            control("ana", "dos", "interrupt", json!({})),
            json!(["order", "dos", ["interrupted"]]),
            json!(["until", "dos", "idle"]),
            control("ana", "dos", "interrupt", json!({})),
            control("ana", "dos", "send", json!({ "text": "De nuevo" })),
            json!(["until", "dos", "busy"]),
            json!(["heard", "uno"]),
            json!(["heard", "dos"]),
            json!(["wake", "uno", "Hay algo"]),
            json!(["wake", "dos", "Hay algo"]),
            control(
                "ana",
                "dos",
                "edit",
                json!({ "role": "Otro rol", "task": "Otra tarea", "prompt": "Hacé otra cosa" }),
            ),
            status("ana"),
            control("ana", "dos", "stop", json!({})),
            json!(["until", "dos", "stopped"]),
            settled("dos"),
            control("ana", "dos", "stop", json!({})),
            control("ana", "dos", "send", json!({ "text": "Nadie" })),
            json!(["wake", "dos", "Nadie"]),
            json!(["activity", "dos"]),
            status("ana"),
            control("ana", "dos", "start", json!({})),
            works("dos", "team_join", json!({ "invitation": "@invitation" })),
        ]);
        steps.extend(joins("dos", true));
        steps.extend(joins_as("dos", true, "Otro"));
        steps.extend([
            status("ana"),
            control("ana", "uno", "clear", json!({})),
            json!(["until", "uno", "busy"]),
            json!(["heard", "uno"]),
            status("ana"),
            json!(["switch", { "agents": false }]),
            control("ana", "uno", "stop", json!({})),
            status("ana"),
            json!(["wake", "dos", "Apagado"]),
            json!(["switch", { "agents": true }]),
            json!(["until", "uno", "stopped"]),
            json!(["until", "dos", "stopped"]),
            status("ana"),
            control("ana", "dos", "start", json!({})),
            json!(["until", "dos", "busy"]),
            json!(["disk"]),
            close("beto"),
            close("ana"),
            json!(["disk"]),
            control("ana", "dos", "start", json!({})),
            close("ana"),
            status("ana"),
        ]);
        steps
    });
}

#[test]
fn a_leader_answers_the_questions_of_its_members() {
    check("questions", |_| {
        let mut steps = [leader("ana"), leader("beto")].concat();
        let members = json!([
            member("uno", "claude_code", "opus", None),
            member("dos", "codex_cli", "gpt", None),
        ]);
        steps.extend(launch("ana", members));
        steps.extend(joins("uno", true));
        steps.extend(joins("dos", true));
        let of_claude = json!([{ "question": "¿Cuál?", "header": "Elegir", "multiSelect": false, "options": [{ "label": "A", "description": "La primera" }, { "label": "B", "description": "" }] }]);
        let of_codex = json!([{ "id": "q1", "header": "Elegir", "question": "¿Cuál?", "options": [{ "label": "A", "description": "La primera" }] }, { "id": "q2", "header": "Clave", "question": "¿Qué?", "isSecret": true, "isOther": true }]);
        steps.extend(order(
            "uno",
            json!(["asks", "ask-1", of_claude]),
            "waiting_input",
        ));
        steps.push(settled("uno"));
        steps.push(json!(["order", "dos", ["asks", "ask-1", of_codex]]));
        steps.push(json!(["until", "dos", "waiting_input"]));
        steps.push(settled("dos"));
        steps.push(kept(status("ana"), "seen"));
        steps.push(json!(["plan", "@plan.id"]));
        let question = |name: &str, at: usize| {
            format!(
                "@seen.members.{}.questions.{at}.id",
                usize::from(name == "dos")
            )
        };
        let answer = |agent: &str, name: &str, more: Value| {
            let mut input = json!({ "plan_id": "@plan.id", "member_id": of_member(name, "id"), "expected_generation": generation(name), "question_id": question(name, 0) });
            for (key, value) in more.as_object().unwrap() {
                input[key] = value.clone();
            }
            team(agent, "team_answer", input)
        };
        let inner = "@seen.members.0.questions.0.questions.0.id";
        steps.extend([
            answer("ana", "uno", json!({ "answers": {} })),
            answer("ana", "uno", json!({ "answers": { "otra": { "answers": ["A"] } } })),
            answer("ana", "uno", json!({ "answers": { "0": { "answers": [] } } })),
            answer("ana", "uno", json!({ "question_id": "otra", "answers": { "0": { "answers": ["A"] } } })),
            answer("ana", "uno", json!({ "expected_generation": "otra", "answers": { "0": { "answers": ["A"] } } })),
            answer("beto", "uno", json!({ "answers": { "0": { "answers": ["A"] } } })),
            json!(["rows", format!("SELECT '{inner}' AS id")]),
            answer("ana", "dos", json!({ "answers": { "q1": { "answers": ["A"] } } })),
            answer("ana", "dos", json!({ "answers": { "q1": { "answers": ["A"] }, "q2": { "answers": ["secreto", "otro"] } } })),
            json!(["until", "dos", "busy"]),
            answer("ana", "dos", json!({ "answers": { "q1": { "answers": ["A"] }, "q2": { "answers": ["secreto"] } } })),
            answer("ana", "uno", json!({ "answers": { "0": { "answers": ["A"] } } })),
            answer("ana", "uno", json!({ "answers": { "¿Cuál?": { "answers": ["A"] } } })),
            answer("ana", "uno", json!({ "answers": { "question-1": { "answers": ["A"] } } })),
            answer("ana", "uno", json!({ "answers": { "question_0": { "answers": ["A"] } } })),
            status("ana"),
            json!(["heard", "uno"]),
            json!(["heard", "dos"]),
            chat("ana", "chat_inbox", json!({})),
        ]);
        steps.extend(order("dos", json!(["ends"]), "idle"));
        steps.push(settled("dos"));
        steps.push(json!(["activity", "uno"]));
        steps.push(json!(["activity", "dos"]));
        steps.push(close("ana"));
        steps
    });
}

#[test]
fn what_does_not_start_is_told_and_starts_later() {
    check("failures", |_| {
        let mut steps = leader("ana");
        let four = json!([
            member("uno", "claude_code", "opus", None),
            member("dos", "codex_cli", "gpt", None),
            member("tres", "kiro", "luna", None),
        ]);
        let short = json!({ "help": { "claude": "--print --model" } });
        steps.push(json!(["settings", short]));
        steps.push(team("ana", "team_catalog", json!({})));
        steps.push(team(
            "ana",
            "team_prepare",
            json!({ "objective": "Probar", "members": four }),
        ));
        steps.push(json!(["settings", { "launches": { "claude": ["refuses"], "kiro-cli": ["signed_out", "signed_out"] } }]));
        steps.extend(launch("ana", four));
        for (name, state) in [("uno", "failed"), ("dos", "busy"), ("tres", "failed")] {
            steps.push(json!(["until", name, state]));
        }
        steps.push(status("ana"));
        steps.push(json!(["plan", "@plan.id"]));
        for name in ["uno", "tres", "tres"] {
            steps.push(control("ana", name, "start", json!({})));
            steps.push(status("ana"));
        }
        let again =
            json!({ "plan_id": "@plan.id", "digest": "@plan.digest", "request_id": "lanzar-ana" });
        steps.push(team("ana", "team_launch", again));
        // One that never had a conversation starts with a new one.
        for _ in 0..2 {
            steps.push(control("ana", "tres", "clear", json!({})));
            steps.push(status("ana"));
        }
        steps.extend(joins("uno", true));
        steps.extend(joins("tres", false));
        // The session ends in the middle of the work.
        steps.extend(order("uno", json!(["signed_out"]), "failed"));
        steps.push(settled("uno"));
        steps.extend(order("tres", json!(["signed_out"]), "failed"));
        steps.push(settled("tres"));
        steps.extend(order("dos", json!(["fails"]), "failed"));
        steps.push(settled("dos"));
        steps.push(status("ana"));
        steps.push(chat("ana", "chat_inbox", json!({})));
        steps.push(json!(["settings", { "launches": { "kiro-cli": [] } }]));
        for name in ["uno", "dos", "tres"] {
            steps.push(json!(["wake", name, "Hay algo"]));
            steps.push(control("ana", name, "start", json!({})));
            steps.push(json!(["heard", name]));
        }
        steps.push(status("ana"));
        steps.extend(order("dos", json!(["exits", 7]), "failed"));
        steps.push(status("ana"));
        steps.push(json!(["restart"]));
        steps.push(status("ana"));
        steps.push(control("ana", "uno", "send", json!({ "text": "Hola" })));
        steps.push(control("ana", "uno", "start", json!({})));
        steps.push(control("ana", "uno", "clear", json!({})));
        // What a start of the hub writes down of the processes that the last one left.
        steps.push(json!(["orphans"]));
        steps.push(control("ana", "uno", "start", json!({})));
        steps.push(json!(["until", "uno", "busy"]));
        steps.push(close("ana"));
        steps.push(json!(["disk"]));
        steps
    });
}

fn quota_of(step: &str, cli: &str, model: Option<&str>, used: u32) -> Value {
    let later = |by: &str| format!("@sql:SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now','{by}')");
    let state = if used == 100 {
        "exhausted"
    } else {
        "available"
    };
    let mut seen = json!({ "cli": cli, "provider": "native", "pool_id": "main", "observed_at": later("+0 seconds"), "expires_at": later("+1 hour"),
        "source": { "kind": "native", "adapter": "synthetic" }, "complete": true, "status": state,
        "windows": [{ "id": "5h", "unit": "percent", "used": used, "limit": 100, "remaining": 100 - used, "status": state }] });
    if let Some(model) = model {
        seen["model_scope"] = json!("listed");
        seen["model_ids"] = json!([model]);
    }
    json!([step, { "binding_id": format!("de-{cli}"), "cli": cli, "provider": "native", "sample_started_at": "2026-01-01T00:00:00.000Z" }, seen])
}

/// Everything that happened until now was half an hour before.
fn long_ago() -> [Value; 2] {
    let before = "strftime('%Y-%m-%dT%H:%M:%fZ',";
    let quotas = format!(
        "UPDATE usage_quota_transitions SET observed_at={before}observed_at,'-30 minutes')"
    );
    let members = format!(
        "UPDATE chat_team_members SET runtime=json_set(runtime,'$.updated_at',{before}'now','-29 minutes'))"
    );
    [json!(["sql", quotas]), json!(["sql", members])]
}

#[test]
fn a_quota_that_runs_out_stops_a_team_and_its_return_resumes_it() {
    check("quotas", |_| {
        let members = json!([
            member("uno", "claude_code", "opus", None),
            member("dos", "codex_cli", "gpt", None),
            member("tres", "kiro", "luna", None),
        ]);
        let prepare = json!({ "objective": "Probar", "members": members });
        let mut steps = leader("ana");
        steps.extend([
            quota_of("quota", "codex_cli", None, 40),
            team("ana", "team_catalog", json!({})),
            kept(team("ana", "team_prepare", prepare.clone()), "plan"),
            json!(["plan", "@plan.id"]),
            quota_of("quota", "codex_cli", None, 100),
            team("ana", "team_catalog", json!({})),
            team("ana", "team_launch", json!({ "plan_id": "@plan.id", "digest": "@plan.digest", "human_instruction": "dale" })),
            team("ana", "team_prepare", prepare),
            status("ana"),
            close("ana"),
            quota_of("quota", "codex_cli", None, 50),
            quota_of("quota", "claude_code", Some("opus"), 50),
        ]);
        steps.extend(launch("ana", members));
        steps.extend(joins("uno", true));
        steps.extend(joins("dos", true));
        steps.extend(joins("tres", false));
        steps.push(json!(["recover"]));
        // Without a quota that says so, a turn that fails is only that.
        steps.extend(order("uno", json!(["fails"]), "failed"));
        steps.extend(order("tres", json!(["fails"]), "idle"));
        steps.push(json!(["recover"]));
        steps.push(quota_of("sees", "claude_code", Some("opus"), 100));
        steps.push(quota_of("quota", "codex_cli", None, 100));
        steps.push(control(
            "ana",
            "dos",
            "send",
            json!({ "text": "Sin cuota" }),
        ));
        steps.extend(order("dos", json!(["exhausts"]), "failed"));
        steps.push(settled("dos"));
        steps.extend([
            status("ana"),
            control("ana", "dos", "start", json!({})),
            control("ana", "uno", "clear", json!({})),
            json!(["recover"]),
            json!(["wake", "dos", "Hay algo"]),
            // One that comes back in less than two minutes is not known as the cause.
            quota_of("quota", "codex_cli", None, 10),
            quota_of("quota", "codex_cli", None, 100),
            json!(["alive", 1]),
            json!(["rest", 2000]),
        ]);
        steps.extend(long_ago());
        steps.extend([
            quota_of("quota", "codex_cli", None, 10),
            json!(["until", "dos", "busy"]),
            json!(["heard", "dos"]),
            status("ana"),
            json!(["recover"]),
        ]);
        steps.extend(long_ago());
        steps.extend([
            quota_of("sees", "claude_code", Some("opus"), 10),
            json!(["recover"]),
            json!(["recover"]),
            json!(["until", "uno", "busy"]),
            json!(["heard", "uno"]),
            chat("ana", "chat_inbox", json!({})),
            quota_of("sees", "claude_code", Some("opus"), 100),
        ]);
        // One that cannot go on with its conversation starts another one, once.
        steps.extend(order("uno", json!(["fails"]), "failed"));
        steps.push(json!(["rest", 2000]));
        steps.extend(long_ago());
        steps.push(json!(["sql", "UPDATE chat_team_members SET runtime=json_set(runtime,'$.native_id','a b') WHERE worktree_name='uno'"]));
        steps.push(quota_of("sees", "claude_code", Some("opus"), 10));
        steps.push(json!(["recover"]));
        steps.push(json!(["recover"]));
        steps.push(json!(["until", "uno", "busy"]));
        steps.push(json!(["heard", "uno"]));
        steps.push(status("ana"));
        // The second time that it runs out in the same conversation.
        steps.push(quota_of("quota", "codex_cli", None, 100));
        steps.extend(order("dos", json!(["exhausts"]), "failed"));
        steps.push(settled("dos"));
        steps.push(json!(["rest", 2000]));
        steps.extend(long_ago());
        // Nobody is there to lead when it comes back.
        steps.push(json!(["sql", "UPDATE chat_sessions SET lease_until='2026-01-01T00:00:00.000Z',last_seen_at='2026-01-01T00:00:00.000Z' WHERE agent_id='agent-ana'"]));
        steps.push(quota_of("quota", "codex_cli", None, 20));
        steps.push(json!([
            "sql",
            "UPDATE chat_sessions SET closed_at=now(),lease_until=NULL WHERE agent_id='agent-ana'"
        ]));
        steps.push(json!(["recover"]));
        steps.push(quota_of("quota", "codex_cli", None, 100));
        steps.push(json!(["until", "dos", "busy"]));
        steps.extend(order("dos", json!(["exhausts"]), "failed"));
        steps.push(json!(["rest", 2000]));
        steps.extend(long_ago());
        steps.push(quota_of("sees", "codex_cli", None, 20));
        steps.push(json!(["recover"]));
        steps.push(json!(["recover"]));
        steps
    });
}

#[test]
fn a_team_works_in_folders_and_branches_of_its_own() {
    check("folders", |place| {
        let uno = place.join("uno").display().to_string();
        let mut steps = leader("beto");
        let one = json!([member("uno", "codex_cli", "gpt", None)]);
        let prepare = |more: Value| {
            let mut input = json!({ "objective": "Probar", "members": one });
            for (key, value) in more.as_object().unwrap() {
                input[key] = value.clone();
            }
            team("beto", "team_prepare", input)
        };
        let with = |key: &str, value: Value| {
            let mut changed = member("uno", "codex_cli", "gpt", None);
            changed[key] = value;
            json!({ "members": [changed] })
        };
        steps.push(team("beto", "team_catalog", json!({})));
        steps.extend([
            prepare(json!({ "objective": " " })),
            prepare(json!({ "members": [] })),
            prepare(json!({ "members": [one[0], one[0]] })),
            prepare(json!({ "otro": 1 })),
            prepare(with("worktree_name", json!("../uno"))),
            prepare(with("worktree_name", json!(""))),
            prepare(with("cli", json!("otra"))),
            prepare(with("cli", json!("agy"))),
            prepare(with("model", json!("otro"))),
            prepare(with("effort", json!("ultra"))),
            prepare(with("prompt", json!(""))),
            prepare(with("otro", json!(1))),
            prepare(json!({ "repository_path": place.join("nada").display().to_string() })),
            prepare(json!({ "repository_path": "uno" })),
            prepare(json!({ "base_revision": "HEAD" })),
            prepare(json!({ "base_revision": "f".repeat(40) })),
        ]);
        steps.push(json!(["file", "tmp/.git", "gitdir: /nowhere/at/all"]));
        steps.push(prepare(
            json!({ "repository_path": place.join("tmp").display().to_string() }),
        ));
        // In a folder without Git each one has a copy of nothing.
        steps.extend(launch("beto", one.clone()));
        steps.push(json!(["disk"]));
        steps.extend(joins("uno", true));
        steps.push(json!(["heard", "uno"]));
        steps.push(json!(["writes", "uno", "algo.txt"]));
        steps.push(json!(["plan", "@plan.id"]));
        steps.push(close("beto"));
        steps.push(json!(["disk"]));
        // From a repository that the leader is not in.
        let two = json!([
            member("uno", "codex_cli", "gpt", None),
            member("dos", "claude_code", "opus", None),
            member("tres", "codex_cli", "gpt", None),
        ]);
        let from = |revision: &str| json!({ "objective": "Probar", "members": two, "repository_path": uno, "base_revision": revision, "task_key": "tarea" });
        let first = "@base";
        steps.push(json!(["base", "uno", "HEAD~1", "base"]));
        steps.push(team("beto", "team_prepare", from("f")));
        steps.push(team("beto", "team_prepare", from(&"f".repeat(40))));
        steps.push(kept(team("beto", "team_prepare", from(first)), "plan"));
        steps.push(json!([
            "git",
            "uno",
            ["commit", "-q", "--allow-empty", "-m", "tres"]
        ]));
        let agreed = |digest: &str| {
            team(
                "beto",
                "team_launch",
                json!({ "plan_id": "@plan.id", "digest": digest, "human_instruction": "dale" }),
            )
        };
        steps.push(agreed("otro"));
        steps.push(agreed(&"0".repeat(64)));
        steps.push(team(
            "beto",
            "team_launch",
            json!({ "plan_id": "@plan.id", "digest": "@plan.digest" }),
        ));
        steps.push(agreed("@plan.digest"));
        steps.push(kept(team("beto", "team_prepare", from(first)), "plan"));
        steps.push(kept(agreed("@plan.digest"), "plan"));
        steps.push(agreed("@plan.digest"));
        for name in ["uno", "dos", "tres"] {
            steps.push(json!(["until", name, "busy"]));
        }
        steps.push(json!(["disk"]));
        steps.push(json!(["commits", "uno"]));
        steps.push(json!(["writes", "dos", "algo.txt"]));
        steps.push(json!(["plan", "@plan.id"]));
        steps.push(close("beto"));
        steps.push(json!(["disk"]));
        steps.push(json!(["branches", "uno"]));
        // The same names again, over what stayed.
        steps.push(kept(team("beto", "team_prepare", from(first)), "plan"));
        steps.push(kept(agreed("@plan.digest"), "plan"));
        for name in ["uno", "dos", "tres"] {
            steps.push(json!(["until", name, "busy"]));
        }
        steps.push(json!(["disk"]));
        steps.push(close("beto"));
        steps.push(json!(["branches", "uno"]));
        steps
    });
}

fn person(action: &str, body: Value) -> Value {
    json!(["person", action, body])
}

fn session_of(agent: &str) -> Value {
    json!(format!(
        "@sql:SELECT id FROM chat_sessions WHERE agent_id='agent-{agent}' ORDER BY rowid DESC LIMIT 1"
    ))
}

fn channel_of(agent: &str) -> Value {
    json!(format!(
        "@sql:SELECT channel_id FROM chat_sessions WHERE agent_id='agent-{agent}' ORDER BY rowid DESC LIMIT 1"
    ))
}

#[test]
fn who_leads_a_channel_answers_for_its_team() {
    check("leadership", |_| {
        let mut steps = leader("ana");
        let members = json!([
            member("uno", "claude_code", "opus", None),
            member("dos", "codex_cli", "gpt", None),
        ]);
        let prepare = |agent: &str| {
            team(
                agent,
                "team_prepare",
                json!({ "objective": "Probar", "members": members }),
            )
        };
        // Another conversation in the same channel that does not lead it.
        steps.extend([
            json!(["call", "carla", "chat_join", {}, "carla"]),
            json!(["call", "carla", "chat_set_nick", { "session_key": "@carla.session_key", "nickname": "Nick carla" }]),
            json!(["sql", "UPDATE chat_sessions SET channel_id=(SELECT channel_id FROM chat_sessions WHERE agent_id='agent-ana') WHERE agent_id='agent-carla'"]),
            team("carla", "team_catalog", json!({})),
            prepare("carla"),
            team("nadie", "team_catalog", json!({})),
        ]);
        steps.extend(launch("ana", members.clone()));
        steps.extend(joins("uno", true));
        steps.extend(joins("dos", true));
        let directive = |agent: &str, to: Value| {
            chat(
                agent,
                "chat_send",
                json!({ "thread_id": "@plan.root_thread_id", "text": "Hacelo", "mentions": [to], "directive": true, "request_id": format!("orden-{agent}") }),
            )
        };
        let of_uno = of_member("uno", "session_id");
        steps.extend([
            directive("carla", of_uno.clone()),
            directive("ana", session_of("carla")),
            directive("ana", of_uno.clone()),
            works("uno", "chat_inbox", json!({})),
            status("carla"),
            person("coordinator", json!({ "channel_id": channel_of("ana"), "participant_id": session_of("carla"), "expected_leader_id": "otro" })),
            person("coordinator", json!({ "channel_id": channel_of("ana"), "participant_id": session_of("carla"), "expected_leader_id": session_of("ana") })),
            json!(["until", "uno", "stopped"]),
            json!(["until", "dos", "stopped"]),
            status("ana"),
            status("carla"),
            control("ana", "uno", "start", json!({})),
            control("carla", "uno", "start", json!({})),
            works("uno", "chat_inbox", json!({})),
            json!(["disk"]),
            close("ana"),
            prepare("ana"),
        ]);
        // The one that leads now has its own team, until the channel is deleted.
        steps.extend(launch("carla", members.clone()));
        steps.push(json!(["until", "uno", "busy"]));
        steps.push(json!(["until", "dos", "busy"]));
        steps.push(json!(["commits", "dos"]));
        let removed = json!({ "channel_id": channel_of("carla"), "reason": "No va más" });
        steps.push(person("channels/delete", removed.clone()));
        steps.push(json!(["until", "uno", "stopped"]));
        steps.push(json!(["until", "dos", "stopped"]));
        steps.push(status("carla"));
        steps.push(json!(["disk"]));
        steps.push(person("channels/delete", removed));
        steps.push(person(
            "channels/restore",
            json!({ "channel_id": channel_of("carla") }),
        ));
        steps.push(status("carla"));
        // A leader that ends its conversation.
        steps.push(json!(["call", "beto", "chat_join", {}, "beto"]));
        steps.push(json!(["call", "beto", "chat_set_nick", { "session_key": "@beto.session_key", "nickname": "Nick beto" }]));
        steps.push(chat(
            "beto",
            "chat_create_channel",
            json!({ "task_key": "tarea-beto", "name": "Canal" }),
        ));
        steps.extend(launch("beto", members));
        steps.push(json!(["until", "uno", "busy"]));
        steps.push(json!(["until", "dos", "busy"]));
        steps.push(person("kick", json!({ "channel_id": channel_of("beto"), "participant_id": of_member("uno", "session_id"), "reason": "No hace falta" })));
        steps.push(json!(["hook", "beto", { "session_key": "@beto.session_key", "native_id": "gateway-beto", "event": "SessionEnd", "at": "@sql:SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')" }]));
        steps.push(json!(["rest", 500]));
        steps.push(status("beto"));
        steps.push(control("beto", "uno", "stop", json!({})));
        steps.push(json!(["look"]));
        steps.push(close("beto"));
        steps.push(json!(["restart"]));
        steps.push(status("beto"));
        steps
    });
}

#[test]
fn a_resident_leads_the_team_of_its_project() {
    check("resident", |place| {
        let folder = place.join("uno").display().to_string();
        let project = "@sql:SELECT id FROM entities WHERE kind='project' ORDER BY rowid LIMIT 1";
        let asks = |operation: &str, input: Value| {
            json!(["resident", project, folder, true, operation, input])
        };
        let members = json!([
            member("uno", "claude_code", "opus", None),
            member("dos", "codex_cli", "gpt", None),
        ]);
        let prepare = json!({ "objective": "Probar", "members": members });
        let of_plan = |more: Value| {
            let mut input = json!({ "plan_id": "@plan.id" });
            for (key, value) in more.as_object().unwrap() {
                input[key] = value.clone();
            }
            input
        };
        let governs = |name: &str, action: &str, more: Value| {
            let mut input = of_plan(more);
            input["member_id"] = of_member(name, "id");
            input["expected_generation"] = generation(name);
            input["action"] = json!(action);
            asks("control", input)
        };
        let owns = json!({ "folders": [place.join("uno").display().to_string()] });
        let mut steps = vec![json!([
            "sql",
            format!(
                "INSERT INTO entities(id,kind,title,data) VALUES('00000000-0000-4000-8000-000000000001','project','Atlas','{owns}')"
            )
        ])];
        steps.extend(leader("ana"));
        steps.extend([
            asks("list", json!({})),
            json!(["sql", "INSERT INTO assistant_profiles(project_id,config,version) SELECT id,'{\"active\":true}',0 FROM entities WHERE kind='project'"]),
            json!(["resident", project, folder, false, "list", {}]),
            json!(["resident", project, place.join("nada").display().to_string(), true, "list", {}]),
            json!(["resident", project, "uno", true, "list", {}]),
            json!(["resident", "11111111-2222-4333-8444-555555555555", folder, true, "list", {}]),
            asks("list", json!({})),
            asks("list", json!({ "otro": 1 })),
            asks("catalog", json!({})),
            asks("prepare", json!({ "objective": "Probar", "members": members, "repository_path": folder })),
            asks("prepare", json!({ "objective": "Probar", "members": members, "session_key": "@ana.session_key" })),
            json!(["resident", project, folder, true, "prepare", prepare, "plan"]),
            asks("launch", of_plan(json!({ "digest": "@plan.digest" }))),
            json!(["sql", "INSERT INTO settings(key,value) VALUES('ai','{\"remote_processing_enabled\":true}') ON CONFLICT(key) DO UPDATE SET value=excluded.value"]),
            asks("launch", of_plan(json!({ "digest": "@plan.digest", "human_instruction": "dale" }))),
            asks("launch", of_plan(json!({ "digest": "@plan.digest" }))),
        ]);
        steps.extend(joins("uno", true));
        steps.extend(joins("dos", true));
        let says = |more: Value| {
            let mut input = of_plan(json!({ "thread_id": "@plan.root_thread_id" }));
            for (key, value) in more.as_object().unwrap() {
                input[key] = value.clone();
            }
            input
        };
        steps.extend([
            asks("status", of_plan(json!({}))),
            asks("read", says(json!({}))),
            asks("read", says(json!({ "limit": 1, "offset": 1 }))),
            asks("read", says(json!({ "otro": 1 }))),
            asks("read", json!({ "plan_id": "@plan.id", "thread_id": "11111111-2222-4333-8444-555555555555" })),
            asks("message", says(json!({ "text": "Hola", "mentions": [of_member("uno", "session_id")], "directive": true, "request_id": "hola" }))),
            asks("message", says(json!({ "text": "Hola", "mentions": [], "request_id": "hola-2", "title": "x" }))),
            governs("dos", "send", json!({ "text": "Más" })),
            json!(["heard", "dos"]),
            governs("dos", "stop", json!({})),
            json!(["until", "dos", "stopped"]),
            json!(["sql", "UPDATE settings SET value='{\"remote_processing_enabled\":false}' WHERE key='ai'"]),
            governs("dos", "start", json!({})),
            governs("uno", "stop", json!({})),
            json!(["sql", "UPDATE settings SET value='{\"remote_processing_enabled\":true}' WHERE key='ai'"]),
            governs("dos", "start", json!({})),
            json!(["until", "dos", "busy"]),
            control("ana", "dos", "stop", json!({})),
            asks("list", json!({})),
            asks("otra", json!({})),
            asks("close", of_plan(json!({ "digest": "@plan.digest", "reason": "Listo" }))),
            asks("list", json!({})),
            json!(["disk"]),
            json!(["resident", project, folder, true, "prepare", prepare, "plan"]),
            asks("launch", of_plan(json!({ "digest": "@plan.digest" }))),
            json!(["until", "uno", "busy"]),
            json!(["finish", "resident", project, "Se apagó"]),
            asks("status", of_plan(json!({}))),
            json!(["sql", "UPDATE assistant_profiles SET config='{\"active\":false}'"]),
            asks("list", json!({})),
            json!(["prefer", "native"]),
            json!(["prefer", "hub"]),
        ]);
        steps
    });
}

fn stop(operation: &str, input: Value) -> Value {
    json!(["stop", operation, input])
}

/// Of the stop that was asked for last.
fn of_stop(operation: &str, more: Value) -> Value {
    let mut input = json!({ "stop_id": "@stop.stop_id" });
    for (key, value) in more.as_object().unwrap() {
        input[key] = value.clone();
    }
    stop(operation, input)
}

fn asks_stop(source: u8, reason: &str) -> Value {
    let source = format!("00000000-0000-4000-8000-00000000000{source}");
    let input = json!({ "source_id": source, "reason": reason });
    kept(stop("request", input), "stop")
}

fn reaches(state: &str) -> Value {
    json!(["reaches", "@stop.stop_id", state])
}

fn confirms(agent: &str) -> Value {
    json!(["confirm", agent, { "session_key": format!("@{agent}.session_key"), "stop_id": "@stop.stop_id" }])
}

fn turn(agent: &str, event: &str) -> Value {
    let now = "@sql:SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')";
    json!(["hook", agent, { "session_key": format!("@{agent}.session_key"), "native_id": format!("gateway-{agent}"), "event": event, "at": now }])
}

fn past(column: &str) -> Value {
    json!([
        "sql",
        format!(
            "UPDATE hub_stops SET {column}='2026-01-01T00:00:00.000Z' WHERE state NOT IN ('cancelled','postponed','resumed')"
        )
    ])
}

/// The hub tells it what waited for its first turn to end, and that is another turn.
fn rests(name: &str) -> Vec<Value> {
    let mut steps = Vec::from(order(name, json!(["obeys"]), "idle"));
    steps.push(json!(["rest", 1000]));
    steps.push(json!(["until", name, "idle"]));
    steps
}

const NOTICES: &str = "SELECT * FROM chat_status_notices ORDER BY created_at,rowid";

#[test]
fn an_update_waits_for_a_team_and_the_next_process_tells_it() {
    check("update", |_| {
        let members = json!([
            member("uno", "claude_code", "opus", None),
            member("dos", "codex_cli", "gpt", None),
        ]);
        let mut steps = leader("ana");
        steps.push(stop("status", json!({})));
        steps.extend(launch("ana", members));
        steps.extend(joins("uno", true));
        steps.extend(joins("dos", true));
        steps.push(json!(["call", "carla", "chat_join", {}, "carla"]));
        steps.extend([
            asks_stop(1, "update"),
            reaches("waiting_confirmations"),
            asks_stop(1, "update"),
            of_stop("status", json!({})),
            json!(["rows", NOTICES]),
            chat("ana", "chat_inbox", json!({})),
            confirms("carla"),
            confirms("uno"),
            json!(["confirm", "ana", { "session_key": "@ana.session_key", "stop_id": "11111111-2222-4333-8444-555555555555" }]),
            turn("ana", "UserPromptSubmit"),
            confirms("ana"),
            confirms("ana"),
            // The copy of the data is made in between.
            reaches("waiting_members"),
            of_stop("status", json!({})),
            // The door is closed and the work in course goes on.
            control("ana", "uno", "send", json!({ "text": "Terminá" })),
        ]);
        steps.extend(order("uno", json!(["ends"]), "idle"));
        steps.push(of_stop("status", json!({})));
        steps.push(turn("ana", "Stop"));
        steps.push(of_stop("status", json!({})));
        steps.extend(order("dos", json!(["ends"]), "idle"));
        steps.extend([
            reaches("ready"),
            of_stop("status", json!({})),
            json!(["until", "uno", "stopped"]),
            json!(["until", "dos", "stopped"]),
            json!(["heard", "uno"]),
            json!(["heard", "dos"]),
            status("ana"),
            control("ana", "uno", "start", json!({})),
            of_stop("retry", json!({})),
            of_stop("cancel", json!({ "reason": "Después" })),
            confirms("ana"),
            json!(["rows", NOTICES]),
            control("ana", "uno", "start", json!({})),
            json!(["until", "uno", "busy"]),
        ]);
        steps.extend(rests("uno"));
        steps.extend([
            asks_stop(2, "update"),
            confirms("ana"),
            reaches("ready"),
            kept(of_stop("drain", json!({})), "lease"),
            of_stop("commit", json!({})),
            of_stop("commit", json!({ "transaction_id": "trans-0001" })),
            of_stop("status", json!({})),
            json!(["restart"]),
            json!(["orphans"]),
            kept(stop("doors", json!({})), "doors"),
            status("ana"),
            control("ana", "uno", "start", json!({})),
            stop(
                "admit",
                json!({ "transaction_id": "trans-0002", "boot_id": "@doors.boot_id" }),
            ),
            stop(
                "admit",
                json!({ "transaction_id": "trans-0001", "boot_id": "@doors.boot_id" }),
            ),
            of_stop("status", json!({})),
            json!(["rows", NOTICES]),
            chat("ana", "chat_inbox", json!({})),
            control("ana", "uno", "start", json!({})),
            json!(["until", "uno", "busy"]),
        ]);
        steps
    });
}

/// In 1.0.3 it is never known whether the ones of a plan without a launch have a process.
#[test]
fn a_plan_that_was_not_launched_holds_nothing() {
    let mut steps = leader("ana");
    let members = json!([member("uno", "claude_code", "opus", None)]);
    steps.push(team(
        "ana",
        "team_prepare",
        json!({ "objective": "Probar", "members": members }),
    ));
    steps.extend([asks_stop(1, "update"), reaches("ready")]);
    assert_eq!(only_ours("unlaunched", &steps).last().unwrap(), "null");
}

/// In 1.0.3 it goes back to wait for the confirmation each time that it is looked at.
#[test]
fn who_does_not_confirm_does_not_hold_who_leaves() {
    let mut steps = leader("ana");
    let members = json!([member("uno", "claude_code", "opus", None)]);
    steps.extend(launch("ana", members));
    steps.extend([
        json!(["until", "uno", "busy"]),
        asks_stop(1, "quit"),
        reaches("waiting_confirmations"),
        past("force_at"),
        reaches("ready"),
        of_stop("status", json!({})),
        of_stop("drain", json!({})),
        of_stop("commit", json!({})),
    ]);
    let answers = only_ours("unconfirmed", &steps);
    let [status, drain, commit] = answers.last_chunk().unwrap();
    assert!(status.contains(r#""state":"ready""#), "{status}");
    assert!(drain.contains(r#""ok":true"#), "{drain}");
    assert!(commit.contains(r#""state":"applied""#), "{commit}");
}

fn only_ours(name: &str, steps: &[Value]) -> Vec<String> {
    assert!(std::env::var_os(COPIES).is_some());
    let _alone = alone();
    let folder = Folder::new(name);
    let place = Arc::new(Place(folder.0.clone()));
    place.clean();
    let (agents, catalog) = (agents(&place), catalog());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(ours(place, &agents, &catalog, steps))
}

#[test]
fn a_person_who_leaves_does_not_wait_forever() {
    check("quit", |_| {
        let mut steps = leader("ana");
        steps.extend(leader("beto"));
        let of_ana = json!([
            member("uno", "claude_code", "opus", None),
            member("dos", "kiro", "sol", None),
        ]);
        let of_beto = json!([member("tres", "codex_cli", "gpt", None)]);
        steps.extend(launch_in("beto", of_beto, true));
        steps.extend(launch_in("ana", of_ana, false));
        for name in ["uno", "dos", "tres"] {
            steps.push(json!(["until", name, "busy"]));
        }
        steps.extend([
            asks_stop(1, "quit"),
            reaches("waiting_confirmations"),
            confirms("beto"),
            of_stop("status", json!({})),
            past("deadline_at"),
            of_stop("status", json!({})),
            json!(["rows", NOTICES]),
            confirms("ana"),
            json!(["copied", "@stop.stop_id"]),
            past("force_at"),
            of_stop("cancel", json!({ "reason": "Me arrepentí" })),
            reaches("ready"),
            of_stop("status", json!({})),
        ]);
        for name in ["uno", "dos", "tres"] {
            steps.push(json!(["until", name, "stopped"]));
            steps.push(json!(["heard", name]));
        }
        steps.extend([
            of_stop("cancel", json!({ "reason": "Me arrepentí" })),
            past("ready_at"),
            of_stop("status", json!({})),
            control("ana", "uno", "start", json!({})),
            json!(["until", "uno", "busy"]),
        ]);
        steps.extend(rests("uno"));
        steps.extend([
            asks_stop(2, "quit"),
            confirms("ana"),
            confirms("beto"),
            reaches("ready"),
            of_stop("drain", json!({})),
            of_stop("commit", json!({})),
            json!(["restart"]),
            json!(["orphans"]),
            stop("status", json!({})),
            of_stop("status", json!({})),
            json!(["rows", NOTICES]),
            control("ana", "uno", "start", json!({})),
            json!(["until", "uno", "busy"]),
        ]);
        steps
    });
}

#[test]
fn who_leads_changes_while_a_stop_waits() {
    check("changes", |_| {
        let mut steps = leader("ana");
        steps.extend(leader("beto"));
        let one = |name: &str| json!([member(name, "claude_code", "opus", None)]);
        steps.extend([
            json!(["call", "carla", "chat_join", {}, "carla"]),
            json!(["call", "carla", "chat_set_nick", { "session_key": "@carla.session_key", "nickname": "Nick carla" }]),
            json!(["sql", "UPDATE chat_sessions SET channel_id=(SELECT channel_id FROM chat_sessions WHERE agent_id='agent-ana') WHERE agent_id='agent-carla'"]),
        ]);
        steps.extend(launch_in("ana", one("uno"), true));
        steps.push(json!(["until", "uno", "busy"]));
        steps.extend([asks_stop(1, "update"), reaches("waiting_confirmations")]);
        // Another team begins before the door closes.
        steps.extend(launch_in("beto", one("dos"), false));
        steps.push(json!(["until", "dos", "busy"]));
        // Without joining, each time that it is told to be free it is invited again.
        steps.extend(joins("dos", false));
        steps.push(json!(["copied", "@stop.stop_id"]));
        steps.extend([
            confirms("ana"),
            of_stop("status", json!({})),
            confirms("beto"),
            of_stop("status", json!({})),
            person("coordinator", json!({ "channel_id": channel_of("ana"), "participant_id": session_of("carla"), "expected_leader_id": session_of("ana") })),
            of_stop("status", json!({})),
            confirms("ana"),
            confirms("carla"),
            of_stop("retry", json!({})),
            of_stop("status", json!({})),
        ]);
        steps.extend(order("dos", json!(["ends"]), "idle"));
        steps.extend([
            of_stop("status", json!({})),
            json!(["rows", NOTICES]),
            of_stop("cancel", json!({ "reason": "Basta" })),
            // The process goes away with a stop that waits, and the next one goes on with it.
            asks_stop(2, "update"),
            json!(["copied", "@stop.stop_id"]),
            json!(["restart"]),
            json!(["orphans"]),
            of_stop("status", json!({})),
            confirms("beto"),
            reaches("ready"),
            of_stop("status", json!({})),
            json!(["restart", { "previous_stop": "00000000-0000-4000-8000-000000000002" }]),
            of_stop("status", json!({})),
            stop("status", json!({})),
            asks_stop(3, "quit"),
            json!(["copied", "@stop.stop_id"]),
            json!(["restart"]),
            of_stop("status", json!({})),
            asks_stop(4, "update"),
            // The copy closes the door too, and who postpones meanwhile finds it closed.
            json!(["copied", "@stop.stop_id"]),
            past("deadline_at"),
            reaches("postponed"),
            of_stop("status", json!({})),
            json!(["rows", NOTICES]),
        ]);
        steps
    });
}
