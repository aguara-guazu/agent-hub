//! `desktop/src/modules`: what the desktop does for each module of the core.

pub mod agents;
pub mod assistants;
pub mod schedules;
pub mod transcriptions;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use crate::session::{Answered, Call, Core, Method};
use crate::{BoxFuture, lock};

/// A notification of the system whose click opens a route of the interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
    /// See [`crate::navigation`].
    pub route: String,
}

pub trait Host: Core {
    /// The core runs and the app is not leaving.
    fn is_available(&self) -> bool;
    /// `false` when it could not be shown.
    fn show(&self, notice: Notice) -> bool;
}

async fn get(host: &dyn Host, path: impl Into<String>) -> Result<Answered, String> {
    let call = Call {
        path: path.into(),
        method: Method::GET,
        headers: Vec::new(),
        body: None,
    };
    host.call(call).await
}

async fn send(
    host: &dyn Host,
    method: Method,
    path: impl Into<String>,
    body: &Value,
) -> Result<Answered, String> {
    let call = Call {
        path: path.into(),
        method,
        headers: vec![("Content-Type", "application/json".to_owned())],
        body: Some(body.to_string()),
    };
    host.call(call).await
}

/// What is asked every so often. Who asks while it is being asked waits for that answer.
struct Rounds {
    every: Duration,
    ask: Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>,
    asking: tokio::sync::Mutex<()>,
    clock: Mutex<Option<JoinHandle<()>>>,
}

impl Rounds {
    fn new(
        every: Duration,
        ask: impl Fn() -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            every,
            ask: Box::new(ask),
            asking: tokio::sync::Mutex::new(()),
            clock: Mutex::new(None),
        }
    }

    async fn round(&self) {
        if let Ok(_asking) = self.asking.try_lock() {
            (self.ask)().await;
        } else {
            drop(self.asking.lock().await);
        }
    }

    /// Asks now and every so often. Again, it only asks now.
    fn start(self: &Arc<Self>) {
        let rounds = self.clone();
        tokio::spawn(async move { rounds.round().await });
        let mut clock = lock(&self.clock);
        if clock.is_some() {
            return;
        }
        let first = Instant::now() + self.every;
        let mut ticks = tokio::time::interval_at(first, self.every);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let rounds = Arc::downgrade(self);
        *clock = Some(tokio::spawn(async move {
            loop {
                ticks.tick().await;
                let Some(rounds) = rounds.upgrade() else {
                    break;
                };
                tokio::spawn(async move { rounds.round().await });
            }
        }));
    }

    fn close(&self) {
        if let Some(clock) = lock(&self.clock).take() {
            clock.abort();
        }
    }
}

impl Drop for Rounds {
    fn drop(&mut self) {
        self.close();
    }
}
