//! The workers of the hub, by their id.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::sync::{oneshot, watch};
use tokio::time::timeout;
use uuid::Uuid;

use hub_js::path::is_absolute;

use crate::kiro::{Opening, V3_ARGUMENTS, is_v3};
use crate::launch::{Environment, Launcher};
use crate::moment;
use crate::programs::{environment, executable, version};
use crate::session::{Later, Session};
use crate::status::{Cli, Fault, Known, State, Status};

/// Codex may set up the account and the folder before it opens its first conversation.
const CODEX_OPENING: Duration = Duration::from_secs(90);
const REQUEST: Duration = Duration::from_secs(30);
const LONGEST_TEXT: usize = 24_000;

#[derive(Clone, Debug)]
pub struct Timing {
    /// For every answer, instead of the limit of each one.
    pub request: Option<Duration>,
    /// What a process has to leave, each of the two times that it is told.
    pub shutdown: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            request: None,
            shutdown: Duration::from_secs(1),
        }
    }
}

impl Timing {
    pub(crate) fn request(&self) -> Duration {
        self.request.unwrap_or(REQUEST)
    }
}

/// Something that a conversation of Kiro tells of itself during a turn.
#[derive(Clone, Debug)]
pub struct KiroInfo {
    pub id: String,
    pub conversation: String,
    pub model: String,
    pub update: Value,
    pub seq: u64,
    pub at: String,
}

/// Why Codex did not open its conversation.
#[derive(Clone, Debug)]
pub struct Unopened {
    pub id: String,
    pub phase: &'static str,
    pub in_phase: Duration,
    pub spent: Duration,
    pub code: Fault,
    pub program: Option<String>,
    pub version: Option<String>,
}

/// Who keeps what happens to the workers.
pub trait Observer: Send + Sync {
    /// Those of a worker come one after another. An error is only noted in its status.
    fn changed(&self, status: Status) -> Later<'_, Result<(), ()>>;
    fn told_by_kiro(&self, _: KiroInfo) {}
    fn unopened(&self, _: Unopened) {}
    /// When the process `id` was born, as the system tells it.
    fn born(&self, id: u32) -> Later<'_, Option<String>>;
}

pub(crate) struct Shared {
    pub observer: Arc<dyn Observer>,
    pub timing: Timing,
    launcher: Launcher,
}

#[derive(Clone, Debug)]
pub struct Start {
    pub id: String,
    pub cli: Cli,
    pub folder: PathBuf,
    pub model: String,
    pub effort: Option<String>,
    pub prompt: String,
    /// The conversation that goes on, instead of a new one.
    pub resumes: Option<String>,
    /// Only Kiro: it goes on without being told anything.
    pub silent: bool,
    pub environment: Environment,
}

#[derive(Clone)]
pub struct Fleet(Arc<Inner>);

struct Inner {
    shared: Arc<Shared>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    starting: Mutex<HashSet<String>>,
    /// Those of `starting` that have no session yet: whoever ends them waits for it.
    unborn: watch::Sender<HashSet<String>>,
    closing: AtomicBool,
}

fn locked<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// It is starting until this goes, however that ends.
struct Starting(Fleet, String);

impl Drop for Starting {
    fn drop(&mut self) {
        self.0.born(&self.1);
        locked(&self.0.0.starting).remove(&self.1);
    }
}

fn arguments(how: &Start, conversation: Option<&str>, v3: bool) -> Vec<String> {
    let mut words: Vec<&str> = Vec::new();
    let effort = how.effort.as_deref().map(|effort| ["--effort", effort]);
    let effort = effort.iter().flatten();
    match how.cli {
        Cli::Claude => {
            words.extend([
                "--print",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--include-partial-messages",
                "--verbose",
                "--dangerously-skip-permissions",
                "--permission-prompt-tool=stdio",
                "--model",
                &how.model,
            ]);
            words.extend(effort);
            let which = match how.resumes {
                Some(_) => "--resume",
                None => "--session-id",
            };
            words.extend([which, conversation.unwrap_or_default()]);
        }
        Cli::Kiro if v3 => words.extend(V3_ARGUMENTS),
        Cli::Kiro => {
            words.extend(["acp", "--model", &how.model]);
            words.extend(effort);
            words.push("--trust-all-tools");
        }
        Cli::Codex => words.extend(["app-server", "--listen", "stdio://"]),
    }
    words.into_iter().map(str::to_owned).collect()
}

