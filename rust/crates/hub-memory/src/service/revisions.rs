//! What changed, for the interface that waits for it with a long poll.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::sync::watch;

/// Beyond these the interface reads everything again.
const KEPT: usize = 500;
const EVERYTHING: [&str; 6] = [
    "memory",
    "memory-status",
    "local-overview",
    "schedules",
    "schedule-runs",
    "automations",
];

struct Changes {
    current: u64,
    latest: VecDeque<(u64, &'static str)>,
}

pub struct Revisions(watch::Sender<Changes>);

impl Default for Revisions {
    fn default() -> Self {
        Self(watch::Sender::new(Changes {
            current: 1,
            latest: VecDeque::new(),
        }))
    }
}

impl Revisions {
    pub fn note(&self, resource: &'static str) {
        self.0.send_modify(|changes| {
            changes.current += 1;
            changes.latest.push_back((changes.current, resource));
            if changes.latest.len() > KEPT {
                changes.latest.pop_front();
            }
        });
    }

    /// Each resource once, in the order they changed after `since`.
    pub fn since(&self, since: u64) -> Vec<&'static str> {
        let changes = self.0.borrow();
        let oldest = changes.latest.front().map(|(revision, _)| *revision);
        let oldest = oldest.unwrap_or(changes.current + 1);
        if since != 0 && since < oldest - 1 {
            return EVERYTHING.to_vec();
        }
        let mut resources = Vec::new();
        for (revision, resource) in &changes.latest {
            if *revision > since && !resources.contains(resource) {
                resources.push(*resource);
            }
        }
        resources
    }

    /// The current revision, once it is no longer `since` or `limit` passed. Zero does not wait.
    pub async fn wait(&self, since: u64, limit: Duration) -> u64 {
        if since != 0 {
            let mut changes = self.0.subscribe();
            let moved = changes.wait_for(|changes| changes.current != since);
            let _ = tokio::time::timeout(limit, moved).await;
        }
        self.0.borrow().current
    }
}
