//! `hub-stop.ts`: client and run of the coordinated stop of the hub (`/api/internal/hub-stop`), for
//! an update or for the person closing the app. The core keeps the times; here the stop is asked
//! for, polled, leased when it is `ready` and committed.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_contracts::Secret;
use hub_js::JsValue;
use serde::Serialize;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, timeout};

use crate::command::Runner;
use crate::process_identity::{self, Identity};
use crate::session::{Answered, Call, Core, Method};
use crate::supervisor::{State, Supervisor};
use crate::{BoxFuture, Log, lock};

// From `update-lease.ts`: the contract of the drain lease of the core.

/// Margin with which the desktop takes a lease as lost before the core frees it by itself.
pub const LEASE_SAFETY_MS: i64 = 60_000;
/// Longest time of a lease in the core: an answer with more is not valid.
pub const LEASE_TTL_MAX_MS: i64 = 10 * 60_000;
pub const DRAIN_SECRET_HEADER: &str = "x-agenthub-update-secret";
/// Time the core has to leave by itself after the commit. It is never forced to.
pub const CORE_EXIT_WAIT: Duration = Duration::from_secs(10);

const BASE: &str = "/api/internal/hub-stop";
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Update,
    Quit,
}

impl Reason {
    pub fn name(self) -> &'static str {
        match self {
            Self::Update => "update",
            Self::Quit => "quit",
        }
    }

    pub fn of(name: &str) -> Option<Self> {
        [Self::Update, Self::Quit]
            .into_iter()
            .find(|reason| reason.name() == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopState {
    Requested,
    Notifying,
    WaitingConfirmations,
    WaitingMembers,
    StoppingFleet,
    Ready,
    Applied,
    Resumed,
    Postponed,
    Cancelled,
}

impl StopState {
    const ALL: [Self; 10] = [
        Self::Requested,
        Self::Notifying,
        Self::WaitingConfirmations,
        Self::WaitingMembers,
        Self::StoppingFleet,
        Self::Ready,
        Self::Applied,
        Self::Resumed,
        Self::Postponed,
        Self::Cancelled,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Notifying => "notifying",
            Self::WaitingConfirmations => "waiting_confirmations",
            Self::WaitingMembers => "waiting_members",
            Self::StoppingFleet => "stopping_fleet",
            Self::Ready => "ready",
            Self::Applied => "applied",
            Self::Resumed => "resumed",
            Self::Postponed => "postponed",
            Self::Cancelled => "cancelled",
        }
    }

    fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.name() == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Retry,
    Cancel,
    Commit,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Self::Retry => "retry",
            Self::Cancel => "cancel",
            Self::Commit => "commit",
        }
    }

    fn of(name: &str) -> Option<Self> {
        [Self::Retry, Self::Cancel, Self::Commit]
            .into_iter()
            .find(|action| action.name() == name)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitingFor {
    pub coordinators: Vec<String>,
    pub leaders_in_turn: Vec<String>,
    pub members: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopError {
    pub code: String,
    pub detail: Option<String>,
    pub actions: Vec<Action>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopView {
    pub stop_id: String,
    pub source_id: String,
    /// Only in an applied update: the transaction that the new core has to admit.
    pub transaction_id: Option<String>,
    pub target_version: Option<String>,
    pub reason: Reason,
    pub state: StopState,
    pub deadline_at: Option<String>,
    pub force_at: Option<String>,
    pub grace_started_at: Option<String>,
    /// After `postponed`, until when the backend gives that same stop instead of another.
    pub retry_not_before: Option<String>,
    pub backup_pending: bool,
    pub ready: bool,
    pub forced: bool,
    pub waiting_for: WaitingFor,
    pub error: Option<StopError>,
}

/// A text that is not empty.
fn text(value: Option<&JsValue>) -> Option<String> {
    let text = value?.as_str_units()?.to_string_lossy();
    (!text.is_empty()).then_some(text)
}

fn items(value: Option<&JsValue>) -> &[JsValue] {
    match value {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

fn texts(value: Option<&JsValue>) -> Vec<String> {
    items(value)
        .iter()
        .filter_map(|item| Some(item.as_str_units()?.to_string_lossy()))
        .collect()
}

/// Checks the least that the desktop uses of a view; any other shape is not trusted.
pub fn parse_view(body: &JsValue) -> Option<StopView> {
    let field = |name: &str| text(body.get(name));
    let flag = |name: &str| body.get(name) == Some(&JsValue::Bool(true));
    let exact = |name: &str| Some(body.get(name)?.as_str_units()?.to_string_lossy());
    let waiting = |name: &str| {
        body.get("waiting_for")
            .and_then(|waiting| waiting.get(name))
    };
    let error = body.get("error").and_then(|error| {
        Some(StopError {
            code: text(error.get("code"))?,
            detail: text(error.get("detail")),
            actions: texts(error.get("actions"))
                .iter()
                .filter_map(|action| Action::of(action))
                .collect(),
        })
    });
    Some(StopView {
        stop_id: field("stop_id")?,
        source_id: field("source_id")?,
        transaction_id: field("transaction_id"),
        target_version: field("target_version"),
        reason: Reason::of(&exact("reason")?)?,
        state: StopState::of(&exact("state")?)?,
        deadline_at: field("deadline_at"),
        force_at: field("force_at"),
        grace_started_at: field("grace_started_at"),
        retry_not_before: field("retry_not_before"),
        backup_pending: flag("backup_pending"),
        ready: flag("ready"),
        forced: flag("forced"),
        waiting_for: WaitingFor {
            coordinators: texts(waiting("coordinators")),
            leaders_in_turn: texts(waiting("leaders_in_turn")),
            members: items(waiting("members"))
                .iter()
                .filter_map(|member| text(member.get("member_id")))
                .collect(),
        },
        error,
    })
}

/// How an answer of the backend reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    View,
    /// An explicit JSON `null`: there is no stop.
    Null,
    /// A success that cannot be understood.
    Invalid,
    /// Not a success.
    Error,
}

#[derive(Clone, Debug)]
pub struct Reply {
    pub view: Option<StopView>,
    /// `None` when there was no answer.
    pub status: Option<u16>,
    pub body: Body,
}

#[derive(Debug)]
pub struct DrainLease {
    pub lease: Secret,
    pub generation: i64,
    pub boot_id: String,
    pub deadline: Instant,
}

#[derive(Debug)]
pub enum Drain {
    Lease(DrainLease),
    Converging(Vec<String>),
    Refused(Vec<String>),
    Unavailable,
}

pub struct Client {
    core: Arc<dyn Core>,
    secret: Secret,
    log: Log,
}

fn object(entries: &[(&str, &str)]) -> String {
    let entries = entries
        .iter()
        .map(|(key, value)| ((*key).into(), JsValue::String((*value).into())));
    hub_js::stringify(&JsValue::Object(entries.collect()))
}

/// `encodeURIComponent`.
fn encoded(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

impl Client {
    pub fn new(core: Arc<dyn Core>, secret: Secret, log: Log) -> Self {
        Self { core, secret, log }
    }

    fn call(&self, path: String, post: Option<Option<String>>) -> Call {
        let mut headers = vec![(DRAIN_SECRET_HEADER, self.secret.expose().to_owned())];
        let body = post.clone().flatten();
        if body.is_some() {
            headers.push(("Content-Type", "application/json".to_owned()));
        }
        Call {
            path,
            method: if post.is_some() {
                Method::POST
            } else {
                Method::GET
            },
            headers,
            body,
        }
    }

    async fn view(&self, path: String, post: Option<String>) -> Reply {
        let call = self.call(path.clone(), post.map(Some));
        let without = |status, body| Reply {
            view: None,
            status,
            body,
        };
        let answered = match self.core.call(call).await {
            Ok(answered) => answered,
            Err(error) => {
                (self.log)(&format!("[hub-stop] {path}: {error}"));
                return without(None, Body::Error);
            }
        };
        let status = Some(answered.status);
        if !answered.ok() {
            return without(status, Body::Error);
        }
        match hub_js::parse(&answered.body) {
            Err(_) => without(status, Body::Invalid),
            Ok(JsValue::Null) => without(status, Body::Null),
            Ok(parsed) => match parse_view(&parsed) {
                Some(view) => Reply {
                    view: Some(view),
                    status,
                    body: Body::View,
                },
                None => without(status, Body::Invalid),
            },
        }
    }

    /// Creates the stop of this `source_id`, or gives the one it already has.
    pub async fn request(
        &self,
        source_id: &str,
        reason: Reason,
        target_version: Option<&str>,
    ) -> Reply {
        let mut body = vec![("source_id", source_id), ("reason", reason.name())];
        if let Some(version) = target_version.filter(|version| !version.is_empty()) {
            body.push(("target_version", version));
        }
        self.view(BASE.to_owned(), Some(object(&body))).await
    }

    /// Without `stop_id`, the active stop of the backend.
    pub async fn status(&self, stop_id: Option<&str>) -> Reply {
        let path = match stop_id.filter(|id| !id.is_empty()) {
            Some(id) => format!("{BASE}/status?stop_id={}", encoded(id)),
            None => format!("{BASE}/status"),
        };
        self.view(path, None).await
    }

    pub async fn retry(&self, stop_id: &str) -> Reply {
        let body = object(&[("stop_id", stop_id)]);
        self.view(format!("{BASE}/retry"), Some(body)).await
    }

    pub async fn cancel(&self, stop_id: &str, reason: &str) -> Reply {
        let body = object(&[("stop_id", stop_id), ("reason", reason)]);
        self.view(format!("{BASE}/cancel"), Some(body)).await
    }

    pub async fn commit(&self, stop_id: &str, transaction_id: Option<&str>) -> Reply {
        let mut body = vec![("stop_id", stop_id)];
        if let Some(id) = transaction_id.filter(|id| !id.is_empty()) {
            body.push(("transaction_id", id));
        }
        self.view(format!("{BASE}/commit"), Some(object(&body)))
            .await
    }

    /// With the stop `ready`: takes the lease of everything but MCP. A 409 with reasons that go
    /// away by themselves is asked again; any other goes back to waiting.
    pub async fn drain(&self, stop_id: &str) -> Drain {
        let requested_at = Instant::now();
        let body = object(&[("stop_id", stop_id)]);
        let call = self.call(format!("{BASE}/drain"), Some(Some(body)));
        match self.core.call(call).await {
            Ok(answered) => self.drained(&answered, requested_at),
            Err(error) => {
                (self.log)(&format!("[hub-stop] drain: {error}"));
                Drain::Unavailable
            }
        }
    }

    fn drained(&self, answered: &Answered, requested_at: Instant) -> Drain {
        let body = hub_js::parse(&answered.body).unwrap_or(JsValue::Null);
        if answered.ok() {
            return lease_of(&body, requested_at).map_or_else(
                || {
                    (self.log)("[hub-stop] lease inválido; se cancela la parada");
                    Drain::Unavailable
                },
                Drain::Lease,
            );
        }
        if answered.status != 409 {
            return Drain::Unavailable;
        }
        let reasons: Vec<String> = items(body.get("reasons"))
            .iter()
            .filter_map(|entry| text(entry.get("code")))
            .collect();
        let converge = |code: &String| code == "jobs_nonresumable" || code == "mcp_inflight";
        if !reasons.is_empty() && reasons.iter().all(converge) {
            Drain::Converging(reasons)
        } else {
            Drain::Refused(reasons)
        }
    }
}

fn lease_of(body: &JsValue, requested_at: Instant) -> Option<DrainLease> {
    let integer = |name: &str| match body.get(name) {
        Some(JsValue::Number(found)) if found.fract() == 0.0 && found.abs() <= MAX_SAFE_INTEGER =>
        {
            #[allow(clippy::cast_possible_truncation)]
            Some(*found as i64)
        }
        _ => None,
    };
    let expires = integer("expires_in_ms")
        .filter(|expires| *expires > LEASE_SAFETY_MS && *expires <= LEASE_TTL_MAX_MS)?;
    let left = Duration::from_millis(u64::try_from(expires - LEASE_SAFETY_MS).ok()?);
    Some(DrainLease {
        lease: Secret::new(text(body.get("lease"))?),
        generation: integer("generation").filter(|generation| *generation >= 0)?,
        boot_id: text(body.get("boot_id"))?,
        deadline: requested_at + left,
    })
}

/// Lets the core be restarted again.
pub type Release = Box<dyn FnOnce() + Send>;

/// The process of the core as a run sees it.
pub trait CoreProcess: Send + Sync {
    fn pid(&self) -> Option<u32>;
    fn running(&self) -> bool;
    fn identity(&self, pid: u32) -> BoxFuture<'_, Identity>;
    /// Keeps the core from being started again while the lease is held.
    fn hold(&self) -> Release;
}

/// The core that a supervisor keeps.
pub struct SupervisedCore {
    pub supervisor: Supervisor,
    pub runner: Arc<dyn Runner>,
}

impl CoreProcess for SupervisedCore {
    fn pid(&self) -> Option<u32> {
        self.supervisor.pid()
    }

    fn running(&self) -> bool {
        self.supervisor.state() == State::Running
    }

    fn identity(&self, pid: u32) -> BoxFuture<'_, Identity> {
        Box::pin(process_identity::core_identity(self.runner.as_ref(), pid))
    }

    fn hold(&self) -> Release {
        let hold = self.supervisor.hold();
        Box::new(move || hold.release())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Committed {
        stop_id: String,
        pid: u32,
        start: String,
    },
    Postponed(StopView),
    Cancelled(Option<StopView>),
    /// `uncertain`: it is not known how the stop was left; no wait starts and the `source_id` is
    /// kept.
    Failed {
        code: &'static str,
        view: Option<StopView>,
        uncertain: bool,
    },
}

fn failed(code: &'static str, view: Option<StopView>) -> Outcome {
    Outcome::Failed {
        code,
        view,
        uncertain: false,
    }
}

fn uncertain(code: &'static str, view: Option<StopView>) -> Outcome {
    Outcome::Failed {
        code,
        view,
        uncertain: true,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub poll: Duration,
    pub exit_wait: Duration,
    /// Failures of the network in a row that are stood. By default 5 to quit and 30 to update.
    pub max_unreachable: Option<u32>,
    /// Attempts of a commit while the core says that the close is not scheduled yet.
    pub max_commit_attempts: u32,
    /// Turns with the commit not confirmed before giving up.
    pub max_commit_rounds: u32,
    pub max_cancel_attempts: u32,
    /// Failures to take the identity of the core. By default 3 to quit and 30 to update.
    pub max_identity_failures: Option<u32>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2),
            exit_wait: CORE_EXIT_WAIT,
            max_unreachable: None,
            max_commit_attempts: 5,
            max_commit_rounds: 30,
            max_cancel_attempts: 30,
            max_identity_failures: None,
        }
    }
}

pub type OnView = Arc<dyn Fn(&StopView) + Send + Sync>;
pub type BeforeCommit = Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

pub struct Input {
    pub source_id: String,
    pub reason: Reason,
    pub target_version: Option<String>,
    /// Needed by updates: the transaction admitted when the app starts again.
    pub transaction_id: Option<String>,
    pub on_view: Option<OnView>,
    /// Last step before the commit, with the lease taken. If it fails the stop is cancelled.
    pub before_commit: Option<BeforeCommit>,
}

impl Input {
    pub fn new(source_id: String, reason: Reason) -> Self {
        Self {
            source_id,
            reason,
            target_version: None,
            transaction_id: None,
            on_view: None,
            before_commit: None,
        }
    }
}

#[derive(Default)]
struct Control {
    stop_id: Option<String>,
    cancel: Option<String>,
    committing: bool,
}

struct Shared {
    client: Arc<Client>,
    reason: Reason,
    control: Mutex<Control>,
    wake: Notify,
}

impl Shared {
    async fn sleep(&self, time: Duration) {
        tokio::select! {
            () = tokio::time::sleep(time) => {}
            () = self.wake.notified() => {}
        }
    }
}

/// One run of the stop. `cancel` and `retry` count until the commit; after it only the exit of the
/// core is waited for.
pub struct StopRun {
    shared: Arc<Shared>,
    done: watch::Receiver<Option<Outcome>>,
}

impl StopRun {
    /// Starts at once, within a Tokio runtime.
    pub fn start(
        client: Arc<Client>,
        core: Arc<dyn CoreProcess>,
        limits: Limits,
        input: Input,
    ) -> Arc<Self> {
        let shared = Arc::new(Shared {
            client,
            reason: input.reason,
            control: Mutex::default(),
            wake: Notify::new(),
        });
        let (told, done) = watch::channel(None);
        let mut run = Run {
            shared: shared.clone(),
            core,
            limits,
            input,
            release: None,
            identity: None,
            commit_rounds: 0,
            cancel_attempts: 0,
            identity_failures: 0,
            leased: false,
            before_commit_done: false,
        };
        let log = run.shared.client.log.clone();
        let task = tokio::spawn(async move {
            let outcome = run.run().await;
            if !matches!(outcome, Outcome::Committed { .. })
                && let Some(release) = run.release.take()
            {
                release();
            }
            outcome
        });
        tokio::spawn(async move {
            let outcome = match task.await {
                Ok(outcome) => outcome,
                Err(error) => {
                    log(&format!("[hub-stop] {error}"));
                    failed("unexpected", None)
                }
            };
            let _ = told.send(Some(outcome));
        });
        Arc::new(Self { shared, done })
    }

    pub async fn done(&self) -> Outcome {
        let mut done = self.done.clone();
        match done.wait_for(Option::is_some).await {
            Ok(outcome) => outcome
                .clone()
                .unwrap_or_else(|| failed("unexpected", None)),
            Err(_) => failed("unexpected", None),
        }
    }

    pub fn reason(&self) -> Reason {
        self.shared.reason
    }

    /// The id of the stop once it was created.
    pub fn current_stop_id(&self) -> Option<String> {
        lock(&self.shared.control).stop_id.clone()
    }

    /// Asks to cancel. False when the commit already started: there is no way back from there.
    pub fn cancel(&self, reason: &str) -> bool {
        {
            let mut control = lock(&self.shared.control);
            if control.committing {
                return false;
            }
            control.cancel = Some(reason.to_owned());
        }
        self.shared.wake.notify_waiters();
        true
    }

    pub async fn retry(&self) {
        let stop_id = {
            let control = lock(&self.shared.control);
            control.stop_id.clone().filter(|_| !control.committing)
        };
        if let Some(stop_id) = stop_id {
            self.shared.client.retry(&stop_id).await;
        }
        self.shared.wake.notify_waiters();
    }
}

struct Run {
    shared: Arc<Shared>,
    core: Arc<dyn CoreProcess>,
    limits: Limits,
    input: Input,
    release: Option<Release>,
    identity: Option<(u32, String)>,
    commit_rounds: u32,
    cancel_attempts: u32,
    identity_failures: u32,
    leased: bool,
    before_commit_done: bool,
}

impl Run {
    fn log(&self, line: &str) {
        (self.shared.client.log)(line);
    }

    fn cancel_requested(&self) -> Option<String> {
        lock(&self.shared.control).cancel.clone()
    }

    fn tell(&self, view: &StopView) {
        if let Some(on_view) = &self.input.on_view {
            on_view(view);
        }
    }

    async fn request(&mut self) -> Reply {
        let input = &self.input;
        self.shared
            .client
            .request(
                &input.source_id,
                input.reason,
                input.target_version.as_deref(),
            )
            .await
    }

    async fn run(&mut self) -> Outcome {
        let client = self.shared.client.clone();
        let poll = self.limits.poll;
        // Closing for the person does not wait more than some 35 s for a core out of reach.
        let max_unreachable = self
            .limits
            .max_unreachable
            .unwrap_or(match self.input.reason {
                Reason::Quit => 5,
                Reason::Update => 30,
            });
        let mut unreachable = 0;
        let mut last = None;
        let mut first = self.request().await;
        for _ in 0..3 {
            if first.view.is_some() {
                break;
            }
            self.shared.sleep(poll).await;
            first = self.request().await;
        }
        let Some(first) = first.view else {
            return uncertain("stop_not_created", None);
        };
        let stop_id = first.stop_id.clone();
        lock(&self.shared.control).stop_id = Some(stop_id.clone());
        let mut current = Some(first);
        loop {
            if let Some(view) = &current {
                unreachable = 0;
                last = Some(view.clone());
                self.tell(view);
                match view.state {
                    StopState::Postponed => return Outcome::Postponed(view.clone()),
                    StopState::Cancelled => return Outcome::Cancelled(current),
                    StopState::Resumed => return failed("stop_resumed", current),
                    _ => {}
                }
            } else {
                unreachable += 1;
                if unreachable >= max_unreachable {
                    return uncertain("core_unreachable", last);
                }
            }
            if let Some(reason) = self.cancel_requested() {
                // Only an observed `cancelled` confirms it: anything else is asked again.
                let cancelled = client.cancel(&stop_id, &reason).await;
                if let Some(view) = cancelled.view
                    && view.state == StopState::Cancelled
                {
                    self.tell(&view);
                    return Outcome::Cancelled(Some(view));
                }
                self.cancel_attempts += 1;
                if self.cancel_attempts >= self.limits.max_cancel_attempts {
                    return uncertain("cancel_unconfirmed", current.or(last));
                }
            } else if let Some(view) = current.as_ref().filter(|view| can_finish(view))
                && let Some(outcome) = self.finish(view).await
            {
                return outcome;
            }
            self.shared.sleep(poll).await;
            current = client.status(Some(&stop_id)).await.view;
        }
    }

    /// From `ready`: lease, identity of the core and commit. `None` goes on polling.
    async fn finish(&mut self, view: &StopView) -> Option<Outcome> {
        let client = self.shared.client.clone();
        let stop_id = view.stop_id.as_str();
        let transaction_id = self.input.transaction_id.clone();
        let transaction_id = transaction_id.as_deref().filter(|id| !id.is_empty());
        // After the first commit neither lease nor identity are taken again.
        if !lock(&self.shared.control).committing {
            if !self.leased && view.state != StopState::Applied && !offers_commit(view) {
                if self.input.reason == Reason::Update && transaction_id.is_none() {
                    return Some(failed("transaction_required", Some(view.clone())));
                }
                match client.drain(stop_id).await {
                    Drain::Converging(_) => return None,
                    Drain::Lease(_) => {
                        if self.release.is_none() {
                            self.release = Some(self.core.hold());
                        }
                        self.leased = true;
                    }
                    Drain::Refused(reasons) => {
                        let why = match reasons.as_slice() {
                            [] => String::new(),
                            reasons => format!(": {}", reasons.join(",")),
                        };
                        self.log(&format!("[hub-stop] drain refused{why}"));
                        return None;
                    }
                    Drain::Unavailable => {
                        self.log("[hub-stop] drain unavailable");
                        return None;
                    }
                }
            }
            // Taken before the commit: the exit is waited for from that same process.
            if self.identity.is_none() {
                let pid = self.core.pid().filter(|pid| *pid != 0);
                let start = match pid {
                    Some(pid) => self.core.identity(pid).await,
                    None => Identity::Gone,
                };
                match (pid, start) {
                    (Some(pid), Identity::Alive(start))
                        if !start.is_empty() && self.core.running() =>
                    {
                        self.identity = Some((pid, start));
                    }
                    _ => return self.without_identity(view).await,
                }
            }
            if self.cancel_requested().is_some() {
                return None;
            }
            if let Some(before_commit) = self.input.before_commit.clone()
                && !self.before_commit_done
            {
                if let Err(error) = before_commit().await {
                    self.log(&format!("[hub-stop] antes del commit: {error}"));
                    let released = client.cancel(stop_id, "before_commit_failed").await;
                    return Some(Outcome::Failed {
                        code: "before_commit_failed",
                        view: Some(view.clone()),
                        uncertain: !is_cancelled(&released),
                    });
                }
                self.before_commit_done = true;
            }
        }
        let (pid, start) = self.identity.clone()?;
        {
            // A cancellation asked for while `before_commit` ran wins: nothing was sent yet. Both
            // are read under one lock so that `cancel` cannot answer yes to a commit that goes.
            let mut control = lock(&self.shared.control);
            if !control.committing && control.cancel.is_some() {
                return None;
            }
            // The server may have committed the drain: only a 4xx gives the cancellation back.
            control.committing = true;
        }
        let mut result = client.commit(stop_id, transaction_id).await;
        let mut attempt = 1;
        while result.view.is_none()
            && result.status.is_some_and(|status| status >= 500)
            && attempt < self.limits.max_commit_attempts
        {
            self.shared.sleep(self.limits.poll).await;
            result = client.commit(stop_id, transaction_id).await;
            attempt += 1;
        }
        let Some(committed) = result.view else {
            let status = result
                .status
                .map_or_else(|| "red".to_owned(), |status| status.to_string());
            self.log(&format!("[hub-stop] commit no aceptado (HTTP {status})"));
            if result.status.is_some_and(|status| status < 500) {
                lock(&self.shared.control).committing = false;
                self.identity = None;
                return Some(failed("commit_refused", Some(view.clone())));
            }
            // The same commit is repeated in the next turn, which is safe, up to a limit.
            self.commit_rounds += 1;
            return (self.commit_rounds >= self.limits.max_commit_rounds)
                .then(|| uncertain("commit_unconfirmed", Some(view.clone())));
        };
        self.tell(&committed);
        let deadline = Instant::now() + self.limits.exit_wait;
        let core = self.core.clone();
        while !Self::exited(core.as_ref(), pid, &start).await {
            // The core is never killed: if it does not leave nothing is swapped.
            if Instant::now() >= deadline {
                self.log("[hub-stop] core no salió tras el commit; no se intercambia nada");
                return Some(uncertain("core_did_not_exit", None));
            }
            self.shared.sleep(Duration::from_millis(250)).await;
        }
        Some(Outcome::Committed {
            stop_id: stop_id.to_owned(),
            pid,
            start,
        })
    }

    /// It left if the supervisor does not take it as running, if it is proven not to exist, or if
    /// the pid is now another process. An inspection that could not be made proves nothing.
    async fn exited(core: &dyn CoreProcess, pid: u32, start: &str) -> bool {
        if !core.running() {
            return true;
        }
        match core.identity(pid).await {
            Identity::Gone => true,
            Identity::Alive(found) => found != start,
            Identity::Unknown => false,
        }
    }

    async fn without_identity(&mut self, view: &StopView) -> Option<Outcome> {
        self.log("[hub-stop] core no está corriendo bajo la parada");
        // A close of the person cannot wait for an identity that does not come; an update does not
        // commit without it.
        let most = self
            .limits
            .max_identity_failures
            .unwrap_or(match self.input.reason {
                Reason::Quit => 3,
                Reason::Update => 30,
            });
        self.identity_failures += 1;
        if self.identity_failures < most {
            return None;
        }
        let client = self.shared.client.clone();
        let released = client
            .cancel(&view.stop_id, "core_identity_unavailable")
            .await;
        Some(Outcome::Failed {
            code: "core_identity_unavailable",
            view: Some(view.clone()),
            uncertain: !is_cancelled(&released),
        })
    }
}

fn offers_commit(view: &StopView) -> bool {
    view.error
        .as_ref()
        .is_some_and(|error| error.actions.contains(&Action::Commit))
}

fn can_finish(view: &StopView) -> bool {
    matches!(view.state, StopState::Ready | StopState::Applied) || offers_commit(view)
}

fn is_cancelled(reply: &Reply) -> bool {
    reply
        .view
        .as_ref()
        .is_some_and(|view| view.state == StopState::Cancelled)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitingCount {
    pub coordinators: usize,
    pub leaders_in_turn: usize,
    pub members: usize,
}

/// `UpdateStopReport`: what the console sees of the stop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StopReport {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grace_started_at: Option<String>,
    pub waiting: WaitingCount,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<&'static str>>,
}

pub fn report_of(view: &StopView) -> StopReport {
    let error = view.error.as_ref();
    StopReport {
        state: view.state.name(),
        deadline_at: view.deadline_at.clone(),
        force_at: view.force_at.clone(),
        grace_started_at: view.grace_started_at.clone(),
        waiting: WaitingCount {
            coordinators: view.waiting_for.coordinators.len(),
            leaders_in_turn: view.waiting_for.leaders_in_turn.len(),
            members: view.waiting_for.members.len(),
        },
        error_code: error.map(|error| error.code.clone()),
        actions: error.map(|error| error.actions.iter().map(|action| action.name()).collect()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateReason {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
}

/// The backend leaves the number of inherited sessions in the detail as `{"count":N}`.
fn count_in(detail: Option<&str>) -> Option<usize> {
    let detail = hub_js::parse(detail?).ok()?;
    match detail.get("count") {
        Some(JsValue::Number(count))
            if count.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER).contains(count) =>
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Some(*count as usize)
        }
        _ => None,
    }
}

/// Stable reasons, in the format of the ones of the drain, for the text of «postponed».
pub fn reasons_of(view: &StopView) -> Vec<UpdateReason> {
    let reason = |code: &str, count| UpdateReason {
        code: code.to_owned(),
        count,
    };
    let mut reasons = Vec::new();
    if view.backup_pending {
        reasons.push(reason("backup_pending", None));
    }
    if let Some(error) = &view.error {
        let count = (error.code == "legacy_gateways")
            .then(|| count_in(error.detail.as_deref()))
            .flatten();
        reasons.push(reason(&error.code, count));
    }
    for (code, waited) in [
        ("stop_waiting_leaders", &view.waiting_for.leaders_in_turn),
        ("stop_waiting_coordinators", &view.waiting_for.coordinators),
        ("stop_waiting_members", &view.waiting_for.members),
    ] {
        if !waited.is_empty() {
            reasons.push(reason(code, Some(waited.len())));
        }
    }
    if reasons.is_empty() {
        let code = format!("stop_state_{}", view.state.name());
        reasons.push(reason(&code, None));
    }
    reasons
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Waiting,
    Grace,
    Forced,
    Closing,
}

/// What shows of a close asked by the person, with the time left.
pub fn quit_phase(view: &StopView, now_ms: i64) -> (Phase, Option<i64>) {
    let remaining = |iso: &Option<String>| {
        let at = hub_js::parse_date(iso.as_deref()?)?;
        Some((at - now_ms).max(0))
    };
    if view.forced {
        return (Phase::Forced, Some(0));
    }
    if matches!(
        view.state,
        StopState::StoppingFleet | StopState::Ready | StopState::Applied
    ) {
        return (Phase::Closing, None);
    }
    if view.grace_started_at.is_some() {
        return (Phase::Grace, remaining(&view.force_at));
    }
    (Phase::Waiting, remaining(&view.deadline_at))
}

/// `mm:ss` of a countdown; without data, a dash.
pub fn countdown(ms: Option<i64>) -> String {
    let Some(ms) = ms else {
        return "--:--".to_owned();
    };
    let total = ms.div_euclid(1000) + i64::from(ms.rem_euclid(1000) != 0);
    format!("{:02}:{:02}", total.div_euclid(60), total % 60)
}

/// A state that the stop does not leave by itself.
pub fn is_terminal(view: Option<&StopView>) -> bool {
    view.is_some_and(|view| {
        matches!(
            view.state,
            StopState::Applied | StopState::Resumed | StopState::Postponed | StopState::Cancelled
        )
    })
}

/// The app around the stops of a close.
pub trait Quitting: Send + Sync {
    /// The stop of an update in course, cancelled before asking for the one of the close.
    fn active_update(&self) -> Option<Arc<StopRun>>;
    /// Creates and starts the stop of the close.
    fn start_quit(&self) -> Result<Arc<StopRun>, String>;
    /// A signal of the system (end of the session, SIGTERM, SIGINT): nobody is waited for.
    fn forced(&self) -> bool;
    fn core_running(&self) -> bool;
    fn clear_intent(&self) -> Result<(), String>;
    /// Which stop of a close is in course.
    fn running(&self, _run: Option<&Arc<StopRun>>) {}
}

const RECONCILE_ATTEMPTS: u32 = 10;
const RECONCILE_EVERY: Duration = Duration::from_secs(3);
const QUIT_CAP: Duration = Duration::from_secs(3);
const FORCED_POLL: Duration = Duration::from_millis(250);

/// Ends a stop of a close left by an earlier life of the app. The intent is only removed on seeing
/// a terminal state or that the backend no longer has that stop. Says whether it was removed.
pub async fn reconcile_quit_stop(
    client: &Client,
    quitting: &dyn Quitting,
    source_id: &str,
    stop_id: Option<&str>,
) -> Result<bool, String> {
    for _ in 0..RECONCILE_ATTEMPTS {
        if quitting.core_running() {
            let known = client.status(stop_id).await;
            let view = known.view.as_ref();
            // Only the explicit absence (404 or `null`) or a stop of another allow to remove it.
            let foreign =
                view.is_some_and(|view| view.reason != Reason::Quit || view.source_id != source_id);
            if known.status == Some(404) || known.body == Body::Null || foreign || is_terminal(view)
            {
                quitting.clear_intent()?;
                return Ok(true);
            }
            if let Some(view) = view {
                let cancelled = client.cancel(&view.stop_id, "desktop_restarted").await;
                if is_terminal(cancelled.view.as_ref())
                    || is_terminal(client.status(Some(&view.stop_id)).await.view.as_ref())
                {
                    quitting.clear_intent()?;
                    (client.log)("[quit] se canceló la parada de un cierre anterior");
                    return Ok(true);
                }
            }
        }
        tokio::time::sleep(RECONCILE_EVERY).await;
    }
    (client.log)(
        "[quit] la parada de un cierre anterior sigue sin resolverse; la intención se conserva",
    );
    Ok(false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitDecision {
    Proceed,
    Cancelled,
}

async fn until_forced(quitting: &dyn Quitting) {
    loop {
        tokio::time::sleep(FORCED_POLL).await;
        if quitting.forced() {
            return;
        }
    }
}

async fn cancel_for_signal(client: &Client, run: &StopRun) -> QuitDecision {
    (client.log)(
        "[quit] señal del sistema: se cancela la parada coordinada (system_signal) y se cierra sin \
         esperar a los líderes",
    );
    run.cancel("system_signal");
    let _ = timeout(QUIT_CAP, run.done()).await;
    QuitDecision::Proceed
}

/// The wait of a close asked by the person. Every wait respects a signal of the system. A stop that
/// ends without commit is cancelled in the backend, and the intent only goes if that is confirmed.
pub async fn run_quit_flow(
    client: &Arc<Client>,
    quitting: &dyn Quitting,
) -> Result<QuitDecision, String> {
    let decision = quit_flow(client, quitting).await;
    quitting.running(None);
    decision
}

async fn quit_flow(client: &Arc<Client>, quitting: &dyn Quitting) -> Result<QuitDecision, String> {
    let system = until_forced(quitting);
    tokio::pin!(system);
    if let Some(update) = quitting.active_update() {
        update.cancel("superseded_by_quit");
        tokio::select! {
            biased;
            _ = update.done() => {}
            () = &mut system => return Ok(cancel_for_signal(client, &update).await),
        }
    }
    // A shutdown of the system or an installer may signal before there is a close of the person: a
    // stop started now could leave a drain behind when the process is replaced.
    if quitting.forced() {
        return Ok(QuitDecision::Proceed);
    }
    let run = quitting.start_quit()?;
    quitting.running(Some(&run));
    let outcome = tokio::select! {
        biased;
        outcome = run.done() => outcome,
        () = &mut system => {
            let decision = cancel_for_signal(client, &run).await;
            quitting.clear_intent()?;
            return Ok(decision);
        }
    };
    let (kind, view) = match outcome {
        Outcome::Cancelled(_) => {
            quitting.clear_intent()?;
            return Ok(QuitDecision::Cancelled);
        }
        Outcome::Committed { .. } => return Ok(QuitDecision::Proceed),
        Outcome::Postponed(_) => ("postponed".to_owned(), None),
        Outcome::Failed { code, view, .. } => (format!("failed ({code})"), view),
    };
    (client.log)(&format!(
        "[quit] la parada coordinada terminó {kind}; se cierra igual"
    ));
    let stop_id = view
        .map(|view| view.stop_id)
        .or_else(|| run.current_stop_id());
    // A 409 of the cancellation says nothing: only a terminal state observed allows to remove the
    // intent.
    let mut settled = false;
    if let Some(stop_id) = stop_id {
        // In a task of its own, so that the request goes on when its time runs out.
        let (asked, id) = (client.clone(), stop_id.clone());
        let cancelled = tokio::spawn(async move { asked.cancel(&id, "desktop_quit_failed").await });
        settled = match timeout(QUIT_CAP, cancelled).await {
            Ok(Ok(reply)) => is_terminal(reply.view.as_ref()),
            _ => false,
        };
        if !settled {
            settled = timeout(QUIT_CAP, client.status(Some(&stop_id)))
                .await
                .is_ok_and(|reply| is_terminal(reply.view.as_ref()));
        }
    }
    if settled {
        quitting.clear_intent()?;
    } else {
        (client.log)(
            "[quit] no se confirmó la cancelación de la parada; se reintenta al próximo arranque",
        );
    }
    Ok(QuitDecision::Proceed)
}

/// The close of the app never depends on its stop: a failure is logged and the close goes on.
pub async fn guarded_quit_stop(client: &Arc<Client>, quitting: &dyn Quitting) -> QuitDecision {
    run_quit_flow(client, quitting)
        .await
        .unwrap_or_else(|error| {
            (client.log)(&format!(
                "[quit] quit_stop_failed: {error}; se cierra sin esperar la parada"
            ));
            QuitDecision::Proceed
        })
}