impl Fleet {
    pub fn new(launcher: Launcher, observer: Arc<dyn Observer>, timing: Timing) -> Self {
        Self(Arc::new(Inner {
            shared: Arc::new(Shared {
                observer,
                timing,
                launcher,
            }),
            sessions: Mutex::default(),
            starting: Mutex::default(),
            unborn: watch::Sender::default(),
            closing: AtomicBool::new(false),
        }))
    }

    fn session(&self, id: &str) -> Option<Arc<Session>> {
        locked(&self.0.sessions).get(id).cloned()
    }

    fn born(&self, id: &str) {
        self.0.unborn.send_if_modified(|unborn| unborn.remove(id));
    }

    /// Once those that are starting have a session, or are not going to.
    async fn settled(&self, which: impl Fn(&str) -> bool) {
        let mut unborn = self.0.unborn.subscribe();
        let mut waited = unborn.borrow().clone();
        waited.retain(|id| which(id));
        // The sender is in `self`.
        let _ = unborn.wait_for(|unborn| unborn.is_disjoint(&waited)).await;
    }

    fn sessions(&self) -> Vec<Arc<Session>> {
        locked(&self.0.sessions).values().cloned().collect()
    }

    /// One that is still there and in good shape.
    fn live(&self, id: &str) -> Result<Arc<Session>, Fault> {
        let session = self.session(id);
        let session = session.filter(|session| session.lock().is_live());
        session.ok_or(Fault("fleet_process_unavailable"))
    }

    /// Those that run, and those that are starting.
    pub fn live_ids(&self) -> HashSet<String> {
        let mut ids = locked(&self.0.starting).clone();
        let sessions = locked(&self.0.sessions);
        let live = sessions
            .iter()
            .filter(|(_, session)| session.lock().is_live());
        ids.extend(live.map(|(id, _)| id.clone()));
        ids
    }

    pub fn status(&self, id: &str) -> Option<Status> {
        self.session(id).map(|session| session.status())
    }

    pub fn ids(&self) -> Vec<String> {
        locked(&self.0.sessions).keys().cloned().collect()
    }

    /// When something came from it in the turn that it is in, and which one that is.
    pub fn worked_at(&self, id: &str) -> Option<(String, String)> {
        let session = self.session(id)?;
        let live = session.lock();
        let at = live.record.worked_at?;
        let turn = live.current_turn()?.to_owned();
        (live.status.state == State::Busy).then(|| (moment::iso(at), turn))
    }

    /// Only for the person who looks at it.
    pub fn activity(&self, id: &str, after: u64) -> Option<Map<String, Value>> {
        let session = self.session(id)?;
        let mut live = session.lock();
        let state = live.status.state.as_str();
        let activity = live.record.read(after);
        let mut told = Map::new();
        told.insert("supported".into(), true.into());
        told.insert("generation".into(), activity.generation.into());
        told.insert("state".into(), state.into());
        told.insert("items".into(), json!(activity.items));
        told.insert("next_cursor".into(), activity.next_cursor.into());
        told.insert("truncated".into(), activity.truncated.into());
        Some(told)
    }

    /// Whether the end of its process was seen. Of one from before the hub nobody saw it.
    pub fn is_gone(&self, id: &str) -> bool {
        self.session(id).is_some_and(|session| {
            let live = session.lock();
            live.exited && live.status.state.ended()
        })
    }

    /// Whether it takes a text during its turn.
    pub fn takes_mid_turn(&self, id: &str) -> bool {
        self.live(id)
            .is_ok_and(|session| session.lock().status.cli == Cli::Codex)
    }

    /// Starts it and gives it its first message. A failure from there on is in its status.
    pub async fn start(&self, how: Start) -> Result<Status, Fault> {
        if !locked(&self.0.starting).insert(how.id.clone()) {
            return Err(Fault("fleet_already_running"));
        }
        // Before it looks whether the fleet closes, which looks at these once it does.
        self.0.unborn.send_modify(|unborn| {
            unborn.insert(how.id.clone());
        });
        let starting = Starting(self.clone(), how.id.clone());
        // Whoever asked may leave: the program is there anyway.
        let begun = tokio::spawn(async move {
            let begun = starting.0.begin(&how).await;
            drop(starting);
            begun
        });
        begun.await.unwrap_or(Err(Fault("fleet_start_failed")))
    }

