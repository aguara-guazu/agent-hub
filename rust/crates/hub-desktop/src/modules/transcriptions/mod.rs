//! Records a meeting when the person asks for it, reminds them
//! that it goes on and gives it to the core.

mod delivery;
mod meta;
pub mod offers;
mod pauses;
mod reminders;
pub mod speakers;
mod take;

use std::any::Any;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hub_store::locks::SharedLock;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub use self::meta::Track;
use self::offers::{Event, Offers, is_on};
use self::reminders::Reminders;
pub use self::take::Ear;
use self::take::{End, Finished, Take, ended};
use super::schedules::awake::Blocker;
use super::{Host, Rounds, get, send};
use crate::i18n::Texts;
use crate::session::Method;
use crate::tray;
use crate::{BoxFuture, Clock, Log, lock};

const SETTINGS: &str = "/api/memory/recordings/settings";
const OFFERS_EVERY: Duration = Duration::from_secs(30);
const LOOK_EVERY: Duration = Duration::from_secs(15);
const DELIVER_EVERY: Duration = Duration::from_secs(5 * 60);
const PAUSES_EVERY: Duration = Duration::from_millis(100);

/// Where the name of who talks is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Window,
    Tab,
}

/// What records the two tracks. It tells what it hears to the [`Ear`] that it was given.
pub trait Capture: Send + Sync {
    fn start(&self);
    /// Ends once what was left of each track was told.
    fn stop(&self) -> BoxFuture<'_, Result<(), String>>;
    fn close(&self);
    fn read_names(&self, source: Source) -> BoxFuture<'_, Result<(), String>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Stop,
    Continue,
}

pub type Decide = Box<dyn Fn(Decision) + Send + Sync>;

