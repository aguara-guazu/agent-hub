//! Clock and lifecycle of the runs of the schedules.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_contracts::modules::ModuleId;
use hub_js::{JsString, JsValue, iso_string, parse_date, stringify};
use hub_store::{Param, Row};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use super::admin::{Waker, Zone};
use super::archive;
use super::contract::{
    Availabilities, DecisionRequest, DeliveryReceipt, Draft, Effects, Refusal, RunContext,
    RunPackage, Synthesis, Teams, Template, Templates,
};
use super::ports::{Processes, Quota, RunEvents, Synthesized, Synthesizer, Usability};
use super::store::{
    Attempt, Event, Incident, Ledger, NewRun, RunRow, ScheduleRow, TERMINAL_RUN_STATES, digest,
    snapshot_of,
};
use super::time::{Grace, Recurrence, grace_deadline, last_occurrence_up_to, next_occurrence};
use crate::agents::access::iso;
use crate::agents::runtime::Process;
use crate::ai::Extraction;
use crate::cancel::{Cancel, CancelHandle};
use crate::data::{Data, js, new_id, object, string, truthy};
use crate::error::{Error, Result};
use crate::module::{Busy, Reply};
use crate::service::admission::Admission;
use crate::sql::{self, json, jsons, one, text};
use crate::store::Store;

const MINUTE: i64 = 60_000;
const TICK: Duration = Duration::from_secs(30);
/// Lateness after which an occurrence counts as lost rather than as run by the clock.
const LATE_TOLERANCE_MS: i64 = 90_000;
const MAX_SYNTHESIS: f64 = 2.0;
const MAX_FAILURES: f64 = 2.0;
const CLOSE_WAIT: Duration = Duration::from_secs(5);
const SUPERSEDE_MS: i64 = 120 * MINUTE;
const QUOTA_BACKOFF_MINUTES: [i64; 3] = [30, 60, 120];
const DECISION_TTL_MS: i64 = 36 * 60 * MINUTE;
const REPLY_TICK_MS: i64 = 60_000;
const ACTION_TICK_MS: i64 = 30_000;
const REPLY_TICK: &str = "reply_tick";
const ACTION_TICK: &str = "action_tick";

/// A task of another area that rides the clock.
pub type Task = Arc<dyn Fn() -> Reply<'static, (), Error> + Send + Sync>;

/// What the clock is built with.
pub struct Ports {
    pub effects: Option<Arc<dyn Effects>>,
    pub synthesizer: Option<Arc<dyn Synthesizer>>,
    pub quota: Option<Arc<dyn Quota>>,
    pub processes: Arc<dyn Processes>,
    pub teams: Option<Arc<dyn Teams>>,
    pub events: Option<Arc<dyn RunEvents>>,
    /// While it is closed nothing starts, and what is due waits for it.
    pub admission: Option<Arc<Admission>>,
    pub owner_id: String,
}

struct Flight {
    abort: CancelHandle,
    aborted: Cancel,
    reason: Mutex<Option<String>>,
    done: Cancel,
    run: RunRow,
}

impl Flight {
    /// The first reason stays.
    fn stop(&self, reason: &str) {
        locked(&self.reason).get_or_insert_with(|| reason.to_owned());
        self.abort.cancel();
    }

    fn reason(&self) -> Option<String> {
        self.aborted
            .is_cancelled()
            .then(|| locked(&self.reason).clone().unwrap_or_default())
    }
}

struct Periodic {
    name: String,
    every_ms: i64,
    last: i64,
    task: Task,
    running: Option<JoinHandle<()>>,
}

impl Periodic {
    fn is_running(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }

    fn launch(&mut self, now: i64) {
        self.last = now;
        let task = (self.task)();
        self.running = Some(tokio::spawn(async move {
            // A failed cycle is retried on the next one.
            let _ = task.await;
        }));
    }
}

/// What `launch` knows about a run before claiming it, which the claim erases.
struct Meta {
    deferred_until: Option<String>,
    previous_quota: JsValue,
    was_interrupted: bool,
}

/// Why the phases of a run stopped short.
struct Broke {
    /// The receipt of the failed phase is already written.
    recorded: bool,
    code: &'static str,
    blocked: Option<&'static str>,
}

impl Broke {
    fn blocked(module: &'static str) -> Self {
        Self {
            recorded: false,
            code: "synthesis_failed",
            blocked: Some(module),
        }
    }

    fn recorded(code: &'static str) -> Self {
        Self {
            recorded: true,
            code,
            blocked: None,
        }
    }
}

impl From<Error> for Broke {
    fn from(_: Error) -> Self {
        Self {
            recorded: false,
            code: "synthesis_failed",
            blocked: None,
        }
    }
}

type Phase<T> = std::result::Result<T, Broke>;

#[derive(Default)]
struct State {
    open: bool,
    /// Closed during a silent update: what is due stays due.
    paused: bool,
    automations_were: Option<bool>,
    in_flight: HashMap<String, Arc<Flight>>,
    periodic: Vec<Periodic>,
    last_active: String,
    last_derived_sweep: i64,
}

/// One instance per Hub process.
pub struct Runtime {
    store: Store,
    templates: Arc<Templates>,
    zone: Zone,
    ports: Ports,
    boot: String,
    state: Mutex<State>,
    ticking: tokio::sync::Mutex<()>,
    wake: Notify,
    /// Moves when what is due may have changed.
    changes: Mutex<Option<watch::Receiver<u64>>>,
    /// Once what a previous process left is in order.
    settled: (CancelHandle, Cancel),
    leaving: (CancelHandle, Cancel),
    clock: Mutex<Option<JoinHandle<()>>>,
}

