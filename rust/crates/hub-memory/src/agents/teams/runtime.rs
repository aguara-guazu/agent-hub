//! The processes of the members: what the hub keeps of each one and what reaches it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::modules::ModuleId;
use hub_contracts::usage::{KiroSessionContext, parse_kiro_session_info};
use hub_fleet::fleet::{Fleet, KiroInfo, Observer, Timing, Unopened};
use hub_fleet::launch::Launcher;
use hub_fleet::login::{Limits, Listener, Login, Source, Stopped};
use hub_fleet::status::{Fault, State, Status};
use hub_js::{JsValue, utf16_len};
use hub_store::{Param, Row, Transaction};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::super::access::iso;
use super::super::chat::Chat;
use super::super::consumption;
use super::super::guidance::RESIDENT_APPROVAL;
use super::super::room::{RESIDENT, Room, id_of, refused};
use super::super::runtime::{Output, Process, Programs, Readiness, Undelivered, Workers};
use super::commands::Commands;
use super::workspaces::Workspaces;
use crate::data::{Data, head, js, new_id};
use crate::error::Result;
use crate::module::Reply;
use crate::service::admission::Admission;
use crate::sql::one;

const LONGEST_TEXT: usize = 24_000;
const NOT_AUTHORIZED: &str =
    "El equipo o sus sesiones ya no están autorizados para recibir el aviso.";

/// Which projects have an assistant that may form teams.
pub trait Residents: Send + Sync {
    fn check(&self, sql: &Transaction<'_>, project: &str, delegates: bool) -> Result<()>;
}

type Later = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// What is done for a member that is free and has not joined, with the generation it has.
pub type Unjoined = Box<dyn Fn(String, String) -> Later + Send + Sync>;

/// What is kept of the process of a member.
#[derive(Clone, Debug)]
pub struct Kept(pub Data);

impl Kept {
    /// Older or incomplete data do not tell whose a process is.
    pub fn of(member: &Row) -> Option<Self> {
        let kept = Data::new(member.json("runtime").ok().flatten());
        let is_hub = kept.string("provider").as_deref() == Some("hub");
        (is_hub && kept.string("generation").is_some()).then_some(Self(kept))
    }

    pub fn text(&self, key: &str) -> Option<String> {
        self.0.string(key)
    }

    pub fn is(&self, key: &str, value: &str) -> bool {
        self.text(key).as_deref() == Some(value)
    }

    pub fn generation(&self) -> String {
        self.text("generation").unwrap_or_default()
    }

    fn fields(&self, names: &'static [&'static str]) -> Vec<(&'static str, JsValue)> {
        let value = |name: &'static str| Some((name, self.0.get(name)?.clone()));
        names.iter().filter_map(|name| value(name)).collect()
    }
}

/// Of every change of state in the log.
const CHANGE: [&str; 21] = [
    "error_code",
    "error_cause",
    "phase",
    "phase_started_at",
    "acp_error_code",
    "started_at",
    "failed_at",
    "exit_at",
    "exit_code",
    "exit_signal",
    "hub_signal",
    "hub_signal_at",
    "stderr_category",
    "binary_path",
    "binary_version",
    "recovery_state",
    "cleanup_state",
    "cleanup_error",
    "cli",
    "native_id",
    "state",
];

/// Of the end of each process.
const FINAL: [&str; 17] = [
    "cli",
    "native_id",
    "state",
    "error_code",
    "error_cause",
    "phase",
    "acp_error_code",
    "started_at",
    "failed_at",
    "exit_at",
    "exit_code",
    "exit_signal",
    "hub_signal",
    "hub_signal_at",
    "stderr_category",
    "binary_path",
    "binary_version",
];

/// What a change left, for what is done once it is kept.
struct Change {
    kept: Kept,
    session: Option<String>,
    stopped: Stopped,
    /// The state it had, when it is of the same process.
    from: Option<String>,
    is_other: bool,
    is_final: bool,
    unlinked: bool,
}

