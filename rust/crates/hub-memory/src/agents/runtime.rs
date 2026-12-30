//! Looks after the sessions every few seconds and after each change: which ones are alive, who has
//! to be told what, and what was left without an answer. No model takes part in it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse_date};
use hub_store::Row;
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinHandle, JoinSet};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};

use super::access::iso;
use super::chat::{Allowed, Chat};
use super::deliveries::{Moment, Taken, wakes};
use super::guidance;
use super::notices::Lost;
use super::room::{Room, id_of, named, open};
use super::{archive, reading};
use crate::cancel::{Cancel, CancelHandle};
use crate::data::{Data, js, object};
use crate::error::Result;
use crate::module::Reply;
use crate::sql::{flag, one, text};

const EVERY: Duration = Duration::from_secs(5);
/// A question about a process or another hub that takes longer waits for the next round.
const PROBE: Duration = Duration::from_secs(5);
const SLOW: Duration = Duration::from_secs(10);
/// A round that takes longer no longer holds back the next one.
const STUCK: Duration = Duration::from_secs(60);
/// The supervisor kills the hub a few seconds after it asks it to stop.
const FAREWELL: Duration = Duration::from_secs(2);
/// The hook asks again after it.
const LONGEST_WAIT: Duration = Duration::from_secs(25);

const SILENT_TURN_MS: i64 = 60_000;
const NO_ANSWER_MS: i64 = 5 * 60_000;
const NOT_RECEIVED_MS: i64 = 10 * 60_000;
const LOST_AFTER_MS: i64 = 60_000;
const OUTPUT_EVERY_MS: i64 = 30_000;

/// Why a text did not reach a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Undelivered {
    /// It takes no input just now.
    Busy,
    /// It may have arrived.
    Uncertain,
    Failed,
}

/// Whether a process is the one that somebody saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Process {
    /// Alive, and born at this instant as the system tells it.
    Born(String),
    Gone,
    /// The system did not say.
    Unknown,
}

/// The programs of this computer that the hub did not start.
pub trait Programs: Send + Sync {
    /// Leaves a text in the queue of a conversation of Codex.
    fn queue<'a>(&'a self, conversation: &'a str, text: &'a str) -> Reply<'a, (), Undelivered>;
    fn process(&self, id: u32) -> Reply<'_, Process>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    Idle,
    /// Takes input during its turn.
    MidTurn,
    Busy,
    /// The hub does not have its process.
    Unowned,
}

/// The last thing that a worker wrote, and in which turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub at: String,
    pub turn: String,
}

/// The agents that the hub itself started.
pub trait Workers: Send + Sync {
    fn wake<'a>(&'a self, session: &'a str, text: &'a str) -> Reply<'a, (), Undelivered>;
    fn is_connected<'a>(&'a self, session: &'a str) -> Reply<'a, bool>;
    fn readiness<'a>(&'a self, session: &'a str) -> Reply<'a, Readiness>;
    fn output<'a>(&'a self, session: &'a str) -> Reply<'a, Option<Output>>;
}

/// The channels shared with other hubs.
pub trait Neighbours: Send + Sync {
    fn sweep(&self) -> Reply<'_, ()>;
}

/// Who the chat reaches besides the database.
#[derive(Clone)]
pub struct Reach {
    pub programs: Arc<dyn Programs>,
    pub workers: Option<Arc<dyn Workers>>,
    pub neighbours: Option<Arc<dyn Neighbours>>,
    /// Whether an agent may use the chat.
    pub allowed: Allowed,
}

fn locked<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

type Fields = Vec<(&'static str, JsValue)>;

/// The questions that are still without an answer. One that never gets it is not asked twice.
struct Probes<T>(Arc<Mutex<HashMap<String, watch::Receiver<Option<T>>>>>);

impl<T> Default for Probes<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

/// How a question ended without an answer.
enum Silence {
    Late,
    Failed,
}

impl<T: Clone + Send + Sync + 'static> Probes<T> {
    async fn ask<E>(
        &self,
        key: &str,
        question: impl Future<Output = Result<T, E>> + Send + 'static,
    ) -> Result<T, Silence> {
        let mut answer = {
            let mut pending = locked(&self.0);
            match pending.get(key) {
                Some(answer) => answer.clone(),
                None => {
                    let (sender, receiver) = watch::channel(None);
                    pending.insert(key.to_owned(), receiver.clone());
                    let forget = Forget(self.0.clone(), key.to_owned());
                    tokio::spawn(async move {
                        let _forget = forget;
                        if let Ok(answer) = question.await {
                            sender.send_replace(Some(answer));
                        }
                    });
                    receiver
                }
            }
        };
        let answered = async {
            let answer = answer.wait_for(Option::is_some).await;
            answer.ok().and_then(|answer| answer.clone())
        };
        match timeout(PROBE, answered).await {
            Ok(Some(answer)) => Ok(answer),
            Ok(None) => Err(Silence::Failed),
            Err(_) => Err(Silence::Late),
        }
    }
}