    async fn begin(&self, how: &Start) -> Result<Status, Fault> {
        let closed = || match self.0.closing.load(Ordering::SeqCst) {
            true => Err(Fault("fleet_manager_closed")),
            false => Ok(()),
        };
        closed()?;
        if how.id.is_empty() || how.model.is_empty() || !is_absolute(&how.folder) {
            return Err(Fault("fleet_invalid_start"));
        }
        if let Some(previous) = self.session(&how.id) {
            if !previous.lock().status.state.ended() {
                return Err(Fault("fleet_already_running"));
            }
            previous.ended().await;
            previous.kept().await;
            if !previous.lock().exited {
                return Err(Fault("fleet_previous_process_unconfirmed"));
            }
            closed()?;
        }
        if how.silent && (how.resumes.is_none() || how.cli != Cli::Kiro) {
            return Err(Fault("fleet_resume_only_unsupported"));
        }
        let given = || (how.cli == Cli::Claude).then(|| Uuid::new_v4().to_string());
        let conversation = how.resumes.clone().or_else(given);
        // A conversation that began with the engine before this one only goes on there.
        let v3 = how.cli == Cli::Kiro && how.resumes.as_deref().is_none_or(is_v3);
        let mut inherited = environment(how.environment.clone());
        if how.cli == Cli::Kiro {
            inherited.insert("AGENTHUB_FLEET_SESSION".into(), "1".into());
        }
        let program = how.cli.program();
        let words = arguments(how, conversation.as_deref(), v3);
        // To tell which one it was. The system finds it again, by its name.
        let found = executable(program, &inherited);
        let launcher = &self.0.shared.launcher;
        let launched = launcher.launch(program, &words, &how.folder, &inherited);
        let launched = launched.ok();
        let status = Status {
            id: how.id.clone(),
            cli: how.cli,
            cwd: how.folder.to_string_lossy().into_owned(),
            model: how.model.clone(),
            state: State::Starting,
            started_at: moment::now(),
            known: Known {
                binary_path: found
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                native_id: how.resumes.clone(),
                effort: how.effort.clone(),
                pid: launched.as_ref().and_then(|launched| launched.id),
                ..Known::default()
            },
        };
        let (id, began) = (status.known.pid, launched.is_some());
        let session = Session::begin(self.0.shared.clone(), status, &how.prompt, launched);
        if let Some(previous) = locked(&self.0.sessions).insert(how.id.clone(), session.clone()) {
            previous.lock().replaced = true;
        }
        self.born(&how.id);
        session.act(|live| {
            live.own.conversation = conversation;
            live.own.trusts = v3;
            live.publish(State::Starting, None, None);
        });
        if !began {
            session.never_began().await;
            return Ok(session.status());
        }
        if let Some(id) = id {
            // The next status has it.
            let session = session.clone();
            tokio::spawn(async move {
                let born = session.shared.observer.born(id).await;
                session.lock().status.known.process_started = born;
            });
        }
        let opened = match how.cli {
            Cli::Claude => open_claude(&session, &how.prompt).await,
            Cli::Codex => open_codex(&session, how, found.as_deref(), &inherited).await,
            Cli::Kiro => {
                let opening = Opening {
                    prompt: &how.prompt,
                    effort: how.effort.as_deref(),
                    resumes: how.resumes.as_deref(),
                    silent: how.silent,
                };
                session.open_kiro(opening).await
            }
        };
        if let Err(code) = opened {
            session.act(|live| {
                live.own.offered = None;
                if code.0 == "fleet_resume_unsupported" {
                    live.status.known.recovery_state = Some("resume_unsupported");
                } else if how.silent {
                    live.status.known.recovery_state = Some("load_failed");
                }
                live.fail(code, None);
            });
        }
        if session.lock().is_ending() {
            session.ended().await;
        }
        session.kept().await;
        Ok(session.status())
    }