/// The programs give a conversation its id: one that contradicts the known one is refused.
fn link_conversation(room: &Room<'_, '_>, session: &str, native: &str) -> Result<()> {
    let query = "SELECT native_id FROM chat_sessions WHERE id=$1";
    let known = one(room.sql, query, &[session.into()])?;
    let known = known.ok_or_else(|| refused(409, "La sesión del miembro ya no existe."))?;
    if let Some(known) = known.text("native_id").filter(|known| !known.is_empty()) {
        let message = "El id nativo ACP de la sesión contradice el runtime del miembro.";
        return Ok(check(known == native, message, 409)?);
    }
    room.sql.query(
        "UPDATE chat_sessions SET native_id=$2,id_captured_by='fleet_protocol',\
         id_captured_at=now(),resumable=1 WHERE id=$1",
        &[session.into(), native.into()],
    )?;
    Ok(())
}

const MEMBER: &str =
    "SELECT id,session_id,team_id,worktree_name,runtime FROM chat_team_members WHERE id=$1";

/// `None` when it is of a process that the member no longer has.
fn keep(room: &Room<'_, '_>, status: &Status, generation: &str) -> Result<Option<Change>> {
    let member = one(room.sql, MEMBER, &[status.id.as_str().into()])?;
    let unknown = "El proceso no corresponde a un miembro de equipo registrado.";
    let member = member.ok_or_else(|| refused(409, unknown))?;
    let previous = Kept::of(&member);
    let same = previous.as_ref();
    let same = same.filter(|previous| previous.generation() == generation);
    if status.state != State::Starting && previous.is_some() && same.is_none() {
        return Ok(None);
    }
    let now = iso(room.now);
    let mut kept = Data::new(Some(&js(Value::Object(status.to_value()))));
    // A later snapshot may not have them.
    for name in ["turn_id", "native_id", "final_logged_at"] {
        let before = same.and_then(|same| same.text(name));
        if let Some(before) = before.filter(|_| kept.string(name).is_none()) {
            kept.set(name, before);
        }
    }
    kept.set("provider", "hub");
    kept.set("generation", generation);
    kept.set("updated_at", now.as_str());
    let session = member.text("session_id").map(str::to_owned);
    let native = kept.string("native_id");
    let conversation = session.as_deref().zip(native.as_deref());
    if let Some((session, native)) = conversation
        && status.cli == hub_fleet::status::Cli::Kiro
    {
        link_conversation(room, session, native)?;
    }
    let is_final = status.known.ended.is_some() && kept.string("final_logged_at").is_none();
    if is_final {
        kept.set("final_logged_at", now.as_str());
    }
    let update = "UPDATE chat_team_members SET runtime=$1 WHERE id=$2";
    let value = Param::Json(kept.value().clone());
    room.sql
        .query(update, &[value, status.id.as_str().into()])?;
    let before = previous.as_ref().and_then(|it| it.text("native_id"));
    // What it uses is not worth losing the change that confirms a launch.
    let unlinked = conversation.is_some_and(|(session, native)| {
        let cli = status.cli.name();
        before.as_deref() != Some(native)
            && consumption::link(room.sql, session, cli, native, "fleet_runtime").is_err()
    });
    let text = |name: &str| member.text(name).unwrap_or_default().to_owned();
    let from = same.and_then(|same| same.text("state"));
    let state = status.state.as_str();
    Ok(Some(Change {
        is_other: same.is_none() || from.as_deref() != Some(state),
        kept: Kept(kept),
        stopped: Stopped {
            member_id: status.id.clone(),
            team_id: text("team_id"),
            name: text("worktree_name"),
        },
        session,
        from,
        is_final,
        unlinked,
    }))
}

/// Tells the session what its process does. `false` when nothing changes.
fn tell_session(room: &Room<'_, '_>, session: &str, kept: &Kept) -> Result<bool> {
    let turn = kept.text("turn_id");
    let event = match kept.text("state").as_deref() {
        Some("busy") if turn.as_deref().is_some_and(|turn| !turn.is_empty()) => "UserPromptSubmit",
        Some("waiting_input") => "RequestUserInput",
        Some("idle") => "Stop",
        Some("stopped") => "SessionEnd",
        Some("failed") => "StopFailure",
        _ => return Ok(false),
    };
    let at = kept.text("updated_at").unwrap_or_default();
    room.managed(session, event, &at, turn.as_deref())
}