type Pending<T> = Arc<Mutex<HashMap<String, watch::Receiver<Option<T>>>>>;

struct Forget<T>(Pending<T>, String);

impl<T> Drop for Forget<T> {
    fn drop(&mut self) {
        locked(&self.0).remove(&self.1);
    }
}

/// Where a round is, for the log.
struct Progress {
    step: &'static str,
    since: Instant,
    slowest: (&'static str, Duration),
}

struct Round {
    began: Instant,
    progress: Mutex<Progress>,
}

impl Round {
    fn begin() -> Self {
        let now = Instant::now();
        Self {
            began: now,
            progress: Mutex::new(Progress {
                step: "read_access",
                since: now,
                slowest: ("idle", Duration::ZERO),
            }),
        }
    }

    fn step(&self, step: &'static str) {
        let mut progress = locked(&self.progress);
        let spent = progress.since.elapsed();
        if spent > progress.slowest.1 {
            progress.slowest = (progress.step, spent);
        }
        (progress.step, progress.since) = (step, Instant::now());
    }

    fn at(&self) -> &'static str {
        locked(&self.progress).step
    }
}

struct Hold {
    since: Instant,
    told: bool,
}

/// Nobody else tells anything to this session meanwhile, not even a later round.
struct Holding<'a>(&'a Mutex<HashMap<String, Hold>>, &'a str);

impl Drop for Holding<'_> {
    fn drop(&mut self) {
        locked(self.0).remove(self.1);
    }
}

/// A hook that waits for something to tell its program.
struct Watcher {
    began: String,
    replaced: CancelHandle,
}

struct Shared {
    chat: Chat,
    reach: Reach,
    stop: Cancel,
    connected: Probes<bool>,
    processes: Probes<Process>,
    readiness: Probes<Readiness>,
    outputs: Probes<Option<Output>>,
    sweeps: Probes<()>,
    holds: Mutex<HashMap<String, Hold>>,
    /// The last output kept of each worker, and when.
    outputs_kept: Mutex<HashMap<String, (String, i64)>>,
    archived_at: Mutex<i64>,
    /// Up to where the notices and the incidents are in the log.
    logged: Mutex<[(String, String); 2]>,
    watchers: Mutex<HashMap<String, Watcher>>,
}