/// A question that stays until it is answered. It closes when it is dropped.
pub trait Question: Send {
    fn is_closed(&self) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Click {
    Nothing,
    Home,
    /// Offers to choose the source for [`Recordings::read_names_of`] this recording.
    Source(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Told {
    pub title: String,
    pub body: String,
    pub click: Click,
}

/// The system. Nothing here may call back before it returns: what is recorded is locked meanwhile.
pub trait Studio: Host {
    fn is_leaving(&self) -> bool;
    fn microphone_allowed(&self) -> BoxFuture<'_, bool>;
    fn capture(&self, ear: Ear) -> BoxFuture<'_, Result<Arc<dyn Capture>, String>>;
    fn tell(&self, told: Told);
    /// Closes everything that was told.
    fn untell(&self);
    fn ask(&self, title: String, body: String, decide: Decide)
    -> Result<Box<dyn Question>, String>;
    fn changed(&self, view: &View);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Idle,
    Starting,
    Recording,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    MicrophoneDenied,
    CaptureFailed,
    StorageFailed,
}

/// The recording of now. Without one only the last failure is known.
#[derive(Clone, Debug, Default)]
struct Current {
    phase: Phase,
    id: String,
    title: Option<String>,
    event_id: Option<String>,
    started_at: Option<String>,
    scheduled_end: Option<String>,
    error: Option<Failure>,
}

impl Current {
    fn began(&self) -> Option<i64> {
        hub_js::parse_date(self.started_at.as_deref()?)
    }

    fn is_recording(&self, id: &str) -> bool {
        self.phase == Phase::Recording && self.id == id
    }
}

/// What the interface shows of the recordings.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub supported: bool,
    pub enabled: bool,
    pub phase: Phase,
    pub title: Option<String>,
    pub started_at: Option<String>,
    pub error: Option<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calendar: Option<Value>,
    pub offers: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub status: Status,
    /// `None` while the recordings are off.
    pub tray: Option<tray::Recording>,
}

pub struct Parts {
    pub host: Arc<dyn Studio>,
    pub texts: Arc<Texts>,
    pub blocker: Blocker,
    pub now: Clock,
    pub log: Log,
    pub version: String,
    /// `recordings` of the data of the app.
    pub folder: PathBuf,
    /// The memory of the core.
    pub memory: PathBuf,
}

/// A task that ends with who holds it.
struct Guarded(JoinHandle<()>);

impl Drop for Guarded {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct State {
    offers: Offers,
    /// Changes with the preference, so that an older reading does not undo it.
    revision: u64,
    current: Current,
    take: Option<Take>,
    /// Changes with each recording that begins or is given up before it does.
    generation: u64,
    stopping: Option<End>,
    /// Keeps a copy of the data from being taken in the middle.
    lease: Option<SharedLock>,
    /// The person decides which meeting it is.
    is_chosen: bool,
    reminders: Reminders,
    awake: Option<Box<dyn Any + Send>>,
    shown: Option<View>,
}

struct Inner {
    parts: Parts,
    state: Mutex<State>,
    asking: Rounds,
    delivering: tokio::sync::Mutex<()>,
    looking_at_pauses: tokio::sync::Mutex<()>,
    /// The copies of the data that wait for the recordings to stay still.
    pauses: watch::Sender<BTreeSet<String>>,
    /// The last line about them in the log.
    told: Mutex<Option<String>>,
    clocks: Mutex<Vec<Guarded>>,
}

#[derive(Clone)]
pub struct Recordings(Arc<Inner>);

struct Request {
    title: String,
    event: Option<Event>,
    /// The calendar may tell later which meeting it is.
    matches: bool,
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

impl Recordings {
    pub fn new(parts: Parts) -> Self {
        Self(Arc::new_cyclic(|own: &std::sync::Weak<Inner>| {
            let own = own.clone();
            Inner {
                parts,
                state: Mutex::default(),
                asking: Rounds::new(OFFERS_EVERY, move || {
                    let own = own.upgrade();
                    Box::pin(async move {
                        if let Some(own) = own {
                            Self(own).ask_for_offers().await;
                        }
                    })
                }),
                delivering: tokio::sync::Mutex::default(),
                looking_at_pauses: tokio::sync::Mutex::default(),
                pauses: watch::Sender::default(),
                told: Mutex::default(),
                clocks: Mutex::default(),
            }
        }))
    }

    pub fn start(&self) {
        let mut clocks = lock(&self.0.clocks);
        if !clocks.is_empty() {
            return;
        }
        let own = self.clone();
        tokio::spawn(async move { own.refresh().await });
        let every = |every: Duration, look: fn(Self) -> BoxFuture<'static, ()>| {
            let own = Arc::downgrade(&self.0);
            let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            Guarded(tokio::spawn(async move {
                loop {
                    ticks.tick().await;
                    let Some(own) = own.upgrade() else { break };
                    tokio::spawn(look(Self(own)));
                }
            }))
        };
        tokio::spawn(self.clone().deliver());
        tokio::spawn(self.clone().look_at_pauses());
        self.ask_soon();
        clocks.extend([
            every(OFFERS_EVERY, |own| {
                Box::pin(async move { own.0.asking.round().await })
            }),
            every(LOOK_EVERY, |own| Box::pin(async move { own.look() })),
            every(DELIVER_EVERY, |own| Box::pin(own.deliver())),
            every(PAUSES_EVERY, |own| Box::pin(own.look_at_pauses())),
        ]);
    }

    /// Before the app leaves. What was recorded is given to the core the next time.
    pub async fn leave(&self) {
        lock(&self.0.clocks).clear();
        self.end().await;
    }

    pub fn is_active(&self) -> bool {
        self.state().is_active()
    }

    pub fn view(&self) -> View {
        self.seen(&self.state())
    }

    /// Reads the preference again before it answers.
    pub async fn status(&self) -> Status {
        self.refresh().await;
        self.view().status
    }

    pub async fn enable(&self, enabled: bool) -> Result<(), String> {
        let host = &*self.0.parts.host;
        let body = json!({ "enabled": enabled });
        let answered = send(host, Method::PUT, SETTINGS, &body).await?;
        if !answered.ok() {
            return Err(format!("Recording settings: HTTP {}", answered.status));
        }
        let saved: Value = serde_json::from_str(&answered.body).map_err(|it| it.to_string())?;
        let enabled = saved.get("enabled") == Some(&Value::Bool(true));
        {
            let mut state = self.state();
            state.revision += 1;
            self.apply(&mut state, enabled);
        }
        if enabled {
            self.ask_soon();
        }
        Ok(())
    }

    /// The person accepts the offer of a meeting.
    pub async fn record_offer(&self, key: &str) -> Status {
        let event = {
            let mut state = self.state();
            let event = state
                .offers
                .get(key)
                .filter(|_| !state.is_active())
                .cloned();
            state.is_chosen |= event.is_some();
            event
        };
        if let Some(event) = event {
            let request = Request {
                title: self.title(self.now()),
                event: Some(event),
                matches: false,
            };
            if self.begin(request).await {
                let mut state = self.state();
                state.offers.accept(key);
                self.publish(&mut state);
            }
        }
        self.view().status
    }

    /// The person starts one from the tray.
    pub async fn record(&self) {
        let event = {
            let state = self.state();
            if state.is_active() {
                return;
            }
            let mut choices = state.offers.at(self.now());
            choices.pop().filter(|_| choices.is_empty())
        };
        let request = Request {
            title: self.title(self.now()),
            event,
            matches: true,
        };
        if self.begin(request).await {
            self.match_calendar(&mut self.state());
            self.ask_soon();
        }
    }

    pub async fn stop(&self) -> Status {
        self.stop_and_tell().await;
        self.view().status
    }

    pub fn dismiss(&self, key: &str) -> Status {
        let mut state = self.state();
        state.offers.dismiss(key);
        self.publish(&mut state);
        self.seen(&state).status
    }

    /// Which meeting this recording is of; `None` for none of them.
    pub fn choose_calendar(&self, id: &str, key: Option<&str>) -> Status {
        let mut state = self.state();
        let began = state
            .current
            .began()
            .filter(|_| state.current.is_recording(id));
        if let Some(began) = began {
            let mut choices = state.offers.at(began).into_iter();
            let chosen = key.map(|key| choices.find(|event| event.key() == key));
            if chosen != Some(None) {
                state.is_chosen = true;
                state.stop_matching();
                self.set_calendar(&mut state, chosen.flatten(), began);
                self.publish(&mut state);
            }
        }
        self.seen(&state).status
    }

    /// From the tray: where the name of who talks is read from.
    pub async fn read_names(&self, source: Source) {
        if !self.state().offers.is_enabled() || self.read_from(source, None).await.is_ok() {
            return;
        }
        match source {
            Source::Window => self.tell("tray.recordWindow", "recording.noWindow"),
            Source::Tab => self.tell("tray.recordTab", "recording.tabFallback"),
        }
    }

    /// From what [`Click::Source`] offers.
    pub async fn read_names_of(&self, id: &str, source: Source) {
        if self.read_from(source, Some(id)).await.is_err() {
            self.tell("recording.visualTitle", "recording.noWindow");
        }
    }

    async fn read_from(&self, source: Source, id: Option<&str>) -> Result<(), String> {
        let capture = {
            let state = self.state();
            let id = id.unwrap_or(&state.current.id);
            let take = state.take.as_ref();
            take.filter(|_| state.current.is_recording(id))
                .map(|take| take.capture.clone())
        };
        match capture {
            Some(capture) => capture.read_names(source).await,
            None => Ok(()),
        }
    }

    /// The computer woke up.
    pub fn woke(&self, asks: bool) {
        self.remind_end(&mut self.state());
        if asks {
            self.ask_soon();
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0.state)
    }

    fn now(&self) -> i64 {
        (self.0.parts.now)()
    }

    fn say(&self, key: &str) -> String {
        self.0.parts.texts.text(key, &[])
    }

    fn log(&self, line: &str) {
        (self.0.parts.log)(line);
    }

    fn title(&self, began: i64) -> String {
        let texts = &self.0.parts.texts;
        texts.text("recording.manualTitle", &[("date", &texts.moment(began))])
    }

    fn tell(&self, title: &str, body: &str) {
        let (title, body) = (self.say(title), self.say(body));
        self.tell_with(&self.state(), title, body, Click::Nothing);
    }

    /// While the recordings are off nothing is told.
    fn tell_with(&self, state: &State, title: String, body: String, click: Click) {
        if state.offers.is_enabled() {
            self.0.parts.host.tell(Told { title, body, click });
        }
    }

    fn seen(&self, state: &State) -> View {
        let current = &state.current;
        let began = current
            .began()
            .filter(|_| current.phase == Phase::Recording);
        let choices = began.map_or_else(Vec::new, |began| state.offers.at(began));
        let event = state
            .take
            .as_ref()
            .map(|take| take.meta.calendar_event.is_some());
        let linked = event.unwrap_or(false);
        let calendar = (began.is_some() && (linked || !choices.is_empty())).then(|| {
            let choices = choices.iter().map(|event| {
                json!({ "key": event.key(), "title": event.title(), "start": event.start() })
            });
            let choices: Vec<Value> = choices.collect();
            json!({ "recordingId": current.id, "linked": linked, "choices": choices })
        });
        let offers = state.offers.open(self.now()).map(|event| {
            let mut offer = json!({
                "key": event.key(),
                "title": event.title(),
                "start": event.start(),
                "attendees": event.others(),
            });
            // What the calendar does not tell is not in the offer.
            for name in ["end", "platform"] {
                if let Some(value) = event.optional(name) {
                    offer[name] = value.into();
                }
            }
            offer
        });
        let enabled = state.offers.is_enabled();
        View {
            status: Status {
                supported: true,
                enabled,
                phase: current.phase,
                title: current.title.clone(),
                started_at: current.started_at.clone(),
                error: current.error,
                calendar,
                offers: match state.is_active() {
                    true => Vec::new(),
                    false => offers.collect(),
                },
            },
            tray: enabled.then(|| tray::Recording {
                title: current.title.clone().filter(|_| state.is_active()),
                busy: matches!(current.phase, Phase::Starting | Phase::Stopping),
            }),
        }
    }

    /// Only what changed is shown.
    fn publish(&self, state: &mut State) {
        let view = self.seen(state);
        if state.shown.as_ref() != Some(&view) {
            self.0.parts.host.changed(&view);
            state.shown = Some(view);
        }
    }

    fn apply(&self, state: &mut State, enabled: bool) {
        if state.offers.is_enabled() == enabled {
            return;
        }
        state.revision += 1;
        state.offers.enable(enabled);
        if !enabled {
            let is_recording = state.current.phase == Phase::Recording;
            if is_recording || state.current.phase == Phase::Starting {
                let (own, end) = (self.clone(), self.ending(state));
                tokio::spawn(async move {
                    if is_recording {
                        own.finished(ended(end).await).await;
                    }
                });
            }
            state.reminders = Reminders::default();
            self.0.parts.host.untell();
            state.is_chosen = false;
        }
        self.publish(state);
    }

    /// Without the core the last preference known stays. A new process begins with it off.
    async fn refresh(&self) {
        let revision = self.state().revision;
        let answered = get(&*self.0.parts.host, SETTINGS).await.ok();
        let answered = answered.filter(|answered| answered.ok());
        let settings = answered.and_then(|answered| serde_json::from_str(&answered.body).ok());
        if let Some(settings) = settings {
            let mut state = self.state();
            if state.revision == revision {
                self.apply(&mut state, is_on(Some(&settings), "enabled"));
            }
        }
    }

    fn ask_soon(&self) {
        let own = self.clone();
        tokio::spawn(async move { own.0.asking.round().await });
    }

    async fn ask_for_offers(&self) {
        let host = &*self.0.parts.host;
        if !host.is_available() {
            return;
        }
        let revision = self.state().revision;
        let answered = get(host, "/api/memory/recordings/upcoming").await.ok();
        let answered = answered.filter(|answered| answered.ok());
        let answer = answered.and_then(|answered| serde_json::from_str(&answered.body).ok());
        // Without the core the last offers known stay.
        if let Some(answer) = answer {
            let answer: Value = answer;
            let mut state = self.state();
            if state.revision != revision {
                if state.offers.is_enabled() {
                    let own = self.clone();
                    tokio::spawn(async move {
                        // Once this answer ends: who asks meanwhile only waits for it.
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        own.0.asking.round().await;
                    });
                }
                return;
            }
            self.apply(&mut state, is_on(answer.get("settings"), "enabled"));
            state.offers.update(&answer);
            if state.offers.is_enabled() {
                self.match_calendar(&mut state);
            }
        }
        self.look();
    }

    /// Links the recording with its meeting once the calendar tells which one it is.
    fn match_calendar(&self, state: &mut State) {
        let Some(began) = state.current.began() else {
            return;
        };
        if state.current.phase != Phase::Recording {
            return;
        }
        let event = state.take.as_ref();
        let event = event.and_then(|take| Event::read(take.meta.calendar_event.as_ref()?));
        let mut choices = state.offers.at(began);
        if let Some(event) = event {
            let fresh = state.offers.get(event.key()).cloned();
            if fresh.is_none() && !state.offers.knows_calendar_of(&event) {
                return;
            }
            let is_only = matches!(&*choices, [only] if only.key() == event.key());
            let fresh = fresh.filter(|_| state.is_chosen || is_only);
            let is_known = fresh.is_some();
            self.set_calendar(state, fresh, began);
            if is_known {
                return;
            }
        }
        if state.is_chosen {
            return;
        }
        match choices.len() {
            0 => {}
            1 => self.set_calendar(state, choices.pop(), began),
            _ => {
                state.is_chosen = true;
                state.stop_matching();
                let title = self.say("recording.chooseCalendar");
                let body = self.say("recording.chooseCalendarBody");
                self.tell_with(state, title, body, Click::Home);
            }
        }
    }

    fn set_calendar(&self, state: &mut State, event: Option<Event>, began: i64) {
        let Some(take) = state.take.as_mut() else {
            return;
        };
        let value = event.as_ref().map(Event::to_value);
        if state.current.phase != Phase::Recording || take.meta.calendar_event == value {
            return;
        }
        let title = event.as_ref().map(Event::title).filter(|it| !it.is_empty());
        take.meta.title = title.map_or_else(|| self.title(began), str::to_owned);
        take.meta.event_id = event.as_ref().and_then(|event| event.optional("event_id"));
        take.meta.scheduled_end = event.as_ref().and_then(|event| event.optional("end"));
        take.meta.calendar_event = value;
        take.save();
        state.current.title = Some(take.meta.title.clone());
        state.current.event_id.clone_from(&take.meta.event_id);
        state
            .current
            .scheduled_end
            .clone_from(&take.meta.scheduled_end);
        self.changed(state);
    }

    /// The recording is in another phase, or is of another meeting.
    fn changed(&self, state: &mut State) {
        let phase = state.current.phase;
        if phase == Phase::Idle {
            state.lease = None;
            state.is_chosen = false;
            state.awake = None;
        } else if state.awake.is_none() {
            state.awake = Some((self.0.parts.blocker)());
        }
        if phase == Phase::Starting {
            state.reminders = Reminders::since(self.now());
        }
        if phase != Phase::Recording {
            state.reminders.close_silence();
        }
        self.remind_end(state);
        self.publish(state);
    }

    async fn stop_and_tell(&self) {
        let is_starting = self.state().current.phase == Phase::Starting;
        let finished = self.end().await;
        if !is_starting {
            self.finished(finished).await;
        }
    }

    /// Tells the person what was kept, and gives it to the core.
    async fn finished(&self, finished: Option<Arc<Finished>>) {
        let is_broken = self.state().current.error == Some(Failure::StorageFailed);
        if is_broken {
            self.tell(
                "recording.storageFailedTitle",
                "recording.storageFailedBody",
            );
        }
        let Some(finished) = finished else {
            if !is_broken {
                self.tell("recording.emptyTitle", "recording.emptyBody");
            }
            return;
        };
        let meta = &finished.meta;
        let began = hub_js::parse_date(&meta.started_at).unwrap_or_default();
        let ended = meta.ended_at.as_deref().and_then(hub_js::parse_date);
        let lasted = ended.map_or(0, |ended| ended - began);
        let minutes = (lasted + 30_000).div_euclid(60_000).max(1);
        let folder = finished.folder.display();
        let id = &meta.id;
        self.log(&format!(
            "[recording] guardada {id} ({minutes} min) en {folder}"
        ));
        if !is_broken {
            let (title, body) = match meta.incomplete {
                true => ("recording.incompleteTitle", "recording.incompleteBody"),
                false => ("recording.savedTitle", "recording.savedBody"),
            };
            let minutes = minutes.to_string();
            let values = [("title", meta.title.as_str()), ("minutes", &minutes)];
            let body = self.0.parts.texts.text(body, &values);
            self.tell_with(&self.state(), self.say(title), body, Click::Nothing);
        }
        self.clone().deliver().await;
    }
}

impl State {
    fn is_active(&self) -> bool {
        self.current.phase != Phase::Idle
    }

    /// The calendar no longer decides which meeting it is.
    fn stop_matching(&mut self) {
        let take = self.take.as_mut();
        if let Some(take) = take.filter(|take| take.meta.match_calendar_on_save) {
            take.meta.match_calendar_on_save = false;
            take.save();
        }
    }
}