fn told(pending: &Value) -> String {
    let text = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().to_owned();
    let of = |question: &Value| {
        let options = question["options"].as_array().filter(|it| !it.is_empty());
        let options = options.map(|options| {
            let option =
                |it: &Value| format!("{} — {}", text(it, "label"), text(it, "description"));
            let options: Vec<_> = options.iter().map(option).collect();
            format!("\nOptions: {}", options.join("; "))
        });
        let (id, question) = (text(question, "id"), text(question, "question"));
        format!("{id}: {question}{}", options.unwrap_or_default())
    };
    let questions = pending["questions"].as_array().into_iter().flatten();
    questions.map(of).collect::<Vec<_>>().join("\n\n")
}

/// Asks the leader what a program asks, once for each question. The member may not have joined.
fn ask_leader(room: &Room<'_, '_>, id: &str, kept: &Kept) -> Result<bool> {
    let questions = kept.0.get("questions").map(JsValue::to_serde);
    let questions = questions.as_ref().and_then(Value::as_array);
    let Some(questions) = questions.filter(|questions| !questions.is_empty()) else {
        return Ok(false);
    };
    let query = "SELECT m.id,m.team_id,m.worktree_name,m.state,m.runtime,p.created_by AS \
                 master_id,p.root_thread_id,p.master_channel_id FROM chat_team_members m JOIN \
                 chat_team_plans p ON p.id=m.team_id JOIN chat_channels c ON \
                 c.id=p.master_channel_id JOIN chat_sessions leader ON leader.id=p.created_by \
                 WHERE m.id=$1 AND m.state<>'closed' AND p.state NOT IN \
                 ('paused','cancelled','completed','prepared') AND c.closed_at IS NULL AND \
                 c.leader_id=p.created_by AND leader.removed_at IS NULL AND \
                 leader.channel_id=p.master_channel_id";
    let member = one(room.sql, query, &[id.into()])?;
    let generation = kept.generation();
    let now = member.as_ref().and_then(Kept::of);
    let (Some(member), Some(now)) = (member, now.filter(|now| now.generation() == generation))
    else {
        return Ok(false);
    };
    let waiting = now.0.get("questions").map(JsValue::to_serde);
    let waiting = waiting.as_ref().and_then(Value::as_array);
    let text = |name: &str| member.text(name).unwrap_or_default();
    let (channel, thread) = (text("master_channel_id"), text("root_thread_id"));
    let mut asked = false;
    for pending in questions {
        let waits = waiting.is_some_and(|all| all.iter().any(|it| it["id"] == pending["id"]));
        let question = pending["id"].as_str().unwrap_or_default();
        let request = format!("fleet-question:{generation}:{question}");
        let author = format!("hub-system:{channel}");
        let query = "SELECT id FROM chat_messages WHERE author_id=$1 AND request_id=$2";
        if !waits || room.has(query, &[author.into(), request.as_str().into()])? {
            continue;
        }
        let author = room.hub_of(channel)?;
        let text = format!(
            "Agent Hub · native question from {} for the leader. Resolve with available context \
             and authorization; if the person must decide, ask them in their language, then answer \
             via memory_team_answer. Never invent permissions.\nplan_id={} member_id={} \
             expected_generation={generation} question_id={question}\n{}",
            text("worktree_name"),
            text("team_id"),
            text("id"),
            told(pending)
        );
        let text = head(&text, 15_800).to_string_lossy();
        let message = new_id();
        let hash = hub_contracts::core::sha256(text.as_bytes());
        room.sql.query(
            "INSERT INTO chat_messages(id,thread_id,author_id,text,request_id,request_hash) \
             VALUES($1,$2,$3,$4,$5,$6)",
            &[
                message.as_str().into(),
                thread.into(),
                author.into(),
                text.into(),
                request.into(),
                hash.into(),
            ],
        )?;
        let delivery = "INSERT INTO chat_deliveries(message_id,recipient_id) VALUES($1,$2)";
        let leader = member.text("master_id");
        room.sql.query(delivery, &[message.into(), leader.into()])?;
        let touch = "UPDATE chat_threads SET updated_at=now(),archived_notice=0 WHERE id=$1";
        room.sql.query(touch, &[thread.into()])?;
        asked = true;
    }
    Ok(asked)
}