/// Resolves on a change that nobody saw; never without somebody to tell it.
async fn moved(changes: &mut Option<watch::Receiver<u64>>) {
    if let Some(changes) = changes
        && changes.changed().await.is_ok()
    {
        return;
    }
    std::future::pending().await
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn as_number(value: Option<&JsValue>) -> Option<f64> {
    match value {
        Some(JsValue::Number(number)) => Some(*number),
        _ => None,
    }
}

fn finished(state: &str, at: &str) -> [(&'static str, Param); 3] {
    [
        ("state", state.into()),
        ("phase", "done".into()),
        ("finished_at", at.into()),
    ]
}

fn recurrence(value: &JsValue) -> Result<Recurrence> {
    Recurrence::read(value)
        .ok_or_else(|| Error::Store(hub_store::Error::rejected("schedule_recurrence")))
}

fn list(value: Option<&JsValue>) -> &[JsValue] {
    match value {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

fn texts(value: Option<&JsValue>) -> Vec<String> {
    let items = list(value).iter();
    items.filter_map(|item| string(Some(item))).collect()
}

fn strings(values: &[String]) -> JsValue {
    JsValue::Array(values.iter().map(|value| js(value.as_str())).collect())
}

/// The end of the grace of an occurrence that carries its own definition.
fn deadline(definition: &JsValue, at: i64, zone: &str, following: Option<i64>) -> Option<i64> {
    let field = |name: &str| string(definition.get(name));
    let until = field("grace_until");
    let grace = match field("grace_policy").as_deref() {
        Some("until_next") => Grace::UntilNext,
        Some("until_local_time") => Grace::UntilLocalTime(until.as_deref()),
        _ => {
            let minutes = as_number(definition.get("grace_minutes"));
            Grace::Minutes(minutes.unwrap_or_default() as i64)
        }
    };
    grace_deadline(at, grace, zone, following)
}

/// Counts and error names of a cycle of the replies; `None` without activity.
fn reply_summary(result: &JsValue) -> Option<JsValue> {
    const OUTCOMES: [&str; 3] = ["expired", "consumed", "rejected"];
    let JsValue::Object(entries) = result else {
        return None;
    };
    let cut = |text: String| text.chars().take(60).collect::<String>();
    let mut summary = Data::default();
    let listed = list(result.get("errors")).iter();
    let mut errors: Vec<String> = listed
        .filter_map(|item| string(Some(item)))
        .map(cut)
        .collect();
    for (key, value) in entries {
        let name = key.to_string_lossy();
        match value {
            JsValue::Number(count) if *count > 0.0 && OUTCOMES.contains(&name.as_str()) => {
                summary.put(key.clone(), value.clone());
            }
            JsValue::Object(inner) => {
                let mut counts = Data::default();
                for (outcome, count) in inner {
                    if !OUTCOMES.contains(&outcome.to_string_lossy().as_str()) {
                        continue;
                    }
                    let total = match count {
                        JsValue::Number(count) => *count,
                        JsValue::Object(reasons) => {
                            reasons.iter().filter_map(|(_, n)| as_number(Some(n))).sum()
                        }
                        _ => 0.0,
                    };
                    if total > 0.0 {
                        counts.put(outcome.clone(), JsValue::Number(total));
                    }
                }
                if let Some(error) = string(value.get("error")) {
                    errors.push(format!("{name}:{}", cut(error)));
                }
                let counts = counts.into_value();
                if !matches!(&counts, JsValue::Object(found) if found.is_empty()) {
                    summary.put(key.clone(), counts);
                }
            }
            _ => {}
        }
    }
    if !errors.is_empty() {
        summary.put("errors".into(), strings(&errors));
    }
    let summary = summary.into_value();
    matches!(&summary, JsValue::Object(found) if !found.is_empty()).then_some(summary)
}

/// The dispatcher leaves an event only when it attempted something or failed.
fn action_summary(result: &JsValue) -> Option<JsValue> {
    let count = |name: &str| as_number(result.get(name)).unwrap_or(0.0);
    let skipped = result.get("skipped").is_some();
    if skipped || !(count("attempted") > 0.0 || count("errors") > 0.0) {
        return None;
    }
    let mut summary = Data::default();
    for name in ["attempted", "succeeded", "rejected", "uncertain"] {
        if let Some(value) = result.get(name) {
            summary.put(name.into(), value.clone());
        }
    }
    if let Some(errors) = result.get("errors").filter(|errors| truthy(Some(errors))) {
        summary.put("errors".into(), errors.clone());
    }
    Some(summary.into_value())
}

impl Runtime {
    pub fn new(store: Store, templates: Arc<Templates>, zone: Zone, ports: Ports) -> Arc<Self> {
        let effects = ports.effects.clone();
        let runtime = Arc::new(Self {
            store,
            templates,
            zone,
            ports,
            boot: new_id(),
            state: Mutex::default(),
            ticking: tokio::sync::Mutex::default(),
            wake: Notify::new(),
            changes: Mutex::default(),
            settled: Cancel::pair(),
            leaving: Cancel::pair(),
            clock: Mutex::default(),
        });
        if let Some(effects) = effects {
            let (store, replies) = (runtime.store.clone(), effects.clone());
            runtime.add_periodic(
                REPLY_TICK,
                REPLY_TICK_MS,
                Arc::new(move || {
                    let (store, effects) = (store.clone(), replies.clone());
                    Box::pin(async move {
                        let result = effects.reply_tick().await?;
                        let summary = result.as_ref().and_then(reply_summary);
                        record(&store, "replies.processed", summary).await
                    })
                }),
            );
            let store = runtime.store.clone();
            runtime.add_periodic(
                ACTION_TICK,
                ACTION_TICK_MS,
                Arc::new(move || {
                    let (store, effects) = (store.clone(), effects.clone());
                    Box::pin(async move {
                        let result = effects.action_tick().await?;
                        let summary = result.as_ref().and_then(action_summary);
                        record(&store, "action.receipt", summary).await
                    })
                }),
            );
        }
        runtime
    }

    fn now(&self) -> i64 {
        self.store.context.clock.now_ms()
    }

    fn enabled(&self, module: ModuleId) -> bool {
        self.store.context.switches.enabled(module)
    }

    fn template(&self, id: &str) -> Option<&Arc<dyn Template>> {
        let mut templates = self.templates.iter();
        templates.find(|template| template.spec().id == id)
    }

    async fn ledger<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Ledger<'_, '_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let now = self.now();
        sql::write(&self.store.context.db, move |sql| {
            run(&Ledger::new(sql, now))
        })
        .await
    }

    async fn set_run(
        &self,
        run: &RunRow,
        patch: impl IntoIterator<Item = (&'static str, Param)>,
    ) -> Result<bool> {
        let (id, generation) = (run.id.clone(), run.generation);
        let patch: Vec<_> = patch.into_iter().collect();
        self.ledger(move |ledger| ledger.set_run(&id, generation, &patch))
            .await
    }

    async fn record_phase(
        &self,
        run: &RunRow,
        phase: &'static str,
        state: &'static str,
        receipt: JsValue,
    ) -> Result<()> {
        let (id, generation) = (run.id.clone(), run.generation);
        self.ledger(move |ledger| ledger.record_phase(&id, phase, generation, state, &receipt))
            .await
    }

    async fn event(&self, kind: &'static str, run: &RunRow, payload: JsValue) -> Result<()> {
        let (schedule, id) = (run.schedule_id.clone(), run.id.clone());
        self.ledger(move |ledger| {
            ledger.add_event(&Event::system(kind, payload).of_run(&schedule, &id))
        })
        .await
    }

    fn emit(&self, name: &str, payload: JsValue) {
        if let Some(events) = &self.ports.events {
            events.emitted(name, payload);
        }
    }

    /// Hooks periodic work of another area into the tick.
    pub fn add_periodic(&self, name: &str, every_ms: i64, task: Task) {
        let mut state = locked(&self.state);
        state.periodic.retain(|entry| entry.name != name);
        state.periodic.push(Periodic {
            name: name.to_owned(),
            every_ms,
            last: 0,
            task,
            running: None,
        });
    }

    /// Whether nothing may start on its own.
    fn is_held(&self, state: &State) -> bool {
        let admission = self.ports.admission.as_ref();
        state.paused || admission.is_some_and(|admission| admission.is_closed())
    }

    /// Runs a periodic task now, unless it is running or nothing may start.
    pub fn kick_periodic(&self, name: &str) {
        let now = self.now();
        let enabled = self.enabled(ModuleId::Schedules);
        let mut state = locked(&self.state);
        if !state.open || self.is_held(&state) || !enabled {
            return;
        }
        let entry = state.periodic.iter_mut().find(|entry| entry.name == name);
        if let Some(entry) = entry.filter(|entry| !entry.is_running()) {
            entry.launch(now);
        }
    }

    /// Runs the dispatcher of the approved actions, right after a decision was consumed.
    pub fn kick_actions(&self) {
        self.kick_periodic(ACTION_TICK);
    }

    /// Puts in order what a previous process left and makes the first pass.
    pub async fn begin(self: &Arc<Self>) {
        {
            let mut state = locked(&self.state);
            state.open = !self.leaving.1.is_cancelled();
        }
        // What could not be reconciled is offered again on the next start, and so is what is left
        // when the Hub leaves meanwhile.
        tokio::select! {
            _ = self.reconcile_orphans() => {}
            () = self.leaving.1.cancelled() => return,
        }
        self.settled.0.cancel();
        // A failed pass is retried by the next one.
        let _ = self.tick().await;
    }

    /// Makes a pass each time `changes` moves, besides those of the clock.
    pub fn follow(&self, changes: watch::Receiver<u64>) {
        *locked(&self.changes) = Some(changes);
    }

    /// Resolves once it is known what became of the processes of a previous start.
    pub fn settled(&self) -> Cancel {
        self.settled.1.clone()
    }

    /// Starts the clock. A second call does nothing.
    pub fn start(self: &Arc<Self>) {
        let mut clock = locked(&self.clock);
        if clock.is_some() || self.leaving.1.is_cancelled() {
            return;
        }
        let runtime = self.clone();
        let mut changes = locked(&self.changes).take();
        *clock = Some(tokio::spawn(async move {
            runtime.begin().await;
            while !runtime.leaving.1.is_cancelled() {
                tokio::select! {
                    () = tokio::time::sleep(TICK) => {}
                    () = runtime.wake.notified() => {}
                    () = moved(&mut changes) => {}
                }
                if !runtime.leaving.1.is_cancelled() {
                    // A failed pass is retried by the next one.
                    let _ = runtime.tick().await;
                }
                // A pass does not follow from what the previous one changed.
                if let Some(changes) = &mut changes {
                    changes.mark_unchanged();
                }
            }
        }));
    }

    pub async fn close(&self) {
        self.leaving.0.cancel();
        self.wake.notify_one();
        locked(&self.state).open = false;
        let clock = locked(&self.clock).take();
        if let Some(clock) = clock {
            let _ = clock.await;
        }
        let flights = self.flights();
        for flight in &flights {
            flight.abort.cancel();
        }
        for flight in &flights {
            flight.done.cancelled().await;
        }
        drop(self.ticking.lock().await);
        let running: Vec<_> = {
            let mut state = locked(&self.state);
            let entries = state.periodic.iter_mut();
            entries.filter_map(|entry| entry.running.take()).collect()
        };
        // A task stuck on the network does not hold the shutdown of the Hub.
        let _ = tokio::time::timeout(CLOSE_WAIT, async {
            for task in running {
                let _ = task.await;
            }
        })
        .await;
    }

    /// Stops what would start on its own, until [`Runtime::resume`].
    pub async fn pause(&self) {
        locked(&self.state).paused = true;
        drop(self.ticking.lock().await);
    }

    pub fn resume(&self) {
        locked(&self.state).paused = false;
        self.kick();
    }

    pub fn kick(&self) {
        self.wake.notify_one();
    }

    /// Runs being executed and periodic tasks in progress.
    pub fn busy(&self) -> Busy {
        let state = locked(&self.state);
        let periodic = state.periodic.iter().filter(|entry| entry.is_running());
        Busy {
            fleet: 0,
            work: state.in_flight.len() + periodic.count(),
        }
    }

    fn flights(&self) -> Vec<Arc<Flight>> {
        locked(&self.state).in_flight.values().cloned().collect()
    }

    /// Resolves when no pass, run or periodic task is in progress.
    pub async fn idle(&self) {
        for _ in 0..20 {
            drop(self.ticking.lock().await);
            let flights = self.flights();
            let running: Vec<_> = {
                let mut state = locked(&self.state);
                let entries = state.periodic.iter_mut();
                entries.filter_map(|entry| entry.running.take()).collect()
            };
            if flights.is_empty() && running.is_empty() {
                return;
            }
            for task in running {
                let _ = task.await;
            }
            for flight in flights {
                flight.done.cancelled().await;
            }
        }
    }

    /// Aborts the run in course of a schedule; it ends as cancelled.
    pub async fn stop_schedule(&self, schedule: &str) -> Result<()> {
        let running = self.ledger(|ledger| ledger.running_runs()).await?;
        let stopping: Vec<_> = {
            let state = locked(&self.state);
            let of_schedule = running.iter().filter(|run| run.schedule_id == schedule);
            of_schedule
                .filter_map(|run| state.in_flight.get(&run.id).cloned())
                .collect()
        };
        for flight in &stopping {
            flight.stop("schedule_cancelled");
        }
        for flight in stopping {
            flight.done.cancelled().await;
        }
        Ok(())
    }

    /// One pass: switches, zone, expiry, due occurrences, runnable runs and pending deliveries.
    pub async fn tick(self: &Arc<Self>) -> Result<()> {
        let _turn = self.ticking.lock().await;
        // A held clock writes nothing.
        if self.is_held(&locked(&self.state)) {
            return Ok(());
        }
        if !self.enabled(ModuleId::Schedules) {
            self.suspend().await?;
            self.sweep_derived(false).await;
            return Ok(());
        }
        locked(&self.state).automations_were = Some(true);
        self.check_zone().await?;
        let now = self.now();
        for schedule in self.ledger(|ledger| ledger.expired_schedules()).await? {
            let id = schedule.id.clone();
            let expired = self.ledger(move |ledger| {
                let patch = [("state", "expired".into()), ("next_run_at", Param::Null)];
                ledger.touch_schedule(&id, &patch)
            });
            // A failing schedule stays due and does not stop the others.
            if expired.await.is_ok() {
                let payload = object([
                    ("schedule_id", js(schedule.id.as_str())),
                    ("type", js("schedule.cancelled")),
                ]);
                self.emit("schedule.changed", payload);
            }
        }
        for schedule in self.ledger(|ledger| ledger.due_schedules()).await? {
            // A failing schedule stays due and does not stop the others.
            let _ = self.fire(schedule, now).await;
        }
        {
            let mut state = locked(&self.state);
            if !self.is_held(&state) {
                for entry in &mut state.periodic {
                    if !entry.is_running() && now - entry.last >= entry.every_ms {
                        entry.launch(now);
                    }
                }
            }
        }
        self.wake_deferred(now).await?;
        for run in self.ledger(|ledger| ledger.runnable()).await? {
            self.launch(run, false);
        }
        for run in self.ledger(|ledger| ledger.running_runs()).await? {
            if run.artifact_id.is_some() {
                self.launch(run, true);
            }
        }
        self.publish_active().await
    }

    /// Cancels what has not started and aborts what is running; accepted deliveries stay.
    async fn suspend(&self) -> Result<()> {
        {
            let mut state = locked(&self.state);
            if state.automations_were == Some(false) {
                return Ok(());
            }
            state.automations_were = Some(false);
        }
        // Revoked first, so that an action being prepared finds its request revoked.
        if let Some(effects) = &self.ports.effects {
            let revoked = effects.revoke_all().await;
            let count = revoked.map_or(-1.0, |count| count as f64);
            let payload = object([
                ("count", JsValue::Number(count)),
                ("cause", js("automations_off")),
            ]);
            self.ledger(move |ledger| {
                ledger.add_event(&Event::system("decisions.revoked", payload))
            })
            .await?;
        }
        self.sweep_derived(true).await;
        self.ledger(|ledger| ledger.cancel_all_live_runs("automations_off"))
            .await?;
        let flights = self.flights();
        for flight in &flights {
            let id = flight.run.id.clone();
            self.ledger(move |ledger| {
                let run = ledger.run(&id)?;
                let generation = run.as_ref().map_or(0.0, |run| run.generation);
                ledger.add_incident(&Incident {
                    subject_kind: "schedule_run",
                    subject_id: &id,
                    generation: Some(format!("{generation}")),
                    schedule_id: run.as_ref().map(|run| run.schedule_id.as_str()),
                    run_id: Some(&id),
                    team_id: None,
                    member_id: None,
                    session_id: None,
                    project_id: None,
                    cause: "automations_off",
                    action: "terminated",
                    pid: None,
                    process_started: None,
                    boot_id: None,
                    detail: object::<0>([]),
                })
            })
            .await?;
            flight.stop("automations_off");
        }
        for flight in flights {
            flight.done.cancelled().await;
        }
        self.publish_active().await
    }

    /// Closes the open derived plans; uncertain stops are offered again once a minute.
    async fn sweep_derived(&self, force: bool) {
        let Some(teams) = &self.ports.teams else {
            return;
        };
        let now = self.now();
        {
            let mut state = locked(&self.state);
            if !state.open || (!force && now - state.last_derived_sweep < 60_000) {
                return;
            }
            state.last_derived_sweep = now;
        }
        // A failed close is retried while the switch stays off.
        let _ = teams
            .close_derived(None, "Automatizaciones desactivadas.")
            .await;
    }

    async fn check_zone(&self) -> Result<()> {
        let zone = (self.zone)();
        let now = self.now();
        self.ledger(move |ledger| {
            let query = "SELECT value FROM settings WHERE key='schedule_timezone'";
            let stored = one(ledger.sql, query, &[])?;
            let stored = match &stored {
                Some(row) => row.json("value")?,
                None => None,
            };
            let known = stored.as_ref().and_then(|value| string(Some(value)));
            if known.as_deref() == Some(zone.as_str()) {
                return Ok(());
            }
            if stored.is_some() {
                for schedule in ledger.daily_schedules()? {
                    let recurrence = recurrence(&schedule.recurrence)?;
                    let next = next_occurrence(&recurrence, now, &zone, None);
                    // A zone has more than one name. With another of them what is due stays due.
                    let before = known
                        .as_deref()
                        .map(|zone| next_occurrence(&recurrence, now, zone, None));
                    if before != Some(next) {
                        let next = next.and_then(iso_string);
                        ledger.touch_schedule(&schedule.id, &[("next_run_at", next.into())])?;
                    }
                }
            }
            ledger.sql.query(
                "INSERT INTO settings(key,value) VALUES('schedule_timezone',$1) ON CONFLICT(key) \
                 DO UPDATE SET value=excluded.value",
                &[stringify(&js(zone.as_str())).into()],
            )?;
            Ok(())
        })
        .await
    }

    /// Creates at most one occurrence: the latest one missed, coalescing the rest.
    async fn fire(&self, schedule: ScheduleRow, now: i64) -> Result<()> {
        let zone = (self.zone)();
        self.ledger(move |ledger| {
            let rule = recurrence(&schedule.recurrence)?;
            let due = schedule.next_run_at.as_deref().and_then(parse_date);
            let due = due.unwrap_or(now);
            let scheduled = last_occurrence_up_to(&rule, due, now, &zone).unwrap_or(due);
            let after = now.max(scheduled);
            let following = next_occurrence(&rule, after, &zone, Some(scheduled));
            let late = now - scheduled > LATE_TOLERANCE_MS;
            let mut skip = None;
            if late {
                let grace = snapshot_of(&schedule);
                let end = deadline(&grace, scheduled, &zone, following);
                if schedule.misfire == "skip" || end.is_some_and(|end| now > end) {
                    skip = Some("misfire_out_of_grace");
                } else if schedule.grace_policy == "until_next"
                    && following.is_some_and(|following| following - now <= SUPERSEDE_MS)
                {
                    skip = Some("superseded");
                }
            }
            let once = matches!(rule, Recurrence::Once { .. });
            if skip.is_none() && ledger.live_run_of(&schedule.id, once)?.is_some() {
                skip = Some("overlap");
            }
            let previous = ledger.last_run_of(&schedule.id)?;
            let extend_from = previous.filter(|run| {
                let reason = run.skip_reason.as_deref().unwrap_or_default();
                run.state == "skipped" && ["misfire_out_of_grace", "superseded"].contains(&reason)
            });
            let JsValue::Object(mut definition) = snapshot_of(&schedule) else {
                return Ok(());
            };
            let since = ledger.last_delivered_run(&schedule.id)?;
            definition.push(("covered_since".into(), js(since)));
            let extend_from = extend_from.map(|run| run.scheduled_for);
            definition.push(("extend_from".into(), js(extend_from)));
            let scheduled_for = iso(scheduled);
            ledger.insert_run(&NewRun {
                schedule_id: &schedule.id,
                scheduled_for: &scheduled_for,
                schedule_revision: schedule.revision,
                definition: JsValue::Object(definition),
                trigger: if late { "misfire" } else { "clock" },
                state: if skip.is_some() { "skipped" } else { "pending" },
                skip_reason: skip,
            })?;
            let mut patch = vec![("next_run_at", following.and_then(iso_string).into())];
            if following.is_none() && skip.is_some() && once {
                patch.push(("state", Param::from("expired")));
            }
            ledger.touch_schedule(&schedule.id, &patch)
        })
        .await
    }

    fn launch(self: &Arc<Self>, run: RunRow, resume_running: bool) {
        let enabled = self.enabled(ModuleId::Schedules);
        let (abort, aborted) = Cancel::pair();
        let (finish, done) = Cancel::pair();
        let flight = Arc::new(Flight {
            abort,
            aborted,
            reason: Mutex::default(),
            done,
            run,
        });
        {
            let mut state = locked(&self.state);
            let id = &flight.run.id;
            let held = !state.open || self.is_held(&state);
            if held || !enabled || state.in_flight.contains_key(id) {
                return;
            }
            state.in_flight.insert(id.clone(), flight.clone());
        }
        let runtime = self.clone();
        tokio::spawn(async move {
            let id = flight.run.id.clone();
            // A run that could not be written stays where it was for a later pass.
            let _ = runtime.claim_and_execute(&flight, resume_running).await;
            locked(&runtime.state).in_flight.remove(&id);
            let _ = runtime.publish_active().await;
            finish.cancel();
        });
    }

    async fn claim_and_execute(&self, flight: &Flight, resume_running: bool) -> Result<()> {
        let before = &flight.run;
        let (id, generation) = (before.id.clone(), before.generation);
        let claimed = self
            .ledger(move |ledger| match resume_running {
                true => ledger.reclaim_running(&id, generation),
                false => ledger.claim_run(&id, generation),
            })
            .await?;
        let Some(claimed) = claimed else {
            return Ok(());
        };
        let waited = !resume_running && before.state == "deferred";
        let meta = Meta {
            deferred_until: before.next_attempt_at.clone().filter(|_| waited),
            previous_quota: before.quota.clone(),
            was_interrupted: before.state == "interrupted",
        };
        self.execute(&claimed, flight, &meta).await?;
        let id = claimed.id.clone();
        if let Some(last) = self.ledger(move |ledger| ledger.run(&id)).await?
            && TERMINAL_RUN_STATES.contains(&last.state.as_str())
        {
            let payload = object([
                ("run_id", js(last.id.as_str())),
                ("state", js(last.state.as_str())),
            ]);
            self.emit("run.finished", payload);
        }
        Ok(())
    }

    /// Aborts the runs whose modules were switched off.
    pub fn modules_changed(&self) {
        for flight in self.flights() {
            if let Some(module) = self.blocked_module(&flight.run) {
                flight.stop(&format!("module_disabled:{module}"));
            }
        }
        self.kick();
    }

    fn blocked_module(&self, run: &RunRow) -> Option<&'static str> {
        let template = run.defined("template").unwrap_or_default();
        let delivery = texts(run.definition.get("delivery"));
        let to = |target: &str| delivery.iter().any(|known| known == target);
        let gathers = ["daily_brief", "daily_close", "project_status"].contains(&template.as_str());
        let project = run.defined("project_id").is_some_and(|id| !id.is_empty());
        if (project || gathers) && !self.enabled(ModuleId::Memory) {
            return Some("memory");
        }
        if template == "team_health" && !self.enabled(ModuleId::Agents) {
            return Some("agents");
        }
        if (to("gmail_self") || to("slack_self")) && !self.enabled(ModuleId::Connections) {
            return Some("connections");
        }
        (to("slack_self") && !self.enabled(ModuleId::Mcp)).then_some("mcp")
    }

    fn check_modules(&self, run: &RunRow) -> Phase<()> {
        match self.blocked_module(run) {
            Some(module) => Err(Broke::blocked(module)),
            None => Ok(()),
        }
    }

    async fn execute(&self, run: &RunRow, flight: &Flight, meta: &Meta) -> Result<()> {
        let id = run.schedule_id.clone();
        let schedule = self.ledger(move |ledger| ledger.schedule(&id)).await?;
        if schedule.is_none_or(|row| ["cancelled", "expired"].contains(&row.state.as_str())) {
            return self.skip(run, "schedule_cancelled").await;
        }
        if let Some(module) = self.blocked_module(run) {
            return self.skip(run, &format!("module_disabled:{module}")).await;
        }
        let template = run.defined("template").unwrap_or_default();
        let Some(template) = self.template(&template).cloned() else {
            return self.fail(run, "collect_failed").await;
        };
        let occurrence = run.clone();
        let archived = self
            .ledger(move |ledger| archive::archived_occurrence(ledger.sql, &occurrence))
            .await?;
        if archived {
            return self.skip(run, "project_archived").await;
        }
        if meta.was_interrupted && self.past_grace(run)? {
            return self.skip(run, "misfire_out_of_grace").await;
        }
        let payload = object([("generation", JsValue::Number(run.generation))]);
        self.event("run.started", run, payload).await?;
        let Err(broke) = self.phases(run, &*template, flight, meta).await else {
            return Ok(());
        };
        if let Some(module) = broke.blocked {
            return self.skip(run, &format!("module_disabled:{module}")).await;
        }
        let at = iso(self.now());
        match flight.reason().as_deref() {
            Some(reason) if reason.starts_with("module_disabled:") => {
                return self.skip(run, reason).await;
            }
            Some("automations_off") => {
                let mut patch = finished("skipped", &at).to_vec();
                patch.push(("skip_reason", "automations_off".into()));
                self.set_run(run, patch).await?;
                return Ok(());
            }
            Some("schedule_cancelled") => {
                let mut patch = finished("cancelled", &at).to_vec();
                patch.push(("error_code", "schedule_cancelled".into()));
                self.set_run(run, patch).await?;
                return Ok(());
            }
            Some(_) => {
                self.set_run(run, [("state", "interrupted".into())]).await?;
                return Ok(());
            }
            None => {}
        }
        let has_artifact = self.artifact(run).await?.is_some();
        if !broke.recorded {
            let phase = if has_artifact { "deliver" } else { "persist" };
            let receipt = object([("error_code", js(broke.code))]);
            self.record_phase(run, phase, "failed", receipt).await?;
        }
        // Retried with a new generation, from the boundary of the artifact once it exists.
        let id = run.id.clone();
        let failures = self
            .ledger(move |ledger| ledger.failed_phase_count(&id))
            .await?;
        if failures < MAX_FAILURES {
            let state = if has_artifact { "running" } else { "pending" };
            self.set_run(run, [("state", state.into())]).await?;
            return Ok(());
        }
        self.fail(run, broke.code).await
    }

    async fn artifact(&self, run: &RunRow) -> Result<Option<Row>> {
        let id = run.id.clone();
        self.ledger(move |ledger| ledger.pending_effects(&id)).await
    }

    async fn phases(
        &self,
        run: &RunRow,
        template: &dyn Template,
        flight: &Flight,
        meta: &Meta,
    ) -> Phase<()> {
        if self.artifact(run).await?.is_none() && !self.produce(run, template, flight, meta).await?
        {
            return Ok(());
        }
        self.check_modules(run)?;
        if !self.refresh_aggregate(run, flight).await? || !self.decide(run).await? {
            return Ok(());
        }
        self.deliver(run, flight).await
    }

    fn past_grace(&self, run: &RunRow) -> Result<bool> {
        let zone = (self.zone)();
        let empty = JsValue::Null;
        let rule = recurrence(run.definition.get("recurrence").unwrap_or(&empty))?;
        let at = parse_date(&run.scheduled_for).unwrap_or_default();
        let following = next_occurrence(&rule, at, &zone, Some(at));
        let end = deadline(&run.definition, at, &zone, following);
        Ok(end.is_some_and(|end| self.now() > end))
    }

    fn context(&self, run: &RunRow, flight: &Flight, deferred_until: Option<String>) -> RunContext {
        let field = |name: &str| run.defined(name);
        let params = run.definition.get("params").cloned();
        RunContext {
            run_id: run.id.clone(),
            schedule_id: run.schedule_id.clone(),
            generation: run.generation,
            scheduled_for: run.scheduled_for.clone(),
            scope: field("scope").unwrap_or_default(),
            project_id: field("project_id"),
            title: field("title").unwrap_or_default(),
            params: params.unwrap_or(JsValue::Null),
            instructions: field("instructions").unwrap_or_default(),
            covered_since: field("covered_since"),
            trigger: run.trigger.clone(),
            deferred_until,
            extend_from: field("extend_from"),
            cancel: flight.aborted.clone(),
        }
    }

    async fn archive_revision(&self) -> Result<String> {
        self.ledger(|ledger| archive::revision(ledger.sql)).await
    }

    /// Collects, synthesizes and persists; `false` when the run went back to wait. Nothing before
    /// the artifact leaves more than receipts.
    async fn produce(
        &self,
        run: &RunRow,
        template: &dyn Template,
        flight: &Flight,
        meta: &Meta,
    ) -> Phase<bool> {
        let context = self.context(run, flight, meta.deferred_until.clone());
        self.record_phase(run, "collect", "started", object::<0>([]))
            .await?;
        let stamp = match archive::aggregate(run) {
            true => self.archive_revision().await?,
            false => String::new(),
        };
        let package = match template.collect(&context).await {
            Ok(package) => package,
            Err(_) => {
                let receipt = object([("error_code", js("collect_failed"))]);
                self.record_phase(run, "collect", "failed", receipt).await?;
                return Err(Broke::recorded("collect_failed"));
            }
        };
        let data = package.sections.iter().map(|section| section.data.clone());
        let counts = package.sections.iter().map(|section| {
            let count = match &section.data {
                JsValue::Array(items) => items.len(),
                _ => 1,
            };
            (section.id.as_str().into(), js(count))
        });
        let receipt = object([
            ("digest", js(digest(&JsValue::Array(data.collect())))),
            ("counts", JsValue::Object(counts.collect())),
            ("remote_allowed", JsValue::Bool(package.remote_allowed)),
            ("covered_since", js(context.covered_since.clone())),
        ]);
        self.record_phase(run, "collect", "done", receipt).await?;
        self.set_run(run, [("phase", "synthesize".into())]).await?;

        let mut synthesis = None;
        let mut model = None;
        let mut receipt = vec![("generation", JsValue::Number(run.generation))];
        let wanted = (template.spec().kind == "synthesis")
            .then(|| template.synthesis(&package))
            .flatten();
        self.check_modules(run)?;
        if let Some(wanted) = wanted {
            if !package.remote_allowed {
                receipt = vec![("error_code", js("remote_processing_excluded"))];
            } else {
                let answered = self
                    .synthesize(run, template, &wanted, &package, flight, meta)
                    .await?;
                match answered {
                    Answered::Deferred => return Ok(false),
                    Answered::Unavailable => {
                        receipt = vec![("error_code", js("synthesis_unavailable"))];
                    }
                    Answered::By(cli, result) => {
                        let usage = object([
                            ("input_tokens", JsValue::Number(result.input_tokens)),
                            ("output_tokens", JsValue::Number(result.output_tokens)),
                        ]);
                        receipt = vec![
                            ("cli", js(cli)),
                            ("model", js(result.model.as_str())),
                            ("usage", usage),
                        ];
                        synthesis = Some(result.value);
                        model = Some(result.model);
                    }
                }
            }
        }
        let model = model.as_deref();
        let draft = template.render(&context, &package, synthesis.as_ref(), model);
        self.check_modules(run)?;
        if !receipt.iter().any(|(name, _)| *name == "generation") {
            receipt.push(("generation", JsValue::Number(run.generation)));
        }
        let receipt = receipt
            .into_iter()
            .map(|(name, value)| (name.into(), value));
        let receipt = JsValue::Object(receipt.collect());
        self.persist(run, &package, draft, receipt, stamp).await?;
        Ok(true)
    }

    async fn synthesize(
        &self,
        run: &RunRow,
        template: &dyn Template,
        wanted: &Synthesis,
        package: &RunPackage,
        flight: &Flight,
        meta: &Meta,
    ) -> Phase<Answered> {
        let Some(synthesizer) = &self.ports.synthesizer else {
            return Ok(Answered::Unavailable);
        };
        let Some(engine) = synthesizer.engine().await? else {
            return Ok(Answered::Unavailable);
        };
        if let (Some(cli), Some(quota)) = (&engine.cli, &self.ports.quota) {
            let usability = quota.for_program(cli, &engine.model).await?;
            if ["exhausted", "cooldown"].contains(&usability.status.as_str()) {
                self.defer(run, Some(cli), &engine.model, Some(usability), meta, false)
                    .await?;
                return Ok(Answered::Deferred);
            }
        }
        let max_runtime = template.spec().max_runtime_ms;
        let deadline_at = iso(self.now() + max_runtime);
        let (id, generation) = (run.id.clone(), run.generation);
        let (cli, model, boot) = (engine.cli.clone(), engine.model.clone(), self.boot.clone());
        // Counted and taken in one transaction, so concurrent runs cannot both pass the cap.
        let taken = self
            .ledger(move |ledger| {
                if ledger.running_synthesis_count()? >= MAX_SYNTHESIS {
                    ledger.set_run(&id, generation, &[("state", "pending".into())])?;
                    return Ok(false);
                }
                ledger.start_attempt(&Attempt {
                    run_id: &id,
                    generation,
                    phase: "synthesize",
                    profile: "synthesis",
                    cli: cli.as_deref(),
                    model: Some(&model),
                    boot_id: &boot,
                    deadline_at: &deadline_at,
                })?;
                Ok(true)
            })
            .await?;
        if !taken {
            return Ok(Answered::Deferred);
        }
        self.record_phase(run, "synthesize", "started", object::<0>([]))
            .await?;
        let asked = Extraction {
            system: wanted.system.to_owned(),
            content: visible(package, wanted.max_input_chars),
            schema: wanted.output.clone(),
        };
        let (stop, stopped) = Cancel::pair();
        let mut timed_out = false;
        let outcome = {
            let work = synthesizer.run(&asked, &stopped);
            tokio::pin!(work);
            let limit = Duration::from_millis(max_runtime.max(0) as u64);
            let early = tokio::select! {
                biased;
                () = flight.aborted.cancelled() => None,
                outcome = &mut work => Some(outcome),
                () = tokio::time::sleep(limit) => {
                    timed_out = true;
                    None
                }
            };
            match early {
                Some(outcome) => outcome,
                None => {
                    stop.cancel();
                    work.await
                }
            }
        };
        let aborted = flight.aborted.is_cancelled();
        let outcome = outcome.and_then(|result| match template.accepts(&result.value) {
            true => Ok(result),
            false => Err(super::ports::SynthesisFailure::default()),
        });
        let state = match &outcome {
            Ok(_) => "exited",
            Err(_) if timed_out && !aborted => "deadline_exceeded",
            Err(_) if aborted => "terminated",
            Err(_) => "exited",
        };
        let (id, generation) = (run.id.clone(), run.generation);
        self.ledger(move |ledger| ledger.end_attempt(&id, generation, state))
            .await?;
        let failure = match outcome {
            Ok(result) => {
                let cli = engine.cli.unwrap_or_else(|| "engine".into());
                return Ok(Answered::By(cli, result));
            }
            Err(failure) => failure,
        };
        if aborted {
            return Err(Broke::recorded("synthesis_failed"));
        }
        let code = match (failure.quota_exhausted, timed_out) {
            (_, true) => "deadline_exceeded",
            (true, false) => "quota_exhausted",
            (false, false) => "synthesis_failed",
        };
        let receipt = object([("error_code", js(code))]);
        self.record_phase(run, "synthesize", "failed", receipt)
            .await?;
        if code == "quota_exhausted" {
            self.defer(run, engine.cli.as_deref(), &engine.model, None, meta, true)
                .await?;
            return Ok(Answered::Deferred);
        }
        Err(Broke::recorded(code))
    }

    async fn defer(
        &self,
        run: &RunRow,
        cli: Option<&str>,
        model: &str,
        usability: Option<Usability>,
        meta: &Meta,
        after_limit: bool,
    ) -> Result<()> {
        let now = self.now();
        let usability = usability.unwrap_or_default();
        let mut resets: Vec<&String> = usability
            .resets
            .iter()
            .filter(|at| parse_date(at).is_some_and(|at| at > now))
            .collect();
        resets.sort();
        let previous = meta.previous_quota.get("backoff_index");
        let previous = as_number(previous).unwrap_or(-1.0);
        let last = QUOTA_BACKOFF_MINUTES.len() - 1;
        let index = match after_limit {
            true => ((previous + 1.0).max(0.0_f64) as usize).min(last),
            false => 0,
        };
        let first = resets.first().and_then(|at| parse_date(at));
        let next = match first {
            Some(reset) => reset.max(now + MINUTE),
            None if after_limit => now + QUOTA_BACKOFF_MINUTES[index] * MINUTE,
            None => now + 30 * MINUTE,
        };
        let unique = |ids: &[String]| {
            let mut found: Vec<String> = Vec::new();
            for id in ids {
                if !found.contains(id) {
                    found.push(id.clone());
                }
            }
            strings(&found)
        };
        let status = match usability.status.is_empty() {
            true => "unknown",
            false => usability.status.as_str(),
        };
        let mut quota = Data::default();
        quota.put("cli".into(), js(cli.map(str::to_owned)));
        quota.put("model".into(), js(model));
        quota.put("binding_ids".into(), unique(&usability.binding_ids));
        quota.put("pool_ids".into(), strings(&usability.pool_ids));
        quota.put("status".into(), js(status));
        if let Some(reset) = resets.first() {
            quota.put("resets_at".into(), js(reset.as_str()));
        }
        quota.put("observed_at".into(), js(iso(now)));
        let adapter = usability.adapter.as_deref().unwrap_or("cli");
        quota.put("source_adapter".into(), js(adapter));
        quota.put("backoff_index".into(), js(index));
        let at = iso(next);
        self.set_run(
            run,
            [
                ("state", "deferred".into()),
                ("deferred_reason", "quota".into()),
                ("next_attempt_at", at.as_str().into()),
                ("quota", Param::Json(quota.into_value())),
            ],
        )
        .await?;
        let payload = object([("reason", js("quota")), ("next_attempt_at", js(at))]);
        self.event("run.deferred", run, payload).await
    }

    /// Wakes a deferred run as soon as its pool is seen leaving exhaustion.
    async fn wake_deferred(&self, now: i64) -> Result<()> {
        let Some(quota) = &self.ports.quota else {
            return Ok(());
        };
        for run in self.ledger(|ledger| ledger.deferred_for_quota()).await? {
            let next = run.next_attempt_at.as_deref().and_then(parse_date);
            if next.is_none_or(|next| next <= now) {
                continue;
            }
            let field = |name: &str| string(run.quota.get(name)).filter(|text| !text.is_empty());
            // A limit the program reported, without an observed pool, waits out its backoff.
            let (Some(cli), Some(before)) = (field("cli"), field("status")) else {
                continue;
            };
            let model = field("model").unwrap_or_default();
            let after = quota.for_program(&cli, &model).await?.status;
            let was_out = ["exhausted", "cooldown"].contains(&before.as_str());
            if was_out && ["available", "low"].contains(&after.as_str()) {
                self.set_run(&run, [("next_attempt_at", iso(now).into())])
                    .await?;
            }
        }
        Ok(())
    }

    /// Writes the artifact, its snapshots and the receipt of the synthesis together.
    async fn persist(
        &self,
        run: &RunRow,
        package: &RunPackage,
        draft: Draft,
        receipt: JsValue,
        stamp: String,
    ) -> Result<()> {
        let artifact = new_id();
        let (id, generation) = (run.id.clone(), run.generation);
        let aggregate = archive::aggregate(run);
        let projects = package.project_ids.clone();
        let (kind, has_items) = (draft.kind, !draft.items.is_empty());
        let written = artifact.clone();
        self.ledger(move |ledger| {
            let mut refs = draft.snapshot_refs;
            for (project, write) in draft.snapshots {
                let version = write(ledger.sql)?;
                refs.push(object([
                    ("project_id", js(project)),
                    ("version", JsValue::Number(version)),
                ]));
            }
            for write in draft.writers {
                write(ledger.sql)?;
            }
            let count = draft.items.len();
            ledger.insert_artifact(
                &written,
                &id,
                draft.kind,
                &draft.title,
                &draft.body_md,
                &JsValue::Array(draft.items),
                &JsValue::Array(refs),
                &JsValue::Array(draft.proposed_effects),
            )?;
            if aggregate {
                let scoped = archive::scoped_revision(&stamp, Some(&projects));
                ledger.sql.query(
                    "UPDATE schedule_artifacts SET archive_revision=$2,archive_scope=$3 WHERE \
                     id=$1",
                    &[
                        written.as_str().into(),
                        scoped.into(),
                        Param::Json(strings(&projects)),
                    ],
                )?;
            }
            let state = match receipt.get("error_code").is_some() {
                true => "skipped",
                false => "done",
            };
            ledger.record_phase(&id, "synthesize", generation, state, &receipt)?;
            let started = object([("items", js(count)), ("project_ids", strings(&projects))]);
            ledger.record_phase(&id, "persist", generation, "started", &started)?;
            let patch = [
                ("artifact_id", written.as_str().into()),
                ("phase", "persist".into()),
            ];
            ledger.set_run(&id, generation, &patch)?;
            Ok(())
        })
        .await?;
        let payload = object([("artifact_kind", js(kind))]);
        self.event("run.persisted", run, payload).await?;
        let payload = object([
            ("run_id", js(run.id.as_str())),
            ("artifact_id", js(artifact)),
            ("has_items", JsValue::Bool(has_items)),
        ]);
        self.emit("run.persisted", payload);
        Ok(())
    }

    /// Asks for the decision the executable items need before the delivery; `false` when the run
    /// ended instead.
    async fn decide(&self, run: &RunRow) -> Phase<bool> {
        let Some(artifact) = self.artifact(run).await? else {
            return Err(Broke::from(Error::Store(hub_store::Error::rejected(
                "missing_artifact",
            ))));
        };
        let values = json(&artifact)?;
        let effects = list(values.get("effects")).to_vec();
        let artifact_id = text(&artifact, "id");
        let generation = run.generation;
        if effects.is_empty() || artifact.text("decision_request_ref").is_some() {
            let id = run.id.clone();
            self.ledger(move |ledger| {
                let receipt = object::<0>([]);
                ledger.record_phase(&id, "persist", generation, "done", &receipt)?;
                ledger.set_run(&id, generation, &[("phase", "deliver".into())])?;
                Ok(())
            })
            .await?;
            return Ok(true);
        }
        let live = artifact.text("authority") == Some("live");
        let Some(decisions) = self.ports.effects.as_ref().filter(|_| live) else {
            let code = match live {
                true => "delivery_unavailable",
                false => "hub_restart",
            };
            self.fail(run, code).await?;
            return Ok(false);
        };
        let id = run.id.clone();
        let full = self
            .ledger(move |ledger| ledger.artifact_of_run(&id))
            .await?;
        let full = full.as_ref().map(json).transpose()?;
        let stored = full.as_ref().and_then(|row| row.get("items"));
        let mut projects: Vec<String> = Vec::new();
        let items = list(stored).iter().map(|item| {
            let project = string(item.get("project_id")).unwrap_or_default();
            if !projects.contains(&project) {
                projects.push(project);
            }
            let ordinal = as_number(item.get("ordinal"));
            let effect = effects
                .iter()
                .find(|entry| as_number(entry.get("ordinal")) == ordinal)
                .and_then(|entry| entry.get("effect"));
            let mut item = item.clone();
            if let (JsValue::Object(entries), Some(effect)) = (&mut item, effect) {
                entries.push(("effect".into(), effect.clone()));
            }
            item
        });
        let items: Vec<JsValue> = items.collect();
        let expires_at = iso(self.now() + DECISION_TTL_MS);
        let prepared = decisions
            .prepare_decision(DecisionRequest {
                run_id: run.id.clone(),
                artifact_id: artifact_id.clone(),
                owner_id: self.ports.owner_id.clone(),
                project_ids: projects,
                items,
                expires_at: expires_at.clone(),
            })
            .await;
        let reference = match prepared {
            Ok(reference) => reference,
            // A refusal is final for this artifact.
            Err(Refusal::HubRestart) => {
                self.fail(run, "hub_restart").await?;
                return Ok(false);
            }
            Err(Refusal::DeliveryUnavailable) => {
                self.fail(run, "delivery_unavailable").await?;
                return Ok(false);
            }
            Err(Refusal::Other(error)) => return Err(error.into()),
        };
        let id = run.id.clone();
        self.ledger(move |ledger| {
            ledger.set_decision_ref(&artifact_id, &reference)?;
            let receipt = object([
                ("decision_request", js("set")),
                ("expires_at", js(expires_at)),
            ]);
            ledger.record_phase(&id, "persist", generation, "done", &receipt)?;
            ledger.set_run(&id, generation, &[("phase", "deliver".into())])?;
            Ok(())
        })
        .await?;
        Ok(true)
    }

    /// Collects again a queued digest after the followed projects changed.
    fn refresh_aggregate<'a>(
        &'a self,
        run: &'a RunRow,
        flight: &'a Flight,
    ) -> Reply<'a, bool, Broke> {
        Box::pin(async move {
            if !archive::aggregate(run) {
                return Ok(true);
            }
            let id = run.id.clone();
            let artifact = self
                .ledger(move |ledger| {
                    let query = "SELECT id,archive_revision,archive_scope,authority FROM \
                                 schedule_artifacts WHERE run_id=$1";
                    one(ledger.sql, query, &[id.into()])
                })
                .await?;
            let Some(artifact) = artifact.filter(|row| row.text("authority") == Some("live"))
            else {
                return Ok(true);
            };
            let template = run.defined("template").unwrap_or_default();
            let Some(template) = self.template(&template).cloned() else {
                return Ok(true);
            };
            let values = json(&artifact)?;
            let scope = values
                .get("archive_scope")
                .filter(|scope| truthy(Some(scope)));
            let scope = scope.map(|scope| texts(Some(scope)));
            let prepared = text(&artifact, "archive_revision");
            let artifact_id = text(&artifact, "id");
            loop {
                if flight.aborted.is_cancelled() {
                    return Err(Broke::from(Error::Store(hub_store::Error::rejected(
                        "aborted",
                    ))));
                }
                let stamp = self.archive_revision().await?;
                if prepared == archive::scoped_revision(&stamp, scope.as_deref()) {
                    return Ok(true);
                }
                let context = self.context(run, flight, None);
                let package = template.collect(&context).await?;
                let draft = template.render(&context, &package, None, None);
                if self
                    .rewrite(run, &artifact_id, stamp, package.project_ids, draft)
                    .await?
                {
                    return self.decide(run).await;
                }
            }
        })
    }

    /// Replaces the artifact with `draft`; `false` when the archive moved in the meantime.
    async fn rewrite(
        &self,
        run: &RunRow,
        artifact: &str,
        stamp: String,
        projects: Vec<String>,
        draft: Draft,
    ) -> Result<bool> {
        let (run, artifact) = (run.id.clone(), artifact.to_owned());
        self.ledger(move |ledger| {
            if archive::revision(ledger.sql)? != stamp {
                return Ok(false);
            }
            let query = "SELECT 1 FROM schedule_deliveries WHERE run_id=$1 AND (attempts>0 OR \
                         state IN ('sending','sent','uncertain')) LIMIT 1";
            let started = one(ledger.sql, query, &[run.into()])?.is_some();
            // A recipient may have seen the numbered choices: no ordinal is reused for another.
            let mut items = draft.items;
            if started {
                items.retain(|item| string(item.get("kind")).as_deref() == Some("info"));
            } else {
                for write in draft.writers {
                    write(ledger.sql)?;
                }
            }
            let effects = if started {
                Vec::new()
            } else {
                draft.proposed_effects
            };
            ledger.sql.query(
                "UPDATE schedule_artifacts SET \
                 title=$2,body_md=$3,items=$4,snapshot_refs=$5,effects=$6,\
                 decision_request_ref=NULL,archive_revision=$7,archive_scope=$8 WHERE id=$1 AND \
                 authority='live'",
                &[
                    artifact.into(),
                    draft.title.into(),
                    draft.body_md.into(),
                    Param::Json(JsValue::Array(items)),
                    Param::Json(JsValue::Array(draft.snapshot_refs)),
                    Param::Json(JsValue::Array(effects)),
                    archive::scoped_revision(&stamp, Some(&projects)).into(),
                    Param::Json(strings(&projects)),
                ],
            )?;
            Ok(true)
        })
        .await
    }

    /// Claims a send in the transaction that checks the project and the digest are current;
    /// `false` when the run ended instead.
    async fn claim_delivery(
        &self,
        run: &RunRow,
        flight: &Flight,
        delivery: &str,
        state: &'static str,
        attempts: f64,
    ) -> Phase<bool> {
        loop {
            if flight.aborted.is_cancelled() {
                return Err(Broke::from(Error::Store(hub_store::Error::rejected(
                    "aborted",
                ))));
            }
            let (occurrence, id) = (run.clone(), delivery.to_owned());
            let claim = self
                .ledger(move |ledger| {
                    if archive::archived_occurrence(ledger.sql, &occurrence)? {
                        return Ok(Claim::Archived);
                    }
                    if archive::aggregate(&occurrence) {
                        let query = "SELECT archive_revision,archive_scope FROM \
                                     schedule_artifacts WHERE run_id=$1 AND authority='live'";
                        let found = one(ledger.sql, query, &[occurrence.id.as_str().into()])?;
                        if let Some(artifact) = found {
                            let values = json(&artifact)?;
                            let scope = values.get("archive_scope");
                            let scope = scope.filter(|scope| truthy(Some(scope)));
                            let scope = scope.map(|scope| texts(Some(scope)));
                            let current = archive::scoped_revision(
                                &archive::revision(ledger.sql)?,
                                scope.as_deref(),
                            );
                            if text(&artifact, "archive_revision") != current {
                                return Ok(Claim::Refresh);
                            }
                        }
                    }
                    let patch = [("state", state.into()), ("attempts", attempts.into())];
                    ledger.set_delivery(&id, &patch)?;
                    Ok(Claim::Taken)
                })
                .await?;
            match claim {
                Claim::Taken => return Ok(true),
                Claim::Archived => {
                    self.skip(run, "project_archived").await?;
                    return Ok(false);
                }
                Claim::Refresh => {
                    if !self.refresh_aggregate(run, flight).await? {
                        return Ok(false);
                    }
                }
            }
        }
    }

    async fn set_delivery(&self, id: &str, patch: Vec<(&'static str, Param)>) -> Result<()> {
        let id = id.to_owned();
        self.ledger(move |ledger| ledger.set_delivery(&id, &patch))
            .await
    }

    async fn deliver(&self, run: &RunRow, flight: &Flight) -> Phase<()> {
        let id = run.id.clone();
        let artifact = self
            .ledger(move |ledger| ledger.artifact_of_run(&id))
            .await?;
        let artifact = artifact.map(|row| text(&row, "id")).unwrap_or_default();
        self.record_phase(run, "deliver", "started", object::<0>([]))
            .await?;
        for target in texts(run.definition.get("delivery")) {
            self.check_modules(run)?;
            let (id, to) = (run.id.clone(), target.clone());
            let delivery = self
                .ledger(move |ledger| ledger.ensure_delivery(&id, &to))
                .await?;
            let (id, state) = (text(&delivery, "id"), text(&delivery, "state"));
            let attempts = delivery.number("attempts").unwrap_or_default();
            match state.as_str() {
                "sent" | "skipped" | "failed" | "uncertain" => continue,
                "sending" => {
                    let patch = vec![
                        ("state", "uncertain".into()),
                        ("error_code", "delivery_uncertain".into()),
                    ];
                    self.set_delivery(&id, patch).await?;
                    continue;
                }
                _ => {}
            }
            if target == "hub_inbox" || target == "app_window" {
                if !self.claim_delivery(run, flight, &id, "sent", 1.0).await? {
                    return Ok(());
                }
                continue;
            }
            let availability = match &self.ports.effects {
                Some(effects) => effects.available().await?,
                None => Availabilities::not_connected(),
            };
            let available = availability.of(&target).is_some_and(|one| one.available);
            let Some(adapters) = self.ports.effects.as_ref().filter(|_| available) else {
                let occurrence = run.clone();
                let archived = self
                    .ledger(move |ledger| archive::archived_occurrence(ledger.sql, &occurrence))
                    .await?;
                if archived {
                    return Ok(self.skip(run, "project_archived").await?);
                }
                let patch = vec![
                    ("state", "failed".into()),
                    ("error_code", "delivery_unavailable".into()),
                ];
                self.set_delivery(&id, patch).await?;
                continue;
            };
            if !self
                .claim_delivery(run, flight, &id, "sending", attempts + 1.0)
                .await?
            {
                return Ok(());
            }
            let sent = adapters.deliver(&id, &run.id, &artifact, &target, run.generation);
            let receipt = sent.await.unwrap_or_else(|_| DeliveryReceipt {
                state: "uncertain".into(),
                outbox_ref: None,
                error_code: Some("delivery_uncertain".into()),
            });
            let patch = vec![
                ("state", receipt.state.into()),
                ("outbox_ref", receipt.outbox_ref.into()),
                ("error_code", receipt.error_code.into()),
            ];
            self.set_delivery(&id, patch).await?;
        }
        let id = run.id.clone();
        let rows = self.ledger(move |ledger| ledger.deliveries_of(&id)).await?;
        let states: Vec<String> = rows.iter().map(|row| text(row, "state")).collect();
        let any = |wanted: &str| states.iter().any(|state| state == wanted);
        let (state, phase, code) = match (any("uncertain"), any("failed")) {
            (true, _) => ("uncertain", "uncertain", Some("delivery_uncertain")),
            (false, true) => ("partial", "failed", Some("delivery_failed")),
            (false, false) => ("succeeded", "done", None),
        };
        let receipt = object([("targets", strings(&states))]);
        self.record_phase(run, "deliver", phase, receipt).await?;
        let patch = code.map(|code| ("error_code", Param::from(code)));
        Ok(self.finish(run, state, patch).await?)
    }

    async fn skip(&self, run: &RunRow, reason: &str) -> Result<()> {
        let patch = Some(("skip_reason", Param::from(reason)));
        self.finish(run, "skipped", patch).await
    }

    async fn fail(&self, run: &RunRow, code: &str) -> Result<()> {
        let patch = Some(("error_code", Param::from(code)));
        self.finish(run, "failed", patch).await
    }

    async fn finish(
        &self,
        run: &RunRow,
        state: &'static str,
        reason: Option<(&'static str, Param)>,
    ) -> Result<()> {
        let mut patch = finished(state, &iso(self.now())).to_vec();
        patch.extend(reason);
        if !self.set_run(run, patch).await? {
            return Ok(());
        }
        let payload = object([("state", js(state))]);
        self.event("run.finished", run, payload).await?;
        let (id, manual) = (run.schedule_id.clone(), run.trigger == "run_now");
        // A one-off closes with its occurrence; a manual run leaves it as it was.
        self.ledger(move |ledger| {
            let Some(schedule) = ledger.schedule(&id)? else {
                return Ok(());
            };
            let once = string(schedule.recurrence.get("type")).as_deref() == Some("once");
            if once && schedule.state == "active" && !manual {
                let next = match state {
                    "skipped" => "expired",
                    _ => "completed",
                };
                let patch = [("state", next.into()), ("next_run_at", Param::Null)];
                ledger.touch_schedule(&schedule.id, &patch)?;
            }
            Ok(())
        })
        .await
    }

    async fn publish_active(&self) -> Result<()> {
        let rows = self.ledger(|ledger| ledger.active_runs()).await?;
        let active = jsons(&rows)?;
        let brief = list(Some(&active)).iter().map(|row| {
            let field = |name: &str| row.get(name).cloned().unwrap_or(JsValue::Null);
            object([("run_id", field("run_id")), ("phase", field("phase"))])
        });
        let brief = JsValue::Array(brief.collect());
        let key = stringify(&brief);
        {
            let mut state = locked(&self.state);
            if key == state.last_active {
                return Ok(());
            }
            state.last_active = key;
        }
        self.emit("runs.changed", object([("active", brief)]));
        Ok(())
    }

    /// Signals a process only when its birth proves it is ours, and says `terminated` only once
    /// it is gone.
    async fn terminate_owned(&self, identities: &[Identity]) -> &'static str {
        let processes = &self.ports.processes;
        let pause = Duration::from_millis(200);
        let mut action = "already_exited";
        for identity in identities {
            let pid = u32::try_from(identity.pid).unwrap_or_default();
            if pid <= 1 || pid == std::process::id() {
                return "unverified_left_running";
            }
            let born = identity.started.as_deref().filter(|at| !at.is_empty());
            match processes.inspect(pid).await {
                Ok(Process::Gone) => continue,
                Ok(Process::Born(now)) => {
                    if born != Some(now.as_str()) {
                        action = "unverified_left_running";
                        continue;
                    }
                }
                Ok(Process::Unknown) | Err(_) => return "termination_unknown",
            }
            processes.signal(pid, false, identity.group);
            tokio::time::sleep(pause).await;
            match processes.inspect(pid).await {
                Ok(Process::Gone) => {}
                Ok(Process::Born(now)) if born != Some(now.as_str()) => {
                    return "unverified_left_running";
                }
                Ok(Process::Born(_)) => {
                    processes.signal(pid, true, identity.group);
                    tokio::time::sleep(pause).await;
                }
                Ok(Process::Unknown) | Err(_) => return "termination_unknown",
            }
            match processes.inspect(pid).await {
                Ok(Process::Gone) if action != "unverified_left_running" => action = "terminated",
                Ok(Process::Gone) => {}
                _ => return "termination_unknown",
            }
        }
        action
    }

    /// Ends what a previous start of the Hub left behind, and records what was found.
    pub async fn reconcile_orphans(&self) -> Result<()> {
        let boot = self.boot.clone();
        let attempts = self
            .ledger(move |ledger| ledger.attempts_to_reconcile(&boot))
            .await?;
        let mut blocked: Vec<String> = Vec::new();
        for attempt in attempts {
            let of = |pid: &str, started: &str, group| {
                let pid = attempt.number(pid).filter(|&pid| pid != 0.0)?;
                Some(Identity {
                    pid: pid as i64,
                    started: attempt.text(started).map(str::to_owned),
                    group,
                })
            };
            let identities: Vec<Identity> = [
                of("cli_pid", "cli_started", true),
                of("host_pid", "host_started", false),
            ]
            .into_iter()
            .flatten()
            .collect();
            let action = match identities.is_empty() {
                true => "none",
                false => self.terminate_owned(&identities).await,
            };
            let state = match action {
                "termination_unknown" => "termination_unknown",
                "unverified_left_running" | "none" => "orphan_unverified",
                _ => "orphan_terminated",
            };
            let run_id = text(&attempt, "run_id");
            let generation = attempt.number("generation").unwrap_or_default();
            let pid = attempt.number("cli_pid").or(attempt.number("host_pid"));
            let started = attempt
                .text("cli_started")
                .or(attempt.text("host_started"))
                .map(str::to_owned);
            let boot = attempt.text("boot_id").map(str::to_owned);
            let id = run_id.clone();
            self.ledger(move |ledger| {
                let run = ledger.run(&id)?;
                ledger.end_attempt(&id, generation, state)?;
                let project = run.as_ref().and_then(|run| run.defined("project_id"));
                ledger.add_incident(&Incident {
                    subject_kind: "schedule_run",
                    subject_id: &id,
                    generation: Some(format!("{generation}")),
                    schedule_id: run.as_ref().map(|run| run.schedule_id.as_str()),
                    run_id: Some(&id),
                    team_id: None,
                    member_id: None,
                    session_id: None,
                    project_id: project.as_deref(),
                    cause: "hub_restart",
                    action,
                    pid,
                    process_started: started.as_deref(),
                    boot_id: boot.as_deref(),
                    detail: object::<0>([]),
                })
            })
            .await?;
            // Only a synthesis without tools is retried without proof about its process.
            let profile = text(&attempt, "profile");
            let tooled = profile != "synthesis" && profile != "notice";
            if ["termination_unknown", "unverified_left_running"].contains(&action)
                || (action == "none" && tooled)
            {
                blocked.push(run_id);
            }
        }
        for run in self.ledger(|ledger| ledger.running_runs()).await? {
            if locked(&self.state).in_flight.contains_key(&run.id) {
                continue;
            }
            if self.artifact(&run).await?.is_some() {
                let id = run.id.clone();
                self.ledger(move |ledger| {
                    ledger.sql.query(
                        "UPDATE schedule_deliveries SET \
                         state='uncertain',error_code='hub_restart',updated_at=$2 WHERE run_id=$1 \
                         AND state='sending'",
                        &[id.into(), ledger.now().into()],
                    )?;
                    Ok(())
                })
                .await?;
                continue;
            }
            // A process that may be alive keeps its run from being replaced.
            if blocked.contains(&run.id) {
                let mut patch = finished("failed", &iso(self.now())).to_vec();
                patch.push(("error_code", "hub_restart".into()));
                self.set_run(&run, patch).await?;
            } else {
                self.set_run(&run, [("state", "interrupted".into())])
                    .await?;
            }
        }
        self.reconcile_members().await?;
        self.publish_active().await
    }

    /// Members of the fleet: the identity the fleet kept decides; without one, whether any process
    /// still works in their folder.
    async fn reconcile_members(&self) -> Result<()> {
        let members = self
            .ledger(|ledger| ledger.fleet_members_to_reconcile())
            .await?;
        for member in members {
            let pid = member.number("pid").filter(|&pid| pid != 0.0);
            let cwd = member.text("cwd").filter(|cwd| !cwd.is_empty());
            let mut owned = "none";
            let mut holders = None;
            if let Some(pid) = pid {
                let identity = Identity {
                    pid: pid as i64,
                    started: member.text("process_started").map(str::to_owned),
                    group: true,
                };
                owned = self.terminate_owned(&[identity]).await;
            } else if let Some(cwd) = cwd {
                holders = self.ports.processes.holders(cwd).await.unwrap_or_default();
                if let Some(holders) = &holders {
                    owned = match holders.is_empty() {
                        true => "already_exited",
                        false => "unverified_left_running",
                    };
                }
            }
            let mut detail = Data::default();
            detail.put(
                "last_state".into(),
                js(member.text("state").map(str::to_owned)),
            );
            if pid.is_none() {
                detail.put("reason".into(), js("no_persisted_process_identity"));
                if let Some(holders) = holders {
                    detail.put("evidence".into(), js("worktree_cwd_scan"));
                    detail.put("holders".into(), js(holders.len()));
                }
            }
            let detail = detail.into_value();
            let boot = self.boot.clone();
            self.ledger(move |ledger| {
                let generation = member.number("generation").map(|value| format!("{value}"));
                let generation =
                    generation.or_else(|| member.text("generation").map(str::to_owned));
                let id = text(&member, "id");
                ledger.add_incident(&Incident {
                    subject_kind: "fleet_member",
                    subject_id: &id,
                    generation,
                    schedule_id: None,
                    run_id: None,
                    team_id: member.text("team_id"),
                    member_id: Some(&id),
                    session_id: member.text("session_id"),
                    project_id: None,
                    cause: "hub_restart",
                    action: owned,
                    pid,
                    process_started: member.text("process_started"),
                    boot_id: Some(&boot),
                    detail,
                })
            })
            .await?;
        }
        Ok(())
    }
}

/// A process a previous start may have left.
struct Identity {
    pid: i64,
    started: Option<String>,
    group: bool,
}

/// What a claim of a delivery found.
enum Claim {
    Taken,
    Archived,
    Refresh,
}

enum Answered {
    /// No engine can run it.
    Unavailable,
    /// The run went back to wait.
    Deferred,
    By(String, Synthesized),
}

/// The sections a model may see, cut evenly when together they are too long.
fn visible(package: &RunPackage, limit: usize) -> JsValue {
    let shown: Vec<_> = package
        .sections
        .iter()
        .filter(|section| section.model_visible)
        .collect();
    let section = |id: &str, title: &str, data: JsValue| {
        object([("id", js(id)), ("title", js(title)), ("data", data)])
    };
    let whole = shown
        .iter()
        .map(|found| section(&found.id, &found.title, found.data.clone()));
    let whole = JsValue::Array(whole.collect());
    if stringify(&whole).encode_utf16().count() <= limit {
        return whole;
    }
    let each = limit / shown.len().max(1);
    let cut = shown.iter().map(|found| {
        let units = stringify(&found.data).encode_utf16().take(each).collect();
        let data = JsValue::String(JsString::from_units(units));
        section(&found.id, &found.title, data)
    });
    JsValue::Array(cut.collect())
}

async fn record(store: &Store, kind: &'static str, summary: Option<JsValue>) -> Result<()> {
    let Some(summary) = summary else {
        return Ok(());
    };
    let now = store.context.clock.now_ms();
    sql::write(&store.context.db, move |sql| {
        Ledger::new(sql, now).add_event(&Event::system(kind, summary))
    })
    .await
}

impl Waker for Runtime {
    fn wake(&self) {
        self.kick();
    }

    fn stop_run<'a>(&'a self, schedule: &'a str) -> Reply<'a, (), Error> {
        Box::pin(self.stop_schedule(schedule))
    }
}
