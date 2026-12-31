//! `keep-awake.ts`: the computer does not sleep by itself while something scheduled runs. Closing the
//! lid does put it to sleep.
//!
//! Each run has its own limit: if the core stops telling, or dies, the computer sleeps again.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;

use super::feed::ActiveRun;
use crate::lock;

/// Without a deadline.
const LIMIT: i64 = 20 * 60_000;
const MARGIN: i64 = 120_000;
const CEILING: i64 = 2 * 3_600_000;

/// Keeps the computer awake until what it gives is dropped. The screen may turn off.
pub type Blocker = Arc<dyn Fn() -> Box<dyn Any + Send> + Send + Sync>;

#[derive(Default)]
struct Held {
    runs: HashMap<String, JoinHandle<()>>,
    /// Their limit passed while the core still names them: they are not taken again.
    expired: HashSet<String>,
    blocker: Option<Box<dyn Any + Send>>,
}

impl Held {
    fn release(&mut self, run: &str) {
        if let Some(limit) = self.runs.remove(run) {
            limit.abort();
        }
        if self.runs.is_empty() {
            self.blocker = None;
        }
    }
}

pub struct KeepAwake {
    blocker: Blocker,
    held: Arc<Mutex<Held>>,
}

/// A run does not outlive its deadline, so the computer waits until then and a little more.
fn limit_for(deadline: Option<&str>, now: i64) -> Duration {
    let deadline = deadline.and_then(hub_js::parse_date);
    let limit = deadline.map_or(LIMIT, |deadline| {
        (deadline - now + MARGIN).clamp(MARGIN, CEILING)
    });
    Duration::from_millis(limit.unsigned_abs())
}

impl KeepAwake {
    pub fn new(blocker: Blocker) -> Self {
        Self {
            blocker,
            held: Arc::default(),
        }
    }

    /// Takes the runs that are new and leaves the ones that ended. One that goes on does not renew
    /// its limit.
    pub fn sync(&self, runs: &[ActiveRun], now: i64) {
        let named: HashSet<&str> = runs.iter().map(|run| run.run_id.as_str()).collect();
        let mut held = lock(&self.held);
        let ended = held.runs.keys().filter(|run| !named.contains(run.as_str()));
        for run in ended.cloned().collect::<Vec<_>>() {
            held.release(&run);
        }
        held.expired.retain(|run| named.contains(run.as_str()));
        for run in runs {
            let id = &run.run_id;
            if held.runs.contains_key(id) || held.expired.contains(id) {
                continue;
            }
            let limit = limit_for(run.deadline_at.as_deref(), now);
            let (state, run) = (Arc::downgrade(&self.held), id.clone());
            let limit = tokio::spawn(async move {
                tokio::time::sleep(limit).await;
                if let Some(held) = state.upgrade() {
                    let mut held = lock(&held);
                    held.release(&run);
                    held.expired.insert(run);
                }
            });
            held.runs.insert(id.clone(), limit);
            if held.blocker.is_none() {
                held.blocker = Some((self.blocker)());
            }
        }
    }

    pub fn clear(&self) {
        let mut held = lock(&self.held);
        for (_, limit) in held.runs.drain() {
            limit.abort();
        }
        held.expired.clear();
        held.blocker = None;
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.clear();
    }
}
