//! The turn to punch through a NAT that changes the port, by hundreds of
//! sockets or probes: one at a time and spaced out, as Node's
//! `dht._randomPunches` and `dht._lastRandomPunch` keep it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

/// The least time from the end of one to the next, as Node's
/// `randomPunchInterval`.
const INTERVAL: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Turns {
    taken: bool,
    last_ended: Option<Instant>,
}

/// The turns of one DHT node.
#[derive(Clone, Default)]
pub(crate) struct RandomPunches(Arc<Mutex<Turns>>);

impl RandomPunches {
    /// `None` while another one is on, or ended a moment ago.
    pub(crate) fn begin(&self) -> Option<RandomPunch> {
        let mut turns = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if turns.taken || turns.last_ended.is_some_and(|ended| ended.elapsed() < INTERVAL) {
            return None;
        }
        turns.taken = true;
        Some(RandomPunch {
            turns: self.clone(),
            punched: AtomicBool::new(false),
        })
    }
}

/// A turn, over when it is dropped. Only one that got to punch keeps the next
/// one waiting.
pub struct RandomPunch {
    turns: RandomPunches,
    punched: AtomicBool,
}

impl RandomPunch {
    /// Whether it sends probes: said before the first one, and taken back
    /// when there was none to send.
    pub fn punches(&self, probing: bool) {
        self.punched.store(probing, Ordering::Relaxed);
    }
}

impl Drop for RandomPunch {
    fn drop(&mut self) {
        let mut turns = self.turns.0.lock().unwrap_or_else(|e| e.into_inner());
        turns.taken = false;
        if self.punched.load(Ordering::Relaxed) {
            turns.last_ended = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn punches_go_one_at_a_time_and_spaced_out() {
        let punches = RandomPunches::default();
        let turn = punches.begin().expect("the first one goes at once");
        tokio::time::advance(INTERVAL * 2).await;
        assert!(punches.begin().is_none(), "while one is on");

        drop(turn);
        let turn = punches.begin().expect("the one before did not punch");
        turn.punches(true);
        turn.punches(false);
        drop(turn);
        let turn = punches.begin().expect("the one before had nothing to send");
        turn.punches(true);
        drop(turn);
        assert!(punches.begin().is_none(), "right after one ended");
        tokio::time::advance(INTERVAL - Duration::from_millis(1)).await;
        assert!(punches.clone().begin().is_none(), "still too soon");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(punches.clone().begin().is_some());
    }
}
