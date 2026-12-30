//! Hub-to-hub cryptography, join proofs, framing and peer transport.

mod crypto;
mod error;
mod events;
mod invitation;
mod join;
mod join_protocol;
mod limits;
mod members;
mod network;
mod offers;
mod payload;
mod positions;
mod protocol;
mod restore;
mod roster;
mod schema;
mod session;
mod sync;
mod wire;

pub use crypto::{
    BoxValue, Envelope, Identity, decrypt, digest, encrypt, identity, lenient_base64, random_key,
    recovery, seal, sign, unseal, validate_identity, verify,
};
pub use error::NetError;
pub use events::{EventContext, OpenedEvent, open_shared_event};
pub use invitation::{
    INVITATION_PREFIX, MAX_INVITATION_BYTES, decode_invitation, encode_invitation,
};
pub use join::{
    JoinTranscript, channel_topic, code_key, join_proof_v1, join_proof_v2, rendezvous_topic,
    same_proof,
};
pub use join_protocol::{
    AdmissionAttempt, AdmissionGrant, AdmissionPort, INVALID_JOIN_MESSAGE, JoinAccepted,
    JoinCoordinator, JoinLeader, JoinPeer, JoinReply, JoinResult, JoinSchedule, JoinStep,
    OutgoingJoin,
};
pub use limits::{
    JOIN_ATTEMPTS_PER_CONNECTION, JOIN_ATTEMPTS_PER_MINUTE, check_frame, frame_limit,
};
pub use members::{MemberPort, MemberRecord, member_gate};
pub use network::{
    HubNetwork, ManagedNetwork, ModuleState, NetFuture, NetworkConfig, NetworkDriver,
    NetworkFactory, NetworkTopic, PeeroxideFactory, TopicGroups,
};
pub use offers::{
    OFFER_BACKOFF_MAX_MS, OFFER_REQUEST_TTL_MS, OfferAnswer, OfferCoordinator, OfferOutcome,
    OfferPort, OfferStatus, OfferTarget, OutgoingOffer, ProjectOffer, offer_answered_retry_at_ms,
    offer_retry_at_ms,
};
pub use payload::validate_payload;
pub use peeroxide::SwarmConnection;
/// Nodes a hub without its own list enters the DHT through; [`HubNetwork`] adds none by itself.
pub use peeroxide_dht::hyperdht::DEFAULT_BOOTSTRAP;
pub use positions::{
    POSITIONS_V1, Position, PositionRow, missing, positions, positions_schema, positions_value,
};
pub use protocol::{
    AuthenticatedHello, EnvelopeShape, VerifiedEnvelope, authenticate_envelope, hello_at,
    hello_now, inspect_envelope, inspect_envelope_at, verify_envelope, verify_envelope_at,
    verify_hello, verify_hello_at,
};
pub use restore::ExchangePort;
pub use schema::{
    box_schema, envelope_schema, event_schema, invitation_schema, public_identity_schema,
    validate_invitation, validate_policy,
};
pub use session::{PeerSender, PeerSession, ReceivedFrame, SendGate, authenticate_connection};
pub use sync::{
    CommitEvent, CommitResult, ConnectionId, StoredEvent, SyncEngine, SyncOutcome, SyncPeer,
    SyncReply, SyncStore,
};
pub use wire::{
    DecodedFrame, FrameDecoder, MAX_ENVELOPE_BYTES, MAX_FRAME, MAX_HELLO_BYTES, MAX_PENDING_FRAMES,
    MAX_QUEUED_BYTES, encode_frame,
};
