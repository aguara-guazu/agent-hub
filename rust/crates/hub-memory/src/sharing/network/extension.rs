//! What rides the connections of the shared projects besides them: the channels between hubs.

use std::ops::Deref;

use hub_contracts::interhub::InterhubPeerIdentity;
use hub_net::{ConnectionId, PeerSender, ReceivedFrame, SyncPeer};

use crate::module::Reply;

/// An authenticated peer. Its identity and keys come from the verified `hello`, never from a later
/// frame.
#[derive(Clone)]
pub struct Peer {
    /// Of one transport connection; not used again while the service runs.
    pub connection: ConnectionId,
    pub identity: InterhubPeerIdentity,
    /// Both hubs announced `POSITIONS_V1`.
    pub positions: bool,
    pub local_noise: String,
    pub remote_noise: String,
    pub(super) sender: PeerSender,
}

impl Peer {
    pub fn sync_peer(&self) -> SyncPeer {
        SyncPeer {
            identity: self.identity.clone(),
            positions: self.positions,
        }
    }
}

impl Deref for Peer {
    type Target = PeerSender;

    fn deref(&self) -> &Self::Target {
        &self.sender
    }
}

/// A discovery topic of the extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtensionTopic {
    pub topic: [u8; 32],
    pub server: bool,
    pub client: bool,
    /// How often it is looked up again; zero leaves it to the swarm.
    pub refresh_ms: i64,
}

/// A protocol multiplexed on the connections: frames whose type starts with `ih_` are its own. It
/// writes only to the peers it selects, so hubs that predate it never receive one.
pub trait Extension: Send + Sync {
    /// The topics to hold besides those of the projects. A failure keeps the ones held.
    fn topics(&self) -> Reply<'_, Vec<ExtensionTopic>>;

    fn connected(&self, peer: Peer) -> Reply<'_, ()>;

    /// Announces again what this peer may have lost, forgetting what was told on the connection.
    fn exchange<'a>(&'a self, peer: &'a Peer) -> Reply<'a, ()>;

    /// A failure closes the connection.
    fn frame<'a>(&'a self, peer: &'a Peer, frame: ReceivedFrame) -> Reply<'a, ()>;

    fn disconnected(&self, peer: Peer);

    fn tick(&self, peers: Vec<Peer>) -> Reply<'_, ()>;

    /// A connection to a peer found through these topics closed at the deadline of its `hello`.
    fn unanswered(&self, _topics: Vec<[u8; 32]>) {}

    /// Follows the shared projects after one was resumed or a switch moved.
    fn reconcile_projects(&self) -> Reply<'_, ()>;

    /// Before a restored hub goes back to the network: follows the projects, failing if it cannot,
    /// and forgets how far each peer had been read.
    fn restore(&self) -> Reply<'_, ()>;

    /// The service is closing: what the extension keeps of the network is let go.
    fn close(&self) {}
}