/// The same that a delivery asks for: a plan that goes on and that somebody approved, its leader,
/// the channels open and the member in its own folder.
pub(super) fn authorized(
    room: &Room<'_, '_>,
    member: &str,
    session: &str,
    even_closed: bool,
    residents: Option<&dyn Residents>,
) -> Result<()> {
    let query = "SELECT t.approval_source,master.project_id FROM chat_team_members m JOIN \
                 chat_team_plans t ON t.id=m.team_id JOIN chat_channels master ON \
                 master.id=t.master_channel_id JOIN chat_sessions leader ON leader.id=t.created_by \
                 JOIN chat_sessions participant ON participant.id=m.session_id JOIN chat_channels \
                 child ON child.id=m.channel_id WHERE m.id=$1 AND m.session_id=$2 AND \
                 m.state='joined' AND t.state NOT IN ('paused','cancelled','completed','prepared') \
                 AND (t.human_instruction IS NOT NULL OR (t.approval_source=$4 AND \
                 leader.agent_id=$5 AND leader.capability='resident_assistant' AND \
                 master.project_id=t.plan->>'resident_project_id' AND \
                 master.path=t.parent->>'path' AND \
                 master.scope_key='assistant:notifications:'||master.project_id)) AND \
                 master.closed_at IS NULL AND master.leader_id=t.created_by AND \
                 leader.channel_id=master.id AND leader.closed_at IS NULL AND leader.removed_at IS \
                 NULL AND participant.channel_id=child.id AND (participant.closed_at IS NULL OR \
                 $3=1) AND participant.removed_at IS NULL AND child.closed_at IS NULL AND \
                 child.path=m.workspace_path";
    let values = [
        member.into(),
        session.into(),
        even_closed.into(),
        RESIDENT_APPROVAL.into(),
        RESIDENT.into(),
    ];
    let found = one(room.sql, query, &values)?.ok_or_else(|| refused(403, NOT_AUTHORIZED))?;
    if found.text("approval_source") == Some(RESIDENT_APPROVAL) {
        let paused = "Los equipos del asistente están pausados.";
        let residents = residents.ok_or_else(|| refused(409, paused))?;
        let project = found.text("project_id").unwrap_or_default();
        residents.check(room.sql, project, true)?;
    }
    Ok(())
}

/// Why a text did not go to a process.
#[derive(Debug)]
pub enum Unsent {
    Refused(crate::Error),
    Fault(Fault),
}

impl From<crate::Error> for Unsent {
    fn from(error: crate::Error) -> Self {
        Self::Refused(error)
    }
}

impl From<ContractError> for Unsent {
    fn from(error: ContractError) -> Self {
        Self::Refused(error.into())
    }
}

impl From<Fault> for Unsent {
    fn from(fault: Fault) -> Self {
        Self::Fault(fault)
    }
}

#[derive(Default)]
pub(super) struct Course {
    /// Of the process that each member has.
    pub generations: HashMap<String, String>,
    /// Of the one that is about to start.
    pub next: HashMap<String, String>,
    /// Launches from their start to their end, whether or not there is a process yet.
    pub launching: HashSet<String>,
    /// The stop of the whole hub that has the fleet.
    pub stopping: Option<String>,
    lines: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    kiro: HashMap<String, Option<f64>>,
    warned: HashSet<String>,
}

pub struct Parts {
    pub chat: Chat,
    pub admission: Arc<Admission>,
    pub launcher: Launcher,
    pub commands: Commands,
    pub programs: Arc<dyn Programs>,
    pub directory: PathBuf,
    pub timing: Timing,
    pub login: Limits,
    pub listener: Arc<dyn Listener>,
    pub residents: Option<Arc<dyn Residents>>,
}

pub struct Runtime {
    pub(super) chat: Chat,
    pub(super) admission: Arc<Admission>,
    pub(super) commands: Commands,
    pub workspaces: Workspaces,
    pub(super) fleet: Fleet,
    pub login: Login,
    pub(super) residents: Option<Arc<dyn Residents>>,
    course: Mutex<Course>,
    unjoined: OnceLock<Unjoined>,
    kiro: mpsc::UnboundedSender<KiroInfo>,
    /// Taken by whoever hears them, with the first one.
    told: Mutex<Option<mpsc::UnboundedReceiver<KiroInfo>>>,
}

struct Watcher(Weak<Runtime>, Arc<dyn Programs>);

