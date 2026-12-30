//! Connections the server side accepted and has not finished setting up.

use std::collections::VecDeque;

use tokio::task::AbortHandle;

/// What giving up a setup has to stop.
pub(crate) enum Stage {
    /// A staged passive holepunch, by its id in the swarm's `connects`.
    Punching(u64),
    /// The task connecting the stream.
    Connecting(AbortHandle),
}

pub(crate) struct ServerSetup {
    pub id: u64,
    pub peer: [u8; 32],
    pub stage: Stage,
}

/// Setups in the order they started, at most `limit` of them. They take no
/// `max_peers` slot: a remote that never finishes its setup holds nothing but
/// its place here, and loses it to a newer one.
pub(crate) struct ServerSetups {
    limit: usize,
    next_id: u64,
    running: VecDeque<ServerSetup>,
}

impl ServerSetups {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            next_id: 0,
            running: VecDeque::new(),
        }
    }

    pub fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Track `setup`, returning the oldest one if it no longer fits, for the
    /// caller to give up.
    #[must_use]
    pub fn add(&mut self, setup: ServerSetup) -> Option<ServerSetup> {
        self.running.push_back(setup);
        if self.running.len() > self.limit {
            self.running.pop_front()
        } else {
            None
        }
    }

    /// Change what giving up the setup `id` stops, keeping its age.
    pub fn advance(&mut self, id: u64, stage: Stage) {
        if let Some(setup) = self.running.iter_mut().find(|setup| setup.id == id) {
            setup.stage = stage;
        }
    }

    pub fn finish(&mut self, id: u64) {
        self.running.retain(|setup| setup.id != id);
    }

    pub fn contains(&self, peer: &[u8; 32]) -> bool {
        self.running.iter().any(|setup| &setup.peer == peer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(id: u64) -> ServerSetup {
        ServerSetup {
            id,
            peer: [id as u8; 32],
            stage: Stage::Punching(id),
        }
    }

    #[test]
    fn the_oldest_gives_way_past_the_limit() {
        let mut setups = ServerSetups::new(2);
        assert!(setups.add(setup(1)).is_none());
        assert!(setups.add(setup(2)).is_none());
        assert_eq!(setups.add(setup(3)).map(|setup| setup.id), Some(1));
        assert!(!setups.contains(&[1; 32]));
        setups.finish(2);
        assert!(setups.add(setup(4)).is_none());
        assert!(setups.contains(&[3; 32]) && setups.contains(&[4; 32]));
    }
}
