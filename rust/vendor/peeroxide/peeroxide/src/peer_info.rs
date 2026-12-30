use std::sync::{Arc, RwLock};
use std::time::Instant;

use peeroxide_dht::messages::Ipv4Peer;
use tokio::sync::watch;

const PROVEN_THRESHOLD_SECS: u64 = 15;

/// Peer connection priority level, matching Node.js Hyperswarm semantics.
///
/// Selection logic in [`PeerInfo::get_priority`]:
/// - 0 attempts → Normal
/// - 1 attempt (proven) → VeryHigh, (unproven) → Normal
/// - 2 attempts (proven) → High, (unproven) → Low
/// - 3 attempts → Low
/// - 4+ attempts → VeryLow
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum Priority {
    /// Lowest priority (4+ failed attempts).
    VeryLow = 0,
    /// Low priority (3 attempts, or 2 unproven).
    Low = 1,
    /// Default priority (0 attempts, or 1 unproven).
    Normal = 2,
    /// High priority (2 attempts, proven).
    High = 3,
    /// Highest priority (1 attempt, proven).
    VeryHigh = 4,
}

/// Live discovery topics associated with one peer.
#[derive(Clone, Debug)]
pub struct PeerTopics {
    topics: Arc<RwLock<Vec<[u8; 32]>>>,
    version: watch::Sender<u64>,
}

impl Default for PeerTopics {
    fn default() -> Self {
        let (version, _) = watch::channel(0);
        Self {
            topics: Arc::new(RwLock::new(Vec::new())),
            version,
        }
    }
}

impl PeerTopics {
    /// Current topic snapshot.
    pub fn snapshot(&self) -> Vec<[u8; 32]> {
        self.topics
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Subscribe to additions and removals after a connection opens.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    fn replace(&self, topics: &[[u8; 32]]) {
        let mut current = self
            .topics
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if current.as_slice() == topics {
            return;
        }
        *current = topics.to_vec();
        self.version.send_modify(|version| *version = version.wrapping_add(1));
    }
}

/// Per-peer metadata tracking connection attempts, priority, and topic associations.
///
/// Modelled after `lib/peer-info.js` in the Node.js Hyperswarm.
#[non_exhaustive]
pub struct PeerInfo {
    /// The peer's Ed25519 public key.
    pub public_key: [u8; 32],
    /// Relay addresses learned from DHT discovery.
    pub relay_addresses: Vec<Ipv4Peer>,
    /// Whether we are reconnecting after a proven connection dropped.
    pub reconnecting: bool,
    /// Whether this peer has had a successful connection lasting ≥ 15 seconds.
    pub proven: bool,
    /// Whether this peer has been banned.
    pub banned: bool,
    /// Whether this peer is queued for an outgoing connection attempt.
    pub queued: bool,
    /// Whether a connection attempt is currently in progress.
    pub connecting: bool,
    /// Whether this peer was explicitly added (not discovered via DHT).
    pub explicit: bool,
    /// One outgoing duplicate-resolution dial requested by an incoming handshake.
    /// It never implies discovery through a topic and is cleared when the dial starts.
    pub(crate) tie_breaker: bool,
    /// Topics this peer is associated with.
    pub topics: Vec<[u8; 32]>,
    pub(crate) live_topics: PeerTopics,
    /// Number of connection attempts since the last successful connection.
    pub attempts: u32,
    /// Current computed priority level for connection scheduling.
    pub priority: Priority,
    connected_at: Option<Instant>,
    waiting: bool,
}

impl PeerInfo {
    /// Create a new [`PeerInfo`] for the given public key and relay addresses.
    pub fn new(public_key: [u8; 32], relay_addresses: Vec<Ipv4Peer>) -> Self {
        Self {
            public_key,
            relay_addresses,
            reconnecting: false,
            proven: false,
            banned: false,
            queued: false,
            connecting: false,
            explicit: false,
            tie_breaker: false,
            topics: Vec::new(),
            live_topics: PeerTopics::default(),
            attempts: 0,
            priority: Priority::Normal,
            connected_at: None,
            waiting: false,
        }
    }

    /// Compute priority based on attempt count and proven status.
    pub fn get_priority(&self) -> Priority {
        match self.attempts {
            0 => Priority::Normal,
            1 => {
                if self.proven {
                    Priority::VeryHigh
                } else {
                    Priority::Normal
                }
            }
            2 => {
                if self.proven {
                    Priority::High
                } else {
                    Priority::Low
                }
            }
            3 => Priority::Low,
            _ => Priority::VeryLow,
        }
    }