impl Observer for Watcher {
    fn changed(&self, status: Status) -> hub_fleet::Later<'_, Result<(), ()>> {
        Box::pin(async move {
            let runtime = self.0.upgrade().ok_or(())?;
            runtime.changed(status).await.map_err(|_| ())
        })
    }

    fn told_by_kiro(&self, info: KiroInfo) {
        let Some(runtime) = self.0.upgrade() else {
            return;
        };
        let told = runtime.told.lock();
        let told = told.unwrap_or_else(PoisonError::into_inner).take();
        if let Some(mut told) = told {
            let runtime = self.0.clone();
            tokio::spawn(async move {
                while let Some(info) = told.recv().await {
                    let Some(runtime) = runtime.upgrade() else {
                        return;
                    };
                    runtime.used_by_kiro(info).await;
                }
            });
        }
        let _ = runtime.kiro.send(info);
    }

    fn unopened(&self, unopened: Unopened) {
        let Some(runtime) = self.0.upgrade() else {
            return;
        };
        let millis = |time: std::time::Duration| js(time.as_millis() as u64);
        let mut fields = vec![
            ("member_id", js(unopened.id)),
            ("phase", js(unopened.phase)),
            ("phase_ms", millis(unopened.in_phase)),
            ("elapsed_ms", millis(unopened.spent)),
            ("error_code", js(unopened.code.0)),
        ];
        fields.extend(unopened.program.map(|it| ("binary_path", js(it))));
        fields.extend(unopened.version.map(|it| ("binary_version", js(it))));
        runtime.log("codex_startup_failed", &fields);
    }

    fn born(&self, id: u32) -> hub_fleet::Later<'_, Option<String>> {
        Box::pin(async move {
            match self.1.process(id).await {
                Ok(Process::Born(at)) => Some(at),
                _ => None,
            }
        })
    }
}

impl Runtime {
    pub fn new(parts: Parts) -> Arc<Self> {
        let (kiro, told) = mpsc::unbounded_channel();
        let environment = parts.commands.environment.clone();
        let directory = parts.directory;
        Arc::new_cyclic(|own| {
            let watcher = Watcher(own.clone(), parts.programs);
            let launcher = parts.launcher.clone();
            Self {
                fleet: Fleet::new(launcher, Arc::new(watcher), parts.timing),
                login: Login::new(
                    parts.launcher,
                    environment,
                    directory.clone(),
                    parts.login,
                    parts.listener,
                ),
                workspaces: Workspaces {
                    directory,
                    commands: parts.commands.clone(),
                },
                chat: parts.chat,
                admission: parts.admission,
                commands: parts.commands,
                residents: parts.residents,
                course: Mutex::default(),
                unjoined: OnceLock::new(),
                kiro,
                told: Mutex::new(Some(told)),
            }
        })
    }

    /// The first one stays.
    pub fn when_unjoined(&self, then: Unjoined) {
        let _ = self.unjoined.set(then);
    }

    pub(super) fn course(&self) -> MutexGuard<'_, Course> {
        self.course.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn log(&self, event: &str, fields: &[(&str, JsValue)]) {
        self.chat.store.context.log.event("fleet", event, fields);
    }

    pub fn is_enabled(&self) -> bool {
        let switches = &self.chat.store.context.switches;
        switches.enabled(ModuleId::Agents) && switches.collaboration()
    }

    pub(super) fn require_enabled(&self) -> Result<(), ContractError> {
        let message = "La flota de agentes del Hub está desactivada.";
        check(self.is_enabled(), message, 409)
    }

    pub(super) fn require_not_stopping(&self) -> Result<(), ContractError> {
        if self.course().stopping.is_none() {
            return Ok(());
        }
        let message = "La flota se está deteniendo para una parada coordinada del Hub.";
        let mut error = ContractError::coded(503, message, "hub_stopping");
        error.transient = true;
        Err(error)
    }

    /// What is done with a member goes one after another, in the order in which it was asked for.
    fn line(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut course = self.course();
        let lines = &mut course.lines;
        lines.retain(|_, line| Arc::strong_count(line) > 1);
        lines.entry(id.to_owned()).or_default().clone()
    }

    /// Once what is known of the member until now is kept.
    pub(super) async fn settled(&self, id: &str) {
        let line = self.line(id);
        let _turn = line.lock().await;
    }

    /// The process of a member, when it is still the one of what is kept.
    pub(super) fn owned(&self, id: &str, kept: &Kept) -> Option<Status> {
        let status = self.fleet.status(id)?;
        let course = self.course();
        let generation = course.generations.get(id);
        (generation == Some(&kept.generation())).then_some(status)
    }

