//! `silent-updates.ts`: background updates, which never ask for anything nor bring a window up.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::updater::{CHECK_INTERVAL, Downloaded, Status};
use crate::{BoxFuture, Error, lock};

const TRIGGER_MIN_INTERVAL: Duration = Duration::from_secs(60);
/// The gate of the core is evaluated again this often while the update waits.
const GATE_RETRY: Duration = Duration::from_secs(15);
const LONGEST_DELAY: Duration = Duration::from_secs(15 * 60);

/// What applying a downloaded update came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Done,
    Waiting,
    /// Waits for the bridges of other programs to end.
    Bridges,
}

pub trait Updates: Send + Sync {
    fn check(&self) -> BoxFuture<'_, Result<Status, Error>>;
    fn apply<'a>(&'a self, update: &'a mut Downloaded) -> BoxFuture<'a, Result<Applied, Error>>;
    /// The switch of Settings; off, nothing is looked up nor applied.
    fn enabled(&self) -> Result<bool, Error> {
        Ok(true)
    }
    fn log(&self, line: &str);
}

struct Pass {
    pending: Option<Box<Downloaded>>,
    bridge_delay: Duration,
    failures: u32,
}

struct Inner {
    updates: Arc<dyn Updates>,
    pass: tokio::sync::Mutex<Pass>,
    stopped: AtomicBool,
    last_trigger: Mutex<Option<Instant>>,
    timer: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct SilentUpdates {
    inner: Arc<Inner>,
}

impl SilentUpdates {
    pub fn new(updates: Arc<dyn Updates>) -> Self {
        Self {
            inner: Arc::new(Inner {
                updates,
                pass: tokio::sync::Mutex::new(Pass {
                    pending: None,
                    bridge_delay: GATE_RETRY,
                    failures: 0,
                }),
                stopped: AtomicBool::new(false),
                last_trigger: Mutex::new(None),
                timer: Mutex::new(None),
            }),
        }
    }

    pub fn start(&self) {
        let this = self.clone();
        tokio::spawn(async move { this.run().await });
    }

    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::Release);
        self.cancel_timer();
    }

    fn stopped(&self) -> bool {
        self.inner.stopped.load(Ordering::Acquire)
    }

    fn cancel_timer(&self) {
        if let Some(timer) = lock(&self.inner.timer).take() {
            timer.abort();
        }
    }

    /// Brings a check forward, at most once a minute; what it finds is verified as always.
    pub fn trigger(&self, reason: &str) {
        let now = Instant::now();
        {
            let mut last = lock(&self.inner.last_trigger);
            let recent = last.is_some_and(|at| now.duration_since(at) < TRIGGER_MIN_INTERVAL);
            if self.stopped() || self.inner.pass.try_lock().is_err() || recent {
                return;
            }
            *last = Some(now);
        }
        self.inner
            .updates
            .log(&format!("verificación anticipada ({reason})"));
        self.start();
    }

    /// One pass; who asks while one runs waits for it.
    pub async fn run(&self) {
        let Ok(mut pass) = self.inner.pass.try_lock() else {
            drop(self.inner.pass.lock().await);
            return;
        };
        if self.stopped() {
            return;
        }
        self.cancel_timer();
        if let Some(delay) = self.update(&mut pass).await {
            self.schedule(delay);
        }
    }

    fn schedule(&self, delay: Duration) {
        if self.stopped() {
            return;
        }
        let this = self.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            // Its own task, so that cancelling the timer never cuts a pass short.
            this.start();
        });
        if let Some(previous) = lock(&self.inner.timer).replace(timer) {
            previous.abort();
        }
    }

    /// Returns how long until the next pass, if there is one.
    async fn update(&self, pass: &mut Pass) -> Option<Duration> {
        match self.attempt(pass).await {
            Ok(delay) => delay,
            Err(error) => {
                pass.pending = None;
                self.inner.updates.log(&error.to_string());
                let doubled = 2_u32.pow(pass.failures.min(4));
                pass.failures = pass.failures.saturating_add(1);
                Some(LONGEST_DELAY.min(Duration::from_secs(60) * doubled))
            }
        }
    }

    async fn attempt(&self, pass: &mut Pass) -> Result<Option<Duration>, Error> {
        let updates = &self.inner.updates;
        if !updates.enabled()? {
            pass.pending = None;
            return Ok(None);
        }
        if pass.pending.is_none() {
            pass.bridge_delay = GATE_RETRY;
            let status = updates.check().await?;
            if self.stopped() {
                return Ok(None);
            }
            match status {
                Status::Failed { error, .. } => return Err(Error::Update(error)),
                Status::Disabled => return Ok(None),
                Status::Downloaded(update) => pass.pending = Some(update),
                other => {
                    if let Status::Available { version, .. } = other {
                        updates.log(&format!(
                            "v{version}: este formato requiere instalación externa"
                        ));
                    }
                    pass.failures = 0;
                    return Ok(Some(CHECK_INTERVAL));
                }
            }
        }
        if self.stopped() {
            return Ok(None);
        }
        let Some(update) = pass.pending.as_deref_mut() else {
            return Ok(None);
        };
        // The download is kept while waiting.
        match updates.apply(update).await? {
            Applied::Bridges => {
                let delay = pass.bridge_delay;
                pass.bridge_delay = (delay * 2).min(LONGEST_DELAY);
                Ok(Some(delay))
            }
            Applied::Waiting => {
                pass.bridge_delay = GATE_RETRY;
                Ok(Some(GATE_RETRY))
            }
            Applied::Done => {
                pass.bridge_delay = GATE_RETRY;
                pass.pending = None;
                pass.failures = 0;
                Ok(None)
            }
        }
    }
}

/// Whether a launch with these arguments stays without a window.
pub fn hidden_update_launch(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--hidden" || arg == "--updated")
}

/// The arguments with which the updated app is opened again.
pub fn update_relaunch_args(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|arg| *arg != "--hidden" && *arg != "--updated")
        .cloned()
        .chain(["--hidden".to_owned(), "--updated".to_owned()])
        .collect()
}
