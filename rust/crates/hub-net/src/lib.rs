//! Hub-to-hub cryptography, join proofs, framing and peer transport.

mod crypto;
mod error;
mod invitation;
mod join;
mod join_protocol;
mod network;
mod protocol;
mod schema;
mod session;
mod sync;
mod wire;

pub use crypto::{
    BoxValue, Envelope, Identity, decrypt, digest, encrypt, identity, random_key, recovery, seal,
    sign, unseal, validate_identity, verify,
};
pub use error::NetError;
pub use invitation::{
    INVITATION_PREFIX, MAX_INVITATION_BYTES, decode_invitation, encode_invitation,
};
pub use join::{
    JoinTranscript, channel_topic, code_key, join_proof_v1, join_proof_v2, rendezvous_topic,
    same_proof,
};
pub use join_protocol::{
    AdmissionAttempt, AdmissionGrant, AdmissionPort, INVALID_JOIN_MESSAGE, JoinAccepted,
    JoinCoordinator, JoinLeader, JoinPeer, JoinResult,
};
pub use network::{
    HubNetwork, ManagedNetwork, ModuleState, NetFuture, NetworkConfig, NetworkDriver,
    NetworkFactory, NetworkTopic, PeeroxideFactory, TopicGroups,
};
pub use protocol::{
    AuthenticatedHello, EnvelopeShape, VerifiedEnvelope, authenticate_envelope, hello_at,
    hello_now, inspect_envelope, inspect_envelope_at, verify_envelope, verify_envelope_at,
    verify_hello, verify_hello_at,
};
pub use schema::{
    VerifiedSharedEvent, validate_invitation, validate_policy, verify_shared_event,
    verify_shared_event_at,
};
pub use session::{PeerSession, ReceivedFrame, authenticate_connection};
pub use sync::{CommitEvent, CommitResult, StoredEvent, SyncEngine, SyncOutcome, SyncStore};
pub use wire::{DecodedFrame, FrameDecoder, MAX_ENVELOPE_BYTES, MAX_FRAME, encode_frame};