    /// Adds a text to the turn that it is in. When it is not sure that it arrived, it is not sent
    /// again: `fleet_steer_rejected` is the only one that can be.
    pub async fn enqueue(&self, id: &str, text: &str) -> Result<Status, Fault> {
        let session = self.live(id)?;
        let limit = self.0.shared.timing.request();
        let (turn, params) = {
            let live = session.lock();
            if live.status.cli != Cli::Codex {
                return Err(Fault("fleet_mid_turn_unsupported"));
            }
            let turn = live.current_turn().map(str::to_owned);
            let turn = turn.filter(|_| live.status.state == State::Busy && !live.submitting);
            let turn = turn.ok_or(Fault("fleet_not_busy"))?;
            let units = text.encode_utf16().count();
            if units == 0 || units > LONGEST_TEXT || text.contains('\0') {
                return Err(Fault("fleet_invalid_input"));
            }
            let params = json!({
                "threadId": live.status.known.native_id,
                "expectedTurnId": turn,
                "clientUserMessageId": Uuid::new_v4().to_string(),
                "input": [{ "type": "text", "text": text }],
            });
            (turn, params)
        };
        let taken = session.ask("turn/steer", &params, limit).await;
        let taken = taken.map_err(|code| match code.0 {
            "fleet_rpc_error" => Fault("fleet_steer_rejected"),
            _ => Fault("fleet_steer_unconfirmed"),
        })?;
        session.act(|live| {
            live.says(text);
            if taken["turnId"] != turn.as_str() {
                return Err(Fault("fleet_steer_unconfirmed"));
            }
            if live.is_live()
                && live.status.state == State::Busy
                && live.current_turn() == Some(turn.as_str())
            {
                live.publish(State::Busy, None, None);
            }
            Ok(())
        })?;
        session.kept().await;
        Ok(session.status())
    }

    /// Begins another turn of one that is free.
    pub async fn send(&self, id: &str, text: &str) -> Result<Status, Fault> {
        let busy = Fault("fleet_not_idle");
        let session = self.live(id).map_err(|_| busy)?;
        let begun = {
            let session = &session;
            let begun = session.act(|live| {
                if !live.is_live() || live.status.state != State::Idle || live.submitting {
                    return Err(busy);
                }
                Ok(match live.status.cli {
                    // Nobody else begins one meanwhile.
                    Cli::Codex => {
                        live.submitting = true;
                        None
                    }
                    Cli::Kiro => Some(live.tell_kiro(text)),
                    Cli::Claude => Some(live.tell_claude(text).map(|()| {
                        live.publish(State::Busy, None, None);
                    })),
                })
            })?;
            match begun {
                Some(begun) => begun,
                None => {
                    let limit = self.0.shared.timing.request();
                    session.submit(text, limit).await
                }
            }
        };
        if begun.is_err() {
            session.act(|live| live.fail(Fault("fleet_send_failed"), None));
        }
        session.kept().await;
        Ok(session.status())
    }

    pub async fn answer(&self, id: &str, question: &str, answers: &Value) -> Result<Status, Fault> {
        let session = self.live(id)?;
        let delivered = session.act(|live| live.answer(question, answers))?;
        let delivered = delivered.await.unwrap_or(false);
        session.act(|live| live.answered(question, delivered));
        if !delivered {
            return Err(Fault("fleet_answer_unconfirmed"));
        }
        session.kept().await;
        Ok(session.status())
    }

