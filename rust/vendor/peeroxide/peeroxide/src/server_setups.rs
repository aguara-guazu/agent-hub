//! Connections the server side accepted and has not finished setting up.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::net::Ipv4Addr;

use tokio::task::AbortHandle;

/// What giving up a setup has to stop.
pub(crate) enum Stage {
    /// A staged passive holepunch, by its id in the swarm's `connects`.
    Punching(u64),
    /// The task connecting the stream.
    Connecting(AbortHandle),
}

/// Where a handshake came from.
#[derive(Clone, Copy)]
pub(crate) struct Origin {
    /// Source of the datagram: the client, or the node that relayed for it.
    pub sender: Ipv4Addr,
    /// Address of the client as the handshake states it. A sender that is not
    /// a relay can write any value here.
    pub claimed: Ipv4Addr,
}

pub(crate) struct ServerSetup {
    pub id: u64,
    pub peer: [u8; 32],
    pub origin: Origin,
    pub stage: Stage,
}

/// Setup ids by address. The addresses are kept ordered by how many they hold
/// and, among equals, by how old their oldest is.
#[derive(Default)]
struct Ranking {
    held: HashMap<Ipv4Addr, BTreeSet<u64>>,
    order: BTreeSet<(usize, Reverse<u64>, Ipv4Addr)>,
}

impl Ranking {
    fn change(&mut self, address: Ipv4Addr, change: impl FnOnce(&mut BTreeSet<u64>)) {
        let ids = self.held.entry(address).or_default();
        if let Some(&oldest) = ids.first() {
            self.order.remove(&(ids.len(), Reverse(oldest), address));
        }
        change(ids);
        match ids.first() {
            Some(&oldest) => {
                self.order.insert((ids.len(), Reverse(oldest), address));
            }
            None => {
                self.held.remove(&address);
            }
        }
    }

    /// The address holding the most, with its oldest id.
    fn crowded(&self) -> Option<(Ipv4Addr, u64)> {
        let (_, Reverse(oldest), address) = self.order.last()?;
        Some((*address, *oldest))
    }
}

/// At most `limit` setups. They take no `max_peers` slot: a remote that never
/// finishes its setup holds nothing but its place here.
///
/// Past the limit, the sender with the most setups loses one: the oldest of the
/// client address it states most often. Ids grow in the order of the calls to
/// [`Self::add`], and no operation walks the whole table.
pub(crate) struct ServerSetups {
    limit: usize,
    next_id: u64,
    running: HashMap<u64, ServerSetup>,
    peers: HashMap<[u8; 32], usize>,
    senders: Ranking,
    claims: HashMap<Ipv4Addr, Ranking>,
}

impl ServerSetups {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            next_id: 0,
            running: HashMap::new(),
            peers: HashMap::new(),
            senders: Ranking::default(),
            claims: HashMap::new(),
        }
    }

    pub fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Track `setup`, returning the one that no longer fits, for the caller to
    /// give up.
    #[must_use]
    pub fn add(&mut self, setup: ServerSetup) -> Option<ServerSetup> {
        let (id, Origin { sender, claimed }) = (setup.id, setup.origin);
        *self.peers.entry(setup.peer).or_default() += 1;
        self.senders.change(sender, |ids| {
            ids.insert(id);
        });
        self.claims
            .entry(sender)
            .or_default()
            .change(claimed, |ids| {
                ids.insert(id);
            });
        self.running.insert(id, setup);
        if self.running.len() <= self.limit {
            return None;
        }
        let (crowded, _) = self.senders.crowded()?;
        let (_, oldest) = self.claims.get(&crowded)?.crowded()?;
        self.remove(oldest)
    }

    /// Change what giving up the setup `id` stops, keeping its age.
    pub fn advance(&mut self, id: u64, stage: Stage) {
        if let Some(setup) = self.running.get_mut(&id) {
            setup.stage = stage;
        }
    }

    pub fn finish(&mut self, id: u64) {
        self.remove(id);
    }

    pub fn contains(&self, peer: &[u8; 32]) -> bool {
        self.peers.contains_key(peer)
    }

    fn remove(&mut self, id: u64) -> Option<ServerSetup> {
        let setup = self.running.remove(&id)?;
        let Origin { sender, claimed } = setup.origin;
        if let Some(count) = self.peers.get_mut(&setup.peer) {
            *count -= 1;
            if *count == 0 {
                self.peers.remove(&setup.peer);
            }
        }
        self.senders.change(sender, |ids| {
            ids.remove(&id);
        });
        if let Some(claims) = self.claims.get_mut(&sender) {
            claims.change(claimed, |ids| {
                ids.remove(&id);
            });
            if claims.held.is_empty() {
                self.claims.remove(&sender);
            }
        }
        Some(setup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from(id: u64, sender: u8, claimed: u8) -> ServerSetup {
        ServerSetup {
            id,
            peer: [id as u8; 32],
            origin: Origin {
                sender: Ipv4Addr::new(10, 0, 0, sender),
                claimed: Ipv4Addr::new(10, 0, 1, claimed),
            },
            stage: Stage::Punching(id),
        }
    }

    fn given_up(setups: &mut ServerSetups, setup: ServerSetup) -> Option<u64> {
        setups.add(setup).map(|setup| setup.id)
    }

    #[test]
    fn the_oldest_gives_way_past_the_limit() {
        let mut setups = ServerSetups::new(2);
        assert!(setups.add(from(1, 1, 1)).is_none());
        assert!(setups.add(from(2, 1, 1)).is_none());
        assert_eq!(given_up(&mut setups, from(3, 1, 1)), Some(1));
        assert!(!setups.contains(&[1; 32]));
        setups.finish(2);
        assert!(setups.add(from(4, 1, 1)).is_none());
        assert!(setups.contains(&[3; 32]) && setups.contains(&[4; 32]));
    }

    #[test]
    fn equals_give_way_by_age() {
        let mut setups = ServerSetups::new(2);
        assert!(setups.add(from(1, 2, 2)).is_none());
        assert!(setups.add(from(2, 1, 1)).is_none());
        assert_eq!(given_up(&mut setups, from(3, 3, 3)), Some(1));
    }

    #[test]
    fn a_crowded_sender_gives_way_whatever_addresses_it_states() {
        let mut setups = ServerSetups::new(3);
        assert!(setups.add(from(1, 1, 1)).is_none());
        assert!(setups.add(from(2, 2, 2)).is_none());
        assert!(setups.add(from(3, 2, 3)).is_none());
        assert_eq!(given_up(&mut setups, from(4, 2, 4)), Some(2));
        assert_eq!(given_up(&mut setups, from(5, 2, 5)), Some(3));
        assert!(setups.contains(&[1; 32]));
    }

    #[test]
    fn behind_one_relay_the_crowded_client_gives_way() {
        let mut setups = ServerSetups::new(3);
        assert!(setups.add(from(1, 9, 1)).is_none());
        assert!(setups.add(from(2, 9, 2)).is_none());
        assert!(setups.add(from(3, 9, 2)).is_none());
        assert_eq!(given_up(&mut setups, from(4, 9, 2)), Some(2));
        assert_eq!(given_up(&mut setups, from(5, 9, 3)), Some(3));
        assert!(setups.contains(&[1; 32]));
    }
}
