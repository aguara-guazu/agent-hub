//! `update-hint.ts`: listens to the hints of update that other hubs leave at the core, one long
//! poll at a time.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::task::JoinHandle;

use crate::{BoxFuture, lock};

const BASE_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY_MS: u64 = 30_000;
/// A repeated hint does not become a tight loop.
const AFTER_HINT: Duration = Duration::from_secs(1);
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

pub struct Answer {
    pub status: u16,
    pub body: String,
}

pub trait Hints: Send + Sync {
    /// A request to `update-hint` with this query, which the core holds for about 25 s. Dropping
    /// it aborts the request.
    fn open(&self, query: String) -> BoxFuture<'_, Result<Answer, String>>;
    /// Another hub announced something: it only brings the check forward.
    fn on_hint(&self);
    /// `false` while the core is not ready or the app is closing.
    fn ready(&self) -> bool;
    /// Between 0 and 1, to spread the retries.
    fn random(&self) -> f64 {
        let mut bytes = [0; 4];
        let _ = getrandom::fill(&mut bytes);
        f64::from(u32::from_le_bytes(bytes)) / (f64::from(u32::MAX) + 1.0)
    }
}

pub struct UpdateHintListener {
    hints: Arc<dyn Hints>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// The last generation seen; hints before it are not repeated. `None` until the first read.
    after: Arc<Mutex<Option<u64>>>,
}

impl UpdateHintListener {
    pub fn new(hints: Arc<dyn Hints>) -> Self {
        Self {
            hints,
            task: Mutex::new(None),
            after: Arc::new(Mutex::new(None)),
        }
    }

    pub fn start(&self) {
        let mut task = lock(&self.task);
        if task.is_none() {
            *task = Some(tokio::spawn(listen(self.hints.clone(), self.after.clone())));
        }
    }

    pub fn stop(&self) {
        if let Some(task) = lock(&self.task).take() {
            task.abort();
        }
    }
}

impl Drop for UpdateHintListener {
    fn drop(&mut self) {
        self.stop();
    }
}

fn backoff(failures: &mut u32, random: f64) -> Duration {
    let base = MAX_DELAY_MS.min(1_000 << (*failures).min(5));
    *failures = failures.saturating_add(1);
    #[allow(clippy::cast_precision_loss)]
    let half = base as f64 / 2.0;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let delay = (half + random * half).round() as u64;
    Duration::from_millis(delay)
}

/// The generation of an answer, when it is a safe integer that is not negative.
fn generation(body: &str) -> Option<u64> {
    let body: Value = serde_json::from_str(body).ok()?;
    let found = body.get("generation")?.as_f64()?;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    (found.fract() == 0.0 && found >= 0.0 && found <= MAX_SAFE_INTEGER as f64)
        .then_some(found as u64)
}

/// First a read without waiting, then `after=<generation>&wait=25000` in a loop.
async fn listen(hints: Arc<dyn Hints>, after: Arc<Mutex<Option<u64>>>) {
    let mut failures = 0;
    loop {
        if !hints.ready() {
            tokio::time::sleep(BASE_DELAY * 2).await;
            continue;
        }
        let previous = *lock(&after);
        let query = previous.map_or_else(
            || "wait=0".to_owned(),
            |after| format!("after={after}&wait=25000"),
        );
        let answer = hints.open(query).await;
        match answer {
            Ok(answer) if answer.status == 204 => {
                failures = 0;
                lock(&after).get_or_insert(0);
            }
            Ok(answer) if (200..300).contains(&answer.status) => {
                failures = 0;
                let Some(found) = generation(&answer.body) else {
                    tokio::time::sleep(backoff(&mut failures, hints.random())).await;
                    continue;
                };
                *lock(&after) = Some(found);
                // The first read only sets the starting point.
                if previous.is_some_and(|previous| found > previous) {
                    hints.on_hint();
                }
                tokio::time::sleep(AFTER_HINT).await;
            }
            Ok(_) | Err(_) => {
                tokio::time::sleep(backoff(&mut failures, hints.random())).await;
            }
        }
    }
}