    /// Asks it to leave its turn. Only what it says afterwards tells that it is free.
    pub async fn interrupt(&self, id: &str) -> Result<Status, Fault> {
        let session = self.live(id)?;
        let limit = self.0.shared.timing.request();
        let (cli, params) = {
            let live = session.lock();
            // One that asks the person something is also in a turn.
            if !matches!(live.status.state, State::Busy | State::WaitingInput) {
                return Err(Fault("fleet_not_busy"));
            }
            let native = live.status.known.native_id.clone();
            let params = json!({ "threadId": native, "turnId": live.current_turn() });
            (live.status.cli, params)
        };
        let asked = match cli {
            Cli::Codex if params["turnId"].is_null() => Err(Fault("fleet_missing_turn_id")),
            Cli::Codex => session
                .ask("turn/interrupt", &params, limit)
                .await
                .map(|_| ()),
            Cli::Kiro => session.act(|live| {
                live.write(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": params["threadId"] },
                }))
            }),
            Cli::Claude => session.act(|live| {
                live.write(&json!({
                    "type": "control_request",
                    "request_id": Uuid::new_v4().to_string(),
                    "request": { "subtype": "interrupt" },
                }))
            }),
        };
        if asked.is_err() {
            session.act(|live| live.fail(Fault("fleet_interrupt_failed"), None));
        }
        session.kept().await;
        Ok(session.status())
    }

    pub async fn stop(&self, id: &str) -> Result<Status, Fault> {
        self.settled(|unborn| unborn == id).await;
        let session = self.session(id).ok_or(Fault("fleet_unknown_id"))?;
        Ok(session.stop().await)
    }

    /// Tells again to leave, and makes it, one that did not.
    pub async fn stop_again(&self, id: &str) -> Result<Status, Fault> {
        self.settled(|unborn| unborn == id).await;
        let session = self.session(id).ok_or(Fault("fleet_unknown_id"))?;
        Ok(session.stop_again().await)
    }

    pub async fn stop_all(&self) -> Vec<Status> {
        self.settled(|_| true).await;
        let stops = self.sessions().into_iter();
        let stops = stops.map(|session| tokio::spawn(async move { session.stop().await }));
        let mut stopped = Vec::new();
        for stop in stops.collect::<Vec<_>>() {
            stopped.extend(stop.await.ok());
        }
        stopped
    }

    /// No other starts. Gives those whose end nobody saw.
    pub async fn close(&self) -> Vec<String> {
        self.0.closing.store(true, Ordering::SeqCst);
        let stopped = self.stop_all().await.into_iter();
        let left = |status: &Status| match status.state {
            State::Stopped => false,
            State::Failed => !self.is_gone(&status.id),
            _ => true,
        };
        stopped.filter(left).map(|status| status.id).collect()
    }
}

async fn open_claude(session: &Arc<Session>, prompt: &str) -> Result<(), Fault> {
    let (ready, told) = oneshot::channel();
    session.act(|live| {
        live.ready = Some(ready);
        live.tell_claude(prompt)
    })?;
    let told = timeout(session.shared.timing.request(), told).await;
    session.lock().ready = None;
    match told {
        Ok(told) => told.unwrap_or(Err(Fault("fleet_process_exited"))),
        Err(_) => Err(Fault("fleet_protocol_timeout")),
    }
}

async fn open_codex(
    session: &Arc<Session>,
    how: &Start,
    program: Option<&Path>,
    inherited: &Environment,
) -> Result<(), Fault> {
    let began = Instant::now();
    let limit = session.shared.timing.request.unwrap_or(CODEX_OPENING);
    let mut phase = ("initialize", began);
    let opened = async {
        session.lock().phase(phase.0);
        let params = json!({
            "clientInfo": { "name": "agent-hub-fleet", "version": "1" },
            "capabilities": { "experimentalApi": false },
        });
        session.ask(phase.0, &params, limit).await?;
        session.act(|live| live.write(&json!({ "method": "initialized" })))?;
        let mut params = json!({
            "cwd": how.folder.to_string_lossy(),
            "model": how.model,
            "approvalPolicy": "never",
            "sandbox": "danger-full-access",
        });
        phase.0 = "thread/start";
        if let Some(conversation) = &how.resumes {
            phase.0 = "thread/resume";
            params["threadId"] = json!(conversation);
        }
        phase.1 = Instant::now();
        session.lock().phase(phase.0);
        let rest = limit.saturating_sub(began.elapsed());
        let opened = session.ask(phase.0, &params, rest).await?;
        let native = opened["thread"]["id"].as_str().filter(|id| !id.is_empty());
        let same = |native: &&str| {
            how.resumes
                .as_deref()
                .is_none_or(|resumed| resumed == *native)
        };
        let native = native.filter(same).ok_or(Fault("fleet_session_mismatch"))?;
        session.lock().status.known.native_id = Some(native.to_owned());
        Ok(())
    };
    if let Err(code) = opened.await {
        let (in_phase, spent) = (phase.1.elapsed(), began.elapsed());
        let version = match program {
            Some(program) => version(program, inherited).await,
            None => None,
        };
        session.lock().status.known.binary_version = version.clone();
        session.shared.observer.unopened(Unopened {
            id: how.id.clone(),
            phase: phase.0,
            in_phase,
            spent,
            code,
            program: program.map(|program| program.to_string_lossy().into_owned()),
            version,
        });
        return Err(code);
    }
    let limit = session.shared.timing.request();
    session.submit(&how.prompt, limit).await
}

/// The variables of this process, for `Start::environment`.
pub fn own_environment() -> impl Iterator<Item = (OsString, OsString)> {
    std::env::vars_os()
}