    /// The processes alive and the launches that have none yet: a stop would lose both.
    pub fn live(&self) -> HashSet<String> {
        let mut live = self.fleet.live_ids();
        live.extend(self.course().launching.iter().cloned());
        live
    }

    async fn changed(&self, status: Status) -> Result<()> {
        let id = status.id.clone();
        let line = self.line(&id);
        let _turn = line.lock().await;
        let generation = {
            let mut course = self.course();
            if status.state == State::Starting {
                let next = course.next.remove(&id);
                let message = "El lanzamiento del Hub no tiene generación válida.";
                let next = next.ok_or_else(|| ContractError::new(409, message))?;
                course.generations.insert(id.clone(), next);
            }
            let message = "El proceso del Hub no tiene generación válida.";
            let generation = course.generations.get(&id).cloned();
            generation.ok_or_else(|| ContractError::new(409, message))?
        };
        let status = Arc::new(status);
        let save = || {
            let (status, generation) = (status.clone(), generation.clone());
            self.chat
                .write(move |room| keep(room, &status, &generation))
        };
        let change = match save().await {
            Err(crate::Error::Store(error)) if error.is_busy() => save().await?,
            change => change?,
        };
        let Some(change) = change else {
            return Ok(());
        };
        self.tell(&id, &generation, &change);
        let kept = change.kept;
        if kept.is("cli", "claude_code") {
            if kept.is("state", "failed") && kept.is("error_cause", "login_required") {
                self.login.required_by(change.stopped).await;
            } else if change.from.as_deref() == Some("busy") && kept.is("state", "idle") {
                self.login.works(Source::Agents).await;
            }
        }
        let is_free = kept.is("state", "idle");
        let joined = change.session.is_some();
        self.tell_chat(&id, change.session, kept).await?;
        // Outside the line: it writes to the process, whose changes come through here.
        if let Some(then) = self.unjoined.get().filter(|_| is_free && !joined) {
            tokio::spawn(then(id, generation));
        }
        Ok(())
    }

