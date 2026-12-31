//! `modules/schedules/desktop.ts`: tells what was scheduled and what is ready, keeps the computer
//! awake meanwhile, and tells the clock of the core that the computer woke up.

pub mod awake;
pub mod feed;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::task::JoinHandle;

use self::awake::{Blocker, KeepAwake};
use self::feed::{Cursor, Event, Feed};
use super::{Host, Rounds, get};
use crate::autostart_offer::AutostartOffer;
use crate::i18n::Texts;
use crate::session::{Call, Method};
use crate::{Clock, lock};

const EVERY: Duration = Duration::from_secs(10);
/// From the first change: an agent schedules several things together.
const TOGETHER: Duration = Duration::from_secs(15);
/// The network comes back a few seconds after the computer.
const SETTLE: Duration = Duration::from_secs(3);

/// `GET /api/automations`. Without an answer, all of them are on.
#[derive(Clone, Copy)]
struct Preferences {
    automations: bool,
    schedules: bool,
    deliveries: bool,
    awake: bool,
}

impl Preferences {
    fn of(value: &Value) -> Self {
        let on = |key: &str| {
            let value = value.get(key);
            value.is_none_or(|value| !matches!(value, Value::Null | Value::Bool(false)))
        };
        Self {
            automations: on("automations_enabled"),
            schedules: on("notify_schedule_created"),
            deliveries: on("notify_delivery"),
            awake: on("keep_awake"),
        }
    }
}

pub struct Parts {
    pub host: Arc<dyn Host>,
    pub texts: Arc<Texts>,
    pub blocker: Blocker,
    /// `None` in an isolated copy, which does not touch how the computer starts.
    pub offer: Option<Arc<AutostartOffer>>,
    pub now: Clock,
}

struct Reader {
    parts: Parts,
    awake: KeepAwake,
    cursor: Mutex<Cursor>,
    /// `None` until they are read once: until then the computer is not kept awake.
    preferences: Mutex<Option<Preferences>>,
    changed: Mutex<Vec<Event>>,
    telling: Mutex<Option<JoinHandle<()>>>,
}

pub struct Schedules {
    reader: Arc<Reader>,
    rounds: Arc<Rounds>,
    waking: Mutex<Option<JoinHandle<()>>>,
}

fn stop(task: &Mutex<Option<JoinHandle<()>>>) {
    if let Some(task) = lock(task).take() {
        task.abort();
    }
}

impl Schedules {
    pub fn new(parts: Parts) -> Self {
        let reader = Arc::new(Reader {
            awake: KeepAwake::new(parts.blocker.clone()),
            parts,
            cursor: Mutex::default(),
            preferences: Mutex::default(),
            changed: Mutex::default(),
            telling: Mutex::default(),
        });
        let asked = reader.clone();
        let rounds = Rounds::new(EVERY, move || {
            let reader = asked.clone();
            Box::pin(async move {
                if reader.parts.host.is_available() {
                    reader.read().await;
                }
            })
        });
        Self {
            reader,
            rounds: Arc::new(rounds),
            waking: Mutex::default(),
        }
    }

    pub fn start(&self) {
        self.rounds.start();
    }

    /// The computer woke up or its screen was unlocked, which often come together: the core looks once
    /// at what is due.
    pub fn wake(&self) {
        stop(&self.waking);
        let (reader, rounds) = (self.reader.clone(), self.rounds.clone());
        let waking = tokio::spawn(async move {
            tokio::time::sleep(SETTLE).await;
            // No longer to be stopped, once the core is asked.
            tokio::spawn(async move {
                let call = Call {
                    path: "/api/memory/schedules/kick".to_owned(),
                    method: Method::POST,
                    headers: Vec::new(),
                    body: None,
                };
                if reader.parts.host.call(call).await.is_ok() {
                    rounds.round().await;
                }
            });
        });
        *lock(&self.waking) = Some(waking);
    }

    pub fn close(&self) {
        self.rounds.close();
        self.reader.awake.clear();
        stop(&self.waking);
        stop(&self.reader.telling);
        lock(&self.reader.changed).clear();
    }
}

impl Drop for Schedules {
    fn drop(&mut self) {
        self.close();
    }
}

impl Reader {
    /// `None` when the core did not answer well; the next round reads from the same place.
    async fn read(self: &Arc<Self>) -> Option<()> {
        let host = &*self.parts.host;
        // Without the core the last ones known stay.
        let answered = get(host, "/api/automations").await.ok();
        let known = answered.filter(|answered| answered.ok());
        if let Some(value) = known.and_then(|known| serde_json::from_str(&known.body).ok()) {
            *lock(&self.preferences) = Some(Preferences::of(&value));
        }
        let path = lock(&self.cursor).path();
        let answered = get(host, path)
            .await
            .ok()
            .filter(|answered| answered.ok())?;
        let feed: Feed = serde_json::from_str(&answered.body).ok()?;
        let (events, runs) = lock(&self.cursor).take(feed);
        let known = *lock(&self.preferences);
        let preferences = known.unwrap_or_else(|| Preferences::of(&Value::Null));
        if !events.is_empty() {
            self.tell(events, preferences);
        }
        if known.is_some() && preferences.automations && preferences.awake {
            self.awake.sync(&runs, (self.parts.now)());
        } else {
            self.awake.clear();
        }
        Some(())
    }

    fn tell(self: &Arc<Self>, events: Vec<Event>, preferences: Preferences) {
        let ready = events.iter();
        let ready = ready.filter(|_| preferences.deliveries);
        let ready: Vec<_> = ready
            .filter_map(|event| feed::delivery(event, &self.parts.texts))
            .collect();
        if preferences.schedules {
            let changed = events.iter().filter(|event| feed::change(event).is_some());
            self.gather(changed.cloned());
        }
        for notice in ready {
            self.parts.host.show(notice);
        }
        if let Some(offer) = self.parts.offer.clone() {
            tokio::spawn(async move { offer.consider(&events).await });
        }
    }

    fn gather(self: &Arc<Self>, events: impl Iterator<Item = Event>) {
        let mut changed = lock(&self.changed);
        changed.extend(events);
        let mut telling = lock(&self.telling);
        if changed.is_empty() || telling.is_some() {
            return;
        }
        let reader = Arc::downgrade(self);
        *telling = Some(tokio::spawn(async move {
            tokio::time::sleep(TOGETHER).await;
            let Some(reader) = reader.upgrade() else {
                return;
            };
            let changed = {
                let mut changed = lock(&reader.changed);
                *lock(&reader.telling) = None;
                std::mem::take(&mut *changed)
            };
            if let Some(notice) = feed::changes(&changed, &reader.parts.texts) {
                reader.parts.host.show(notice);
            }
        }));
    }
}
