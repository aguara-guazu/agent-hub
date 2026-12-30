//! Wakes the requests that wait for a change of policy.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Agent,
    User,
}

impl Scope {
    pub fn key(self, id: &str) -> String {
        match self {
            Self::Agent => format!("agent:{id}"),
            Self::User => format!("user:{id}"),
        }
    }
}

struct Waiter {
    keys: Vec<String>,
    wake: watch::Sender<u64>,
}

#[derive(Default)]
pub struct Bus(Mutex<Vec<Waiter>>);

/// A request that waits. It stops being told when it is dropped.
pub struct Subscription(watch::Receiver<u64>);

impl Bus {
    /// To be called before reading what is waited for: what changes from here on is not missed.
    pub fn subscribe(&self, keys: Vec<String>) -> Subscription {
        let (wake, changes) = watch::channel(0);
        let mut waiters = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        waiters.retain(|waiter| !waiter.wake.is_closed());
        waiters.push(Waiter { keys, wake });
        Subscription(changes)
    }

    pub fn publish(&self, keys: &[String]) {
        let waiters = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let concerned = waiters
            .iter()
            .filter(|waiter| waiter.keys.iter().any(|key| keys.contains(key)));
        concerned.for_each(|waiter| waiter.wake.send_modify(|count| *count += 1));
    }
}

impl Subscription {
    /// `false` when `limit` passed without a change.
    pub async fn changed(&mut self, limit: Duration) -> bool {
        let changed = tokio::time::timeout(limit, self.0.changed()).await;
        matches!(changed, Ok(Ok(())))
    }
}
