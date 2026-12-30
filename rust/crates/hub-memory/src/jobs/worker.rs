//! The loop that keeps the queue moving. It sleeps until the next instant of interest or until
//! something changes, and looks again every ten minutes in case it missed one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_js::{JsValue, iso_string};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep};

use super::runner::Runner;
use crate::cancel::{Cancel, CancelHandle};
use crate::data::{js, object, truthy};
use crate::error::Result;
use crate::module::Job;

const MAX_PARALLEL: usize = 10;
const RECOVERY_MS: i64 = 600_000;
const MIN_WAIT_MS: i64 = 1_000;
const AFTER_ERROR_MS: i64 = 10_000;
/// A computer that sleeps stops the timers and not the clock: long waits look at it this often.
const CLOCK_CHECK: Duration = Duration::from_secs(60);
/// They write what a shared project publishes.
const SHARED: [&str; 10] = [
    "process",
    "describe_source",
    "tidy_memory",
    "dedupe_people",
    "sync",
    "gmail",
    "google_document",
    "google_repair",
    "media",
    "recording",
];

/// Counts the changes that may have left something to do. One made while the loop works is not
/// lost: it compares the count before it sleeps.
pub struct Wake(watch::Sender<u64>);

impl Default for Wake {
    fn default() -> Self {
        Self(watch::Sender::new(0))
    }
}

impl Wake {
    pub fn kick(&self) {
        self.0.send_modify(|count| *count += 1);
    }

    pub(crate) fn count(&self) -> u64 {
        *self.0.borrow()
    }