pub struct Runtime {
    shared: Arc<Shared>,
    stop: CancelHandle,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Runtime {
    pub fn new(chat: Chat, reach: Reach) -> Self {
        let (stop, stopped) = Cancel::pair();
        let now = chat.store.context.clock.now_ms();
        let from_now = || (iso(now), String::new());
        let shared = Arc::new(Shared {
            chat,
            reach,
            stop: stopped,
            connected: Probes::default(),
            processes: Probes::default(),
            readiness: Probes::default(),
            outputs: Probes::default(),
            sweeps: Probes::default(),
            holds: Mutex::default(),
            outputs_kept: Mutex::default(),
            archived_at: Mutex::new(now),
            logged: Mutex::new([from_now(), from_now()]),
            watchers: Mutex::default(),
        });
        Self {
            shared,
            stop,
            task: Mutex::default(),
        }
    }

    pub fn start(&self) {
        let mut task = locked(&self.task);
        if task.is_none() && !self.shared.stop.is_cancelled() {
            *task = Some(tokio::spawn(run(self.shared.clone())));
        }
    }

    /// One round, without waiting for its time.
    pub async fn round(&self) -> Result<()> {
        self.shared.round(&Round::begin()).await
    }

    pub async fn close(&self) {
        self.stop.cancel();
        let task = locked(&self.task).take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// For the hook of a program that the hub cannot wake: what there is to tell, or nothing after
    /// a while. A later hook of the same session replaces this one.
    pub async fn wait(
        &self,
        session: &str,
        began: Option<&str>,
        client: &Cancel,
    ) -> Result<JsValue> {
        let shared = &self.shared;
        let now = shared.chat.store.context.clock.now_ms();
        let began = began.map_or_else(|| iso(now), str::to_owned);
        let (replaced, cancelled) = Cancel::pair();
        {
            let mut watchers = locked(&shared.watchers);
            let previous = watchers.get(session);
            if previous.is_some_and(|previous| previous.began > began) {
                return Ok(closed());
            }
            if let Some(previous) = previous {
                previous.replaced.cancel();
            }
            let watcher = Watcher {
                began: began.clone(),
                replaced,
            };
            watchers.insert(session.to_owned(), watcher);
        }
        let ends = async {
            tokio::select! {
                () = cancelled.cancelled() => (),
                () = client.cancelled() => (),
                () = shared.stop.cancelled() => (),
                () = sleep(LONGEST_WAIT) => (),
            }
        };
        if let Some(told) = shared.something_to_tell(session, ends).await? {
            return Ok(told);
        }
        let mut nothing = Data::default();
        nothing.set("messages", Vec::<String>::new());
        let watchers = locked(&shared.watchers);
        let last = watchers.get(session).map(|last| last.began.as_str());
        if last != Some(began.as_str()) {
            nothing.set("closed", true);
        }
        Ok(nothing.into_value())
    }
}

fn closed() -> JsValue {
    object([
        ("closed", js(true)),
        ("messages", JsValue::Array(Vec::new())),
    ])
}

/// One round after another. What changes during one waits for the next.
async fn run(shared: Arc<Shared>) {
    let mut changes = shared.chat.changes();
    let mut clock = interval(EVERY);
    clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut rounds = JoinSet::new();
    let mut current: Option<(Arc<Round>, AbortHandle)> = None;
    loop {
        tokio::select! {
            () = shared.stop.cancelled() => break,
            _ = clock.tick() => (),
            changed = changes.changed() => if changed.is_err() { break },
        }
        while rounds.try_join_next().is_some() {}
        if let Some((round, task)) = &current
            && !task.is_finished()
        {
            if round.began.elapsed() < STUCK {
                continue;
            }
            shared.report("tick_stuck", round.at(), round.began.elapsed(), vec![]);
        }
        let round = Arc::new(Round::begin());
        let task = rounds.spawn(whole_round(shared.clone(), round.clone()));
        current = Some((round, task));
    }
    let ended = async { while rounds.join_next().await.is_some() {} };
    let _ = timeout(FAREWELL, ended).await;
}

async fn whole_round(shared: Arc<Shared>, round: Arc<Round>) {
    if shared.round(&round).await.is_err() {
        shared.report("tick_failed", round.at(), round.began.elapsed(), vec![]);
    }
    let spent = round.began.elapsed();
    if spent >= SLOW {
        let slowest = locked(&round.progress).slowest.0;
        shared.report("tick_slow", slowest, spent, vec![]);
    }
}

/// The boot and the ticks of Linux, which can be compared. What an older version kept cannot.
fn is_stable(born: &str) -> bool {
    born.starts_with("linux:")
}

impl Shared {
    /// Ids, steps and times: never the text of a message.
    fn report(&self, event: &str, step: &str, spent: Duration, more: Fields) {
        let spent = i64::try_from(spent.as_millis()).unwrap_or(i64::MAX);
        let mut fields = vec![("step", js(step)), ("duration_ms", js(spent))];
        fields.extend(more);
        self.chat.store.context.log.event("chat", event, &fields);
    }

    fn collaborates(&self) -> bool {
        let switches = &self.chat.store.context.switches;
        switches.enabled(ModuleId::Agents) && switches.collaboration()
    }

    fn may(&self, session: &Row) -> bool {
        self.collaborates() && (self.reach.allowed)(&text(session, "agent_id"))
    }

    /// `None` when it was not answered: that session waits for the next round.
    async fn ask<T: Clone + Send + Sync + 'static, E>(
        &self,
        probes: &Probes<T>,
        (kind, step): (&str, &str),
        session: Option<&str>,
        question: impl Future<Output = Result<T, E>> + Send + 'static,
    ) -> Option<T> {
        let began = Instant::now();
        let key = format!("{kind}:{}", session.unwrap_or_default());
        let silence = match probes.ask(&key, question).await {
            Ok(answer) => return Some(answer),
            Err(silence) => silence,
        };
        let event = match silence {
            Silence::Late => "probe_timeout",
            Silence::Failed => "probe_failed",
        };
        let whose = session.map(|session| ("session_id", js(session)));
        self.report(event, step, began.elapsed(), whose.into_iter().collect());
        None
    }

    async fn round(&self, round: &Round) -> Result<()> {
        if !self.collaborates() {
            return Ok(());
        }
        // Before anything else: a session that goes silent and comes back must not find again what
        // it was lent, whatever happens with the rest of the round.
        let _ = self.end_permissions().await;
        round.step("fleet_lease");
        self.look_at_workers().await?;
        round.step("pid_check");
        self.look_at_processes().await?;
        // Now that those alive are known to be.
        round.step("archive");
        let _ = self.archive().await;
        round.step("turn_alerts");
        self.chat.write(silent_turns).await?;
        round.step("response_alerts");
        self.chat.write(without_answer).await?;
        round.step("liveness");
        self.look_for_lost().await?;
        round.step("interhub");
        if let Some(neighbours) = self.reach.neighbours.clone() {
            let sweep = async move { neighbours.sweep().await };
            self.ask(&self.sweeps, ("interhub", "interhub_sweep"), None, sweep)
                .await;
        }
        round.step("read_access");
        self.end_permissions().await?;
        round.step("deliveries");
        self.deliver().await?;
        round.step("bootstrap");
        self.onboard().await?;
        // Last, so that what could still arrive in this round leaves no notice.
        round.step("stalled_deliveries");
        self.chat.write(not_received).await?;
        round.step("history");
        self.log_history().await?;
        round.step("idle");
        Ok(())
    }

    async fn end_permissions(&self) -> Result<()> {
        let sweep = |room: &Room<'_, '_>| reading::sweep(room.sql, room.now);
        if self.chat.write(sweep).await? != (0, 0) {
            self.chat.changed();
        }
        Ok(())
    }

    /// The first time one interval after the start: whoever is alive has to say so before.
    async fn archive(&self) -> Result<()> {
        let now = self.chat.store.context.clock.now_ms();
        let every = self.chat.timing.sweep_ms;
        let due = {
            let mut last = locked(&self.archived_at);
            let due = now.saturating_sub(*last) >= every;
            if due {
                *last = now;
            }
            due
        };
        let sweep = move |room: &Room<'_, '_>| archive::sweep(room.sql, room.timing, due, room.now);
        let swept = self.chat.write(sweep).await?;
        let moved = [
            &swept.archived,
            &swept.unarchived,
            &swept.proposals_cancelled,
        ];
        if moved.iter().any(|moved| !moved.is_empty()) {
            self.chat.changed();
        }
        Ok(())
    }

    async fn look_at_workers(&self) -> Result<()> {
        let Some(workers) = &self.reach.workers else {
            return Ok(());
        };
        let query = "SELECT id FROM chat_sessions WHERE capability='hub_fleet' AND closed_at IS \
                     NULL";
        let sessions = self.chat.read(|room| Ok(room.sql.query(query, &[])?));
        for session in sessions.await? {
            let session = id_of(&session);
            let (id, asked) = (session.clone(), workers.clone());
            let connected = async move { asked.is_connected(&id).await };
            let step = ("connected", "fleet_connected");
            let connected = self.ask(&self.connected, step, Some(&session), connected);
            if connected.await != Some(true) {
                continue;
            }
            let id = session.clone();
            self.chat.write(move |room| room.is_alive(&id)).await?;
            self.keep_output(workers, session).await?;
        }
        Ok(())
    }

    /// At most twice a minute for each worker.
    async fn keep_output(&self, workers: &Arc<dyn Workers>, session: String) -> Result<()> {
        let (id, asked) = (session.clone(), workers.clone());
        let output = async move { asked.output(&id).await };
        let step = ("activity", "fleet_activity");
        let output = self.ask(&self.outputs, step, Some(&session), output).await;
        let Some(output) = output.flatten() else {
            return Ok(());
        };
        let now = self.chat.store.context.clock.now_ms();
        let known = locked(&self.outputs_kept).get(&session).cloned();
        let recent = |(at, kept): (String, i64)| {
            at == output.at || now.saturating_sub(kept) < OUTPUT_EVERY_MS
        };
        if known.is_some_and(recent) {
            return Ok(());
        }
        let (id, at) = (session.clone(), output.at.clone());
        let wrote = move |room: &Room<'_, '_>| room.wrote(&id, &output.at, &output.turn);
        if self.chat.write(wrote).await? {
            locked(&self.outputs_kept).insert(session, (at, now));
        }
        Ok(())
    }

    /// The instant of birth tells a process from a later one with the same number.
    async fn look_at_processes(&self) -> Result<()> {
        let query = "SELECT s.id,s.process_id,s.process_started FROM chat_sessions s JOIN \
                     chat_channels c ON c.id=s.channel_id WHERE s.closed_at IS NULL AND \
                     c.closed_at IS NULL AND s.process_id IS NOT NULL";
        let sessions = self.chat.read(|room| Ok(room.sql.query(query, &[])?));
        for session in sessions.await? {
            let (id, number) = (id_of(&session), session.number("process_id"));
            let number = number.unwrap_or_default() as u32;
            let programs = self.reach.programs.clone();
            let process = async move { programs.process(number).await };
            let kind = format!("process:{number}");
            let step = (kind.as_str(), "inspect_process");
            let process = self.ask(&self.processes, step, Some(&id), process).await;
            let alive = match (process, session.text("process_started")) {
                (Some(Process::Gone), _) => false,
                (Some(Process::Born(now)), Some(before)) if !before.is_empty() => {
                    if is_stable(&now) != is_stable(before) {
                        continue;
                    }
                    now == before
                }
                _ => continue,
            };
            let keep = move |room: &Room<'_, '_>| match alive {
                true => room.is_alive(&id),
                false => room.is_gone(&id),
            };
            self.chat.write(keep).await?;
        }
        Ok(())
    }

    async fn look_for_lost(&self) -> Result<()> {
        let Some(workers) = &self.reach.workers else {
            return Ok(());
        };
        let now = self.chat.store.context.clock.now_ms();
        for member in self.chat.read(|room| room.managed_members()).await? {
            let session = text(&member, "session_id");
            // A runtime that cannot be read is looked at again in the next round.
            let Ok(Some(runtime)) = member.json("runtime") else {
                continue;
            };
            let runtime = Data::new(Some(runtime));
            if self.readiness(workers, &session).await != Some(Readiness::Unowned) {
                continue;
            }
            let since = runtime.string("updated_at");
            let since = since.and_then(|since| parse_date(&since));
            if since.is_none_or(|since| now.saturating_sub(since) <= LOST_AFTER_MS) {
                continue;
            }
            let state = runtime.string("state").unwrap_or_default();
            let lost = if flag(&member, "hub_restart") {
                Lost::Restart
            } else if ["failed", "stopped"].contains(&state.as_str()) {
                Lost::Exited
            } else {
                Lost::Unowned
            };
            let _ = self
                .chat
                .write(move |room| room.tell_lost(&member, lost))
                .await;
        }
        Ok(())
    }

    async fn readiness(&self, workers: &Arc<dyn Workers>, session: &str) -> Option<Readiness> {
        let (id, asked) = (session.to_owned(), workers.clone());
        let readiness = async move { asked.readiness(&id).await };
        let step = ("readiness", "fleet_readiness");
        self.ask(&self.readiness, step, Some(session), readiness)
            .await
    }

    /// `None` while another round is telling something to that session.
    fn hold<'a>(&'a self, session: &'a str, step: &str) -> Option<Holding<'a>> {
        let mut holds = locked(&self.holds);
        let Some(hold) = holds.get_mut(session) else {
            let hold = Hold {
                since: Instant::now(),
                told: false,
            };
            holds.insert(session.to_owned(), hold);
            return Some(Holding(&self.holds, session));
        };
        let spent = hold.since.elapsed();
        if !hold.told && spent >= STUCK {
            hold.told = true;
            let whose = vec![("session_id", js(session))];
            self.report("dispatch_in_flight", step, spent, whose);
        }
        None
    }

    async fn dispatch(&self, session: &Row, words: &str) -> Result<(), Undelivered> {
        if session.text("capability") == Some("hub_fleet") {
            let workers = self.reach.workers.as_ref().ok_or(Undelivered::Failed)?;
            return workers.wake(&id_of(session), words).await;
        }
        let conversation = text(session, "native_id");
        self.reach.programs.queue(&conversation, words).await
    }

    async fn deliver(&self) -> Result<()> {
        for session in self.chat.read(|room| room.to_wake()).await? {
            if self.stop.is_cancelled() {
                return Ok(());
            }
            let id = id_of(&session);
            if !self.may(&session) {
                continue;
            }
            let Some(_holding) = self.hold(&id, "deliveries") else {
                continue;
            };
            self.deliver_to(&session, &id).await?;
        }
        Ok(())
    }

    /// What was taken, without what sharing hid meanwhile.
    async fn taken(&self, session: &str, moment: Moment) -> Result<Taken> {
        let id = session.to_owned();
        let taken = self.chat.write(move |room| room.take(&id, moment)).await?;
        if taken.is_empty() {
            return Ok(taken);
        }
        let id = session.to_owned();
        let seen = move |room: &Room<'_, '_>| {
            let mut taken = taken;
            room.leave_hidden(&id, &mut taken)?;
            Ok(taken)
        };
        self.chat.write(seen).await
    }

    async fn deliver_to(&self, session: &Row, id: &str) -> Result<()> {
        // The row of a worker may be behind its process, which is the one that knows.
        let moment = match &self.reach.workers {
            Some(workers) if session.text("capability") == Some("hub_fleet") => {
                match self.readiness(workers, id).await {
                    None | Some(Readiness::Busy) => return Ok(()),
                    Some(_) => Moment::Ready,
                }
            }
            _ => Moment::Queued,
        };
        if self.stop.is_cancelled() {
            return Ok(());
        }
        let taken = self.taken(id, moment).await?;
        if taken.is_empty() || !self.may(session) {
            return Ok(());
        }
        let count = taken.count();
        let done = self.dispatch(session, &taken.text()).await;
        let whose = id.to_owned();
        let keep = move |room: &Room<'_, '_>| match done {
            Ok(()) => room.told(&whose, &taken),
            Err(Undelivered::Busy) => room.give_back(&whose, &taken),
            Err(why) => room.not_told(&whose, &taken, why == Undelivered::Uncertain),
        };
        self.chat.write(keep).await?;
        let mut fields = vec![("session_id", js(id)), ("count", js(count as i64))];
        let event = match done {
            Ok(()) => "delivery_notified",
            Err(Undelivered::Busy) => "delivery_retry_later",
            Err(why) => {
                fields.push(("uncertain", js(why == Undelivered::Uncertain)));
                "delivery_failed"
            }
        };
        self.report(event, "deliveries", Duration::ZERO, fields);
        Ok(())
    }

    async fn onboard(&self) -> Result<()> {
        for session in self.chat.read(|room| room.newcomers()).await? {
            if self.stop.is_cancelled() {
                return Ok(());
            }
            let id = id_of(&session);
            if !self.may(&session) {
                continue;
            }
            let Some(_holding) = self.hold(&id, "bootstrap") else {
                continue;
            };
            let whose = id.clone();
            let ours = self.chat.write(move |room| room.onboard(&whose)).await?;
            if !ours || !self.may(&session) || self.stop.is_cancelled() {
                continue;
            }
            let words = match named(&session) {
                true => guidance::BOOTSTRAP,
                false => guidance::NICKNAME,
            };
            let Err(why) = self.dispatch(&session, words).await else {
                continue;
            };
            let fields = vec![
                ("session_id", js(id.as_str())),
                ("uncertain", js(why == Undelivered::Uncertain)),
            ];
            self.report("bootstrap_failed", "bootstrap", Duration::ZERO, fields);
            let whose = id.clone();
            self.chat
                .write(move |room| room.not_onboarded(&whose))
                .await?;
        }
        Ok(())
    }

    /// The notices and the incidents that were written since the last round.
    async fn log_history(&self) -> Result<()> {
        let seen = locked(&self.logged).clone();
        let (notices, incidents) = self
            .chat
            .read(move |room| {
                let notices = room.since(("chat_status_notices", "created_at"), &seen[0])?;
                let incidents = room.since(("process_incidents", "observed_at"), &seen[1])?;
                Ok((notices, incidents))
            })
            .await?;
        let last = |rows: &[Row], date: &str| {
            let last = rows.last();
            last.map(|last| (text(last, date), id_of(last)))
        };
        for notice in &notices {
            let of = |name| js(text(notice, name));
            let fields = vec![
                ("notice_id", of("id")),
                ("cause", of("cause")),
                ("session_id", of("session_id")),
                ("recipient_id", of("recipient_id")),
            ];
            self.report("notice", "history", Duration::ZERO, fields);
        }
        for incident in &incidents {
            let of = |name| js(text(incident, name));
            let mut fields = vec![("cause", of("cause")), ("action", of("action"))];
            for name in ["member_id", "session_id", "generation"] {
                if incident.text(name).is_some_and(|value| !value.is_empty()) {
                    fields.push((name, of(name)));
                }
            }
            self.report("process_incident", "history", Duration::ZERO, fields);
        }
        let mut logged = locked(&self.logged);
        for (slot, last) in logged.iter_mut().zip([
            last(&notices, "created_at"),
            last(&incidents, "observed_at"),
        ]) {
            if let Some(last) = last {
                *slot = last;
            }
        }
        Ok(())
    }

    /// `None` when it `ends` first.
    async fn something_to_tell(
        &self,
        session: &str,
        ends: impl Future<Output = ()>,
    ) -> Result<Option<JsValue>> {
        let mut ends = std::pin::pin!(ends);
        let mut changes = self.chat.changes();
        loop {
            // Seen before the database is read, so that what arrives meanwhile is not missed.
            changes.borrow_and_update();
            // Never cut short: what it marks as told has to be in the answer.
            if let Some(told) = self.look_for(session).await? {
                return Ok(Some(told));
            }
            let changed = async {
                if changes.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                () = &mut ends => return Ok(None),
                _ = timeout(EVERY, changed) => (),
            }
        }
    }

    /// `None` while there is nothing for it.
    async fn look_for(&self, session: &str) -> Result<Option<JsValue>> {
        let id = session.to_owned();
        let query = "SELECT s.*,c.leader_id,c.closed_at AS channel_closed_at,c.kind AS \
                     channel_kind,c.activated_at FROM chat_sessions s JOIN chat_channels c ON \
                     c.id=s.channel_id WHERE s.id=$1";
        let found = self.chat.read(move |room| {
            let row = one(room.sql, query, &[id.as_str().into()])?;
            let news = (room.is_newcomer(&id)?, room.is_awaited(&id)?);
            Ok(row.map(|row| (row, news)))
        });
        let Some((row, (newcomer, awaited))) = found.await? else {
            return Ok(Some(closed()));
        };
        let watched = row.text("capability") != Some("hub_fleet")
            && open(&row)
            && row.text("channel_closed_at").is_none_or(str::is_empty);
        if !watched || !self.may(&row) {
            return Ok(Some(closed()));
        }
        if row.text("state") != Some("idle") {
            return Ok(None);
        }
        let active = row.text("channel_kind") != Some("virtual")
            || row.text("activated_at").is_some_and(|at| !at.is_empty());
        let (unnamed, led) = (!named(&row) && active, row.text("leader_id").is_some());
        if newcomer && (unnamed || led) {
            let id = session.to_owned();
            if self.chat.write(move |room| room.onboard(&id)).await? {
                let words = match unnamed {
                    true => guidance::NICKNAME,
                    false => guidance::BOOTSTRAP,
                };
                return Ok(Some(match self.may(&row) || unnamed {
                    true => wakes(Vec::new(), true, words),
                    false => closed(),
                }));
            }
        }
        if unnamed || !awaited {
            return Ok(None);
        }
        let taken = self.taken(session, Moment::Idle).await?;
        if taken.is_empty() {
            return Ok(None);
        }
        if !self.may(&row) {
            return Ok(Some(closed()));
        }
        let told = wakes(taken.ids(), false, &taken.text());
        let id = session.to_owned();
        self.chat.write(move |room| room.told(&id, &taken)).await?;
        Ok(Some(told))
    }
}

/// Tells the coordinator of each one that stopped without a word.
fn silent_turns(room: &Room<'_, '_>) -> Result<()> {
    for turn in room.silent_turns(SILENT_TURN_MS)? {
        room.tell_silence(&turn, SILENT_TURN_MS)?;
    }
    Ok(())
}

fn without_answer(room: &Room<'_, '_>) -> Result<()> {
    for request in room.unanswered(NO_ANSWER_MS)? {
        room.tell_unanswered(&request)?;
    }
    Ok(())
}

/// The hub wakes those programs itself, so a mention that is still unread did not arrive.
fn not_received(room: &Room<'_, '_>) -> Result<()> {
    for mention in room.undelivered(NOT_RECEIVED_MS)? {
        room.tell_undelivered(&mention, NOT_RECEIVED_MS)?;
    }
    Ok(())
}