    fn tell(&self, id: &str, generation: &str, change: &Change) {
        let own = |more: &[&'static str], names: &'static [&'static str]| {
            let mut fields = vec![("member_id", js(id))];
            fields.extend(more.iter().map(|name| (*name, js("link_failed"))));
            fields.extend(change.kept.fields(names));
            fields
        };
        if change.unlinked {
            self.log("consumption_unavailable", &own(&["reason"], &[]));
        }
        if change.is_other {
            let mut fields = own(&[], &CHANGE);
            fields.push(("generation", js(generation)));
            let from = change.from.as_deref();
            fields.push(("from", from.map_or(JsValue::Null, js)));
            self.log("runtime", &fields);
        }
        if change.is_final {
            let mut fields = own(&[], &FINAL);
            fields.push(("generation", js(generation)));
            fields.extend(change.kept.fields(&["recovery_state"]));
            self.log("generation_final", &fields);
        }
    }

    async fn tell_chat(&self, id: &str, session: Option<String>, kept: Kept) -> Result<()> {
        let id = id.to_owned();
        let told = self.chat.write(move |room| {
            let asked = ask_leader(room, &id, &kept)?;
            let moved = match session {
                Some(session) => tell_session(room, &session, &kept)?,
                None => false,
            };
            Ok(asked || moved)
        });
        if told.await? {
            self.chat.changed();
        }
        Ok(())
    }

    async fn used_by_kiro(&self, info: KiroInfo) {
        let line = self.line(&info.id);
        let _turn = line.lock().await;
        let id = info.id.clone();
        let last = self.course().kiro.get(&id).copied().flatten();
        let used = self.chat.write(move |room| {
            let member = one(room.sql, MEMBER, &[info.id.as_str().into()])?;
            let session = member.as_ref().and_then(|it| it.text("session_id"));
            let Some(session) = session else {
                return Ok(Ok(None));
            };
            let context = KiroSessionContext {
                hub_session_id: session,
                native_session_id: &info.conversation,
                seq: info.seq.try_into().unwrap_or(i64::MAX),
                at: &info.at,
                last_context_pct: last,
            };
            let Some(told) = parse_kiro_session_info(&info.update, &context) else {
                return Ok(Err("format_mismatch"));
            };
            if let Some(event) = told.event {
                let mut event = serde_json::to_value(event).unwrap_or_default();
                let model = Some(info.model.as_str()).filter(|model| !model.is_empty());
                if let Some(event) = event.as_object_mut() {
                    event.insert("model".to_owned(), json!(model));
                }
                let Ok(used) = serde_json::from_value(event) else {
                    return Ok(Err("format_mismatch"));
                };
                consumption::ingest(room.sql, "kiro", &[used], None)?;
            }
            Ok(Ok(told.context_pct))
        });
        let reason = match used.await {
            Ok(Ok(context)) => {
                if context.is_some() {
                    self.course().kiro.insert(id, context);
                }
                return;
            }
            Ok(Err(reason)) => reason.to_owned(),
            Err(crate::Error::Refused(error)) => format!("rejected_{}", error.status),
            Err(_) => "ingest_failed".to_owned(),
        };
        if self.course().warned.insert(id.clone()) {
            let fields = [("member_id", js(id)), ("reason", js(reason))];
            self.log("consumption_unavailable", &fields);
        }
    }

    /// Once a member joined, also when its process had already done its work.
    pub async fn bind(&self, member: &str, session: &str) -> Result<()> {
        let line = self.line(member);
        let _turn = line.lock().await;
        let (id, own) = (member.to_owned(), session.to_owned());
        let kept = self.chat.write(move |room| {
            let found = one(room.sql, MEMBER, &[id.into()])?;
            let found = found.filter(|found| found.text("session_id") == Some(&own));
            let message = "La sesión no corresponde al miembro del equipo.";
            let kept = Kept::of(&found.ok_or_else(|| refused(409, message))?);
            let of_kiro = kept.as_ref().filter(|kept| kept.is("cli", "kiro"));
            if let Some(native) = of_kiro.and_then(|kept| kept.text("native_id")) {
                link_conversation(room, &own, &native)?;
            }
            Ok(kept)
        });
        let kept = kept.await?;
        match kept.filter(|kept| self.owned(member, kept).is_some()) {
            Some(kept) => self.tell_chat(member, Some(session.to_owned()), kept).await,
            None => Ok(()),
        }
    }

    /// The members of a session with the process that is kept of each one.
    async fn members_of(&self, session: &str) -> Result<Vec<(String, Kept)>> {
        let session = session.to_owned();
        let read = self.chat.read(move |room| {
            let query = "SELECT id,runtime FROM chat_team_members WHERE session_id=$1";
            let rows = room.sql.query(query, &[session.into()])?;
            let member = |row: &Row| Some((id_of(row), Kept::of(row)?));
            Ok(rows.iter().filter_map(member).collect())
        });
        read.await
    }

    async fn owned_of(&self, session: &str) -> Result<Option<(String, Status)>> {
        let members = self.members_of(session).await?;
        let owned = |(id, kept): (String, Kept)| {
            let status = self.owned(&id, &kept)?;
            Some((id, status))
        };
        Ok(members.into_iter().find_map(owned))
    }

    /// What a worker did, for the person that looks: never for an agent.
    pub async fn activity(&self, session: &str, after: u64) -> Result<Map<String, Value>> {
        let owned = self.owned_of(session).await?;
        let activity = owned.and_then(|(id, _)| self.fleet.activity(&id, after));
        Ok(activity.unwrap_or_else(|| {
            let absent = json!({
                "supported": false, "reason": "native_transport_unavailable",
                "items": [], "next_cursor": 0
            });
            absent.as_object().cloned().unwrap_or_default()
        }))
    }

    /// What is kept of a member. Without its process, that nobody knows its state.
    pub async fn status(&self, member: &str) -> Result<Option<Kept>> {
        self.settled(member).await;
        let id = member.to_owned();
        let read = self.chat.read(move |room| {
            let found = one(room.sql, MEMBER, &[id.into()])?;
            Ok(found.as_ref().and_then(Kept::of))
        });
        let Some(mut kept) = read.await? else {
            return Ok(None);
        };
        if self.owned(member, &kept).is_none() {
            kept.0.set("state", "unknown");
            kept.0.set("error_code", "fleet_process_not_owned");
        }
        Ok(Some(kept))
    }

    /// An error means that nobody else can deliver it.
    async fn deliver(&self, session: &str, text: &str) -> Result<(), Undelivered> {
        let failed = |_| Undelivered::Failed;
        self.require_not_stopping().map_err(failed)?;
        let owned = self.owned_of(session).await;
        let owned = owned.map_err(|_| Undelivered::Failed)?;
        let (id, _) = owned.ok_or(Undelivered::Failed)?;
        self.require_enabled().map_err(failed)?;
        self.takes(&id)?;
        let (member, own) = (id.clone(), session.to_owned());
        let residents = self.residents.clone();
        let read = self
            .chat
            .read(move |room| authorized(room, &member, &own, false, residents.as_deref()));
        read.await.map_err(|_| Undelivered::Failed)?;
        // Somebody may have taken it while the authorization was read.
        self.takes(&id)?;
        match self.send(&id, text).await {
            Ok(status) if matches!(status.state, State::Busy | State::Idle) => Ok(()),
            Err(Unsent::Fault(Fault("fleet_not_idle"))) => Err(Undelivered::Busy),
            _ => Err(Undelivered::Failed),
        }
    }

    fn takes(&self, id: &str) -> Result<(), Undelivered> {
        match self.fleet.status(id).map(|status| status.state) {
            Some(State::Idle) => Ok(()),
            Some(State::Busy) if self.fleet.takes_mid_turn(id) => Ok(()),
            Some(State::Busy | State::Starting | State::WaitingInput) => Err(Undelivered::Busy),
            _ => Err(Undelivered::Failed),
        }
    }

    pub async fn send(&self, id: &str, text: &str) -> Result<Status, Unsent> {
        self.require_enabled()?;
        self.require_not_stopping()?;
        let fits = (1..=LONGEST_TEXT).contains(&utf16_len(text)) && !text.contains('\0');
        check(fits, "Instrucción inválida.", 400)?;
        let state = self.fleet.status(id).map(|status| status.state);
        if state == Some(State::Busy) && self.fleet.takes_mid_turn(id) {
            return Ok(self.fleet.enqueue(id, text).await?);
        }
        Ok(self.fleet.send(id, text).await?)
    }

    pub async fn answer(&self, id: &str, question: &str, to: &Value) -> Result<Status, Unsent> {
        self.require_enabled()?;
        self.require_not_stopping()?;
        Ok(self.fleet.answer(id, question, to).await?)
    }

    pub async fn interrupt(&self, id: &str) -> Result<Status, Unsent> {
        self.require_enabled()?;
        Ok(self.fleet.interrupt(id).await?)
    }

    pub async fn stop(&self, id: &str) -> Result<Status, Fault> {
        self.fleet.stop(id).await
    }

    /// Without agents there is nothing to have a session for.
    pub async fn suspend(&self) {
        self.login.suspend();
        self.fleet.stop_all().await;
    }

    /// The members that did not leave.
    pub async fn close(&self) -> Vec<String> {
        self.login.suspend();
        self.fleet.close().await
    }
}

impl Workers for Runtime {
    fn wake<'a>(&'a self, session: &'a str, text: &'a str) -> Reply<'a, (), Undelivered> {
        Box::pin(self.deliver(session, text))
    }

    fn is_connected<'a>(&'a self, session: &'a str) -> Reply<'a, bool> {
        Box::pin(async move {
            let readiness = self.readiness(session).await?;
            Ok(readiness != Readiness::Unowned)
        })
    }

    fn readiness<'a>(&'a self, session: &'a str) -> Reply<'a, Readiness> {
        Box::pin(async move {
            let owned = self.owned_of(session).await?;
            Ok(match owned.map(|(id, status)| (id, status.state)) {
                Some((_, State::Idle)) => Readiness::Idle,
                Some((id, State::Busy)) if self.fleet.takes_mid_turn(&id) => Readiness::MidTurn,
                Some((_, State::Busy | State::Starting | State::WaitingInput)) => Readiness::Busy,
                _ => Readiness::Unowned,
            })
        })
    }

    fn output<'a>(&'a self, session: &'a str) -> Reply<'a, Option<Output>> {
        Box::pin(async move {
            let owned = self.owned_of(session).await?;
            let last = owned.and_then(|(id, _)| self.fleet.worked_at(&id));
            Ok(last.map(|(at, turn)| Output { at, turn }))
        })
    }
}