    async fn moved_from(&self, count: u64) {
        let mut changes = self.0.subscribe();
        // It only fails without a sender, and this is one.
        let _ = changes.wait_for(|now| *now != count).await;
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Times {
    next_wake: Option<i64>,
    last_schedule: Option<i64>,
    last_claim: Option<i64>,
    last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: &'static str,
    pub running: usize,
    pub generation: u64,
    times: Times,
}

impl Status {
    pub fn last_error(&self) -> Option<&str> {
        self.times.last_error.as_deref()
    }

    pub fn json(&self) -> JsValue {
        let at = |at: Option<i64>| at.and_then(iso_string).map_or(JsValue::Null, js);
        let error = self.times.last_error.as_deref();
        object([
            ("state", js(self.state)),
            ("running_jobs", JsValue::Number(self.running as f64)),
            ("generation", JsValue::Number(self.generation as f64)),
            ("next_wake_at", at(self.times.next_wake)),
            ("last_schedule_at", at(self.times.last_schedule)),
            ("last_claim_at", at(self.times.last_claim)),
            ("last_error", error.map_or(JsValue::Null, js)),
        ])
    }
}

struct Shared {
    runner: Runner,
    wake: Arc<Wake>,
    running: AtomicUsize,
    times: Mutex<Times>,
}

pub struct Worker {
    shared: Arc<Shared>,
    stop: CancelHandle,
    stopping: Cancel,
    task: Mutex<Option<JoinHandle<()>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Worker {
    /// `wake` is kicked by whoever changes what the queue looks at.
    pub fn new(runner: Runner, wake: Arc<Wake>) -> Self {
        let (stop, stopping) = Cancel::pair();
        Self {
            shared: Arc::new(Shared {
                runner,
                wake,
                running: AtomicUsize::new(0),
                times: Mutex::default(),
            }),
            stop,
            stopping,
            task: Mutex::default(),
        }
    }

    pub fn start(&self) {
        let mut task = locked(&self.task);
        if task.is_none() && !self.stopping.is_cancelled() {
            let work = Loop::new(self.shared.clone(), self.stopping.clone());
            *task = Some(tokio::spawn(work.run()));
        }
    }

    /// Cuts the jobs of the modules that were turned off, and looks for the ones that can run now.
    pub fn refresh_modules(&self) {
        self.shared.runner.refresh_modules();
        self.shared.wake.kick();
    }

    pub fn status(&self) -> Status {
        let running = self.shared.running.load(Ordering::SeqCst);
        let state = if self.stopping.is_cancelled() {
            "stopped"
        } else if locked(&self.task).is_none() {
            "starting"
        } else if running > 0 {
            "running"
        } else {
            "idle"
        };
        Status {
            state,
            running,
            generation: self.shared.wake.count(),
            times: locked(&self.shared.times).clone(),
        }
    }

    /// Asks the running jobs to leave and waits for them.
    pub async fn stop(&self) {
        self.stop.cancel();
        let task = locked(&self.task).take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

struct Loop {
    shared: Arc<Shared>,
    stopping: Cancel,
    /// Count of [`Wake`] the last schedule answered to.
    seen: Option<u64>,
    schedule_at: i64,
    lease_at: Option<i64>,
    jobs: JoinSet<()>,
}

impl Loop {
    fn new(shared: Arc<Shared>, stopping: Cancel) -> Self {
        Self {
            shared,
            stopping,
            seen: None,
            schedule_at: 0,
            lease_at: None,
            jobs: JoinSet::new(),
        }
    }

    fn now(&self) -> i64 {
        self.shared.runner.context().clock.now_ms()
    }

    /// The interface follows the state of the queue.
    fn status_changed(&self) {
        let signals = &self.shared.runner.context().signals;
        signals.changed("memory-status");
    }

    async fn run(mut self) {
        while !self.stopping.is_cancelled() {
            match self.turn().await {
                Ok(None) => {}
                Ok(Some(wait)) => self.sleep(wait, self.seen).await,
                Err(error) => {
                    let error = Some(error.to_string());
                    let last = {
                        let mut times = locked(&self.shared.times);
                        std::mem::replace(&mut times.last_error, error.clone())
                    };
                    if last != error {
                        self.status_changed();
                    }
                    self.sleep(AFTER_ERROR_MS, None).await;
                }
            }
        }
        while self.jobs.join_next().await.is_some() {}
    }

    /// Schedules, claims what fits and answers how long to sleep; `None` when there is more to do.
    async fn turn(&mut self) -> Result<Option<i64>> {
        while self.jobs.try_join_next().is_some() {}
        let shared = self.shared.clone();
        let runner = &shared.runner;
        let (now, count) = (self.now(), self.shared.wake.count());
        let lease_expired = self.lease_at.is_some_and(|at| now >= at);
        if self.seen != Some(count) || now >= self.schedule_at || lease_expired {
            self.seen = Some(count);
            self.lease_at = None;
            let next = runner.schedule().await?;
            let recovered = {
                let mut times = locked(&self.shared.times);
                times.last_schedule = Some(self.now());
                times.last_error.take().is_some()
            };
            if recovered {
                self.status_changed();
            }
            let recovery = now + RECOVERY_MS;
            self.schedule_at = next.map_or(recovery, |next| next.min(recovery));
        }
        while !self.stopping.is_cancelled()
            && self.shared.running.load(Ordering::SeqCst) < MAX_PARALLEL
        {
            let Some(job) = runner.claim().await? else {
                break;
            };
            if self.stopping.is_cancelled() {
                runner.requeue(&job).await?;
                break;
            }
            locked(&self.shared.times).last_claim = Some(self.now());
            self.begin(job);
        }
        if self.stopping.is_cancelled() || self.seen != Some(self.shared.wake.count()) {
            return Ok(None);
        }
        let now = self.now();
        let (job_at, lease_at) = runner.next().await?;
        self.lease_at = lease_at;
        let left = |at: Option<i64>| at.map_or(RECOVERY_MS, |at| (at - now).max(0));
        if left(lease_at) == 0 {
            return Ok(Some(0));
        }
        // A job that could run and was not claimed waits for another one, whose end wakes this.
        let wait = left(Some(self.schedule_at))
            .min(left(job_at))
            .min(left(lease_at))
            .min(RECOVERY_MS);
        Ok(Some(wait.max(MIN_WAIT_MS)))
    }

    fn begin(&mut self, job: Job) {
        let running = Running::new(self.shared.clone(), &job);
        let stopping = self.stopping.clone();
        self.jobs.spawn(async move {
            // A failure here is one of the database: the lease expires and the job goes back.
            let _ = running.shared.runner.run(&job, &stopping).await;
        });
    }

    /// Until `ms` pass or the service closes, and with `seen`, until something changes.
    async fn sleep(&self, ms: i64, seen: Option<u64>) {
        let (start, until) = (Instant::now(), self.now() + ms);
        let limit = Duration::from_millis(ms.unsigned_abs());
        locked(&self.shared.times).next_wake = Some(until);
        let moved = async {
            match seen {
                Some(seen) => self.shared.wake.moved_from(seen).await,
                None => std::future::pending().await,
            }
        };
        let passed = async {
            while self.now() < until && start.elapsed() < limit {
                let left = Duration::from_millis((until - self.now()).unsigned_abs());
                sleep(left.min(CLOCK_CHECK)).await;
            }
        };
        tokio::select! {
            () = self.stopping.cancelled() => {}
            () = moved => {}
            () = passed => {}
        }
        locked(&self.shared.times).next_wake = None;
    }
}

/// The place of a job among the ones in course, given back however it ends.
struct Running {
    shared: Arc<Shared>,
    publishes: bool,
}

impl Running {
    fn new(shared: Arc<Shared>, job: &Job) -> Self {
        shared.running.fetch_add(1, Ordering::SeqCst);
        let index_only = truthy(job.payload.get("index_only"));
        Self {
            shared,
            publishes: SHARED.contains(&job.kind.as_str()) && !index_only,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shared.running.fetch_sub(1, Ordering::SeqCst);
        // It may have left sources, entities or cursors that the schedule has to see.
        self.shared.wake.kick();
        let signals = &self.shared.runner.context().signals;
        signals.changed("memory-status");
        if self.publishes {
            signals.sharing_dirty();
        }
    }
}