    pub(crate) fn add_topic(&mut self, topic: [u8; 32]) {
        if self.topics.contains(&topic) {
            return;
        }
        self.topics.push(topic);
        self.live_topics.replace(&self.topics);
    }

    pub(crate) fn remove_topic(&mut self, topic: &[u8; 32]) {
        let previous = self.topics.len();
        self.topics.retain(|candidate| candidate != topic);
        if self.topics.len() != previous {
            self.live_topics.replace(&self.topics);
        }
    }

    /// Record that a connection to this peer has been established.
    pub fn connected(&mut self) {
        self.reconnecting = false;
        self.connected_at = Some(Instant::now());
    }

    /// If the connection lasted ≥ 15s, mark as proven and reset attempts.
    pub fn disconnected(&mut self) {
        if let Some(at) = self.connected_at {
            if at.elapsed().as_secs() >= PROVEN_THRESHOLD_SECS {
                self.reconnecting = true;
                self.attempts = 0;
                self.proven = true;
            }
        }
    }

    /// A closed connection is dialled again while the peer is explicitly
    /// joined or still belongs to a joined topic.
    pub(crate) fn reconnect_after_close(&self) -> bool {
        (self.explicit || !self.topics.is_empty())
            && !self.banned
            && !self.queued
            && !self.connecting
            && !self.waiting
    }

    /// Returns `true` if this peer is eligible for garbage collection.
    pub fn should_gc(&self) -> bool {
        if self.banned || self.queued || self.explicit || self.waiting {
            return false;
        }
        self.topics.is_empty()
    }

    /// Returns `true` if this peer is in a retry-backoff waiting period.
    pub fn is_waiting(&self) -> bool {
        self.waiting
    }

    /// Set whether this peer is in a retry-backoff waiting period.
    pub fn set_waiting(&mut self, w: bool) {
        self.waiting = w;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_initial() {
        let info = PeerInfo::new([0u8; 32], vec![]);
        assert_eq!(info.get_priority(), Priority::Normal);
    }

    #[test]
    fn priority_after_one_attempt_unproven() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 1;
        assert_eq!(info.get_priority(), Priority::Normal);
    }

    #[test]
    fn priority_after_one_attempt_proven() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 1;
        info.proven = true;
        assert_eq!(info.get_priority(), Priority::VeryHigh);
    }

    #[test]
    fn priority_after_two_attempts_unproven() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 2;
        assert_eq!(info.get_priority(), Priority::Low);
    }

    #[test]
    fn priority_after_two_attempts_proven() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 2;
        info.proven = true;
        assert_eq!(info.get_priority(), Priority::High);
    }

    #[test]
    fn priority_after_three_attempts() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 3;
        assert_eq!(info.get_priority(), Priority::Low);
    }

    #[test]
    fn priority_after_many_attempts() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 10;
        assert_eq!(info.get_priority(), Priority::VeryLow);
    }

    #[test]
    fn reconnect_after_close_keeps_topic_and_explicit_peers() {
        let mut topic = PeerInfo::new([1u8; 32], vec![]);
        topic.topics.push([2u8; 32]);
        assert!(topic.reconnect_after_close());

        let mut explicit = PeerInfo::new([3u8; 32], vec![]);
        explicit.explicit = true;
        assert!(explicit.reconnect_after_close());

        let unused = PeerInfo::new([4u8; 32], vec![]);
        assert!(!unused.reconnect_after_close());
        topic.banned = true;
        assert!(!topic.reconnect_after_close());
    }

    #[test]
    fn should_gc_empty_topics() {
        let info = PeerInfo::new([0u8; 32], vec![]);
        assert!(info.should_gc());
    }

    #[test]
    fn should_gc_with_topics() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.topics.push([1u8; 32]);
        assert!(!info.should_gc());
    }

    #[test]
    fn should_gc_banned() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.banned = true;
        assert!(!info.should_gc());
    }

    #[test]
    fn should_gc_queued() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.queued = true;
        assert!(!info.should_gc());
    }

    #[test]
    fn priority_ordering() {
        assert!(Priority::VeryHigh > Priority::High);
        assert!(Priority::High > Priority::Normal);
        assert!(Priority::Normal > Priority::Low);
        assert!(Priority::Low > Priority::VeryLow);
    }
}
