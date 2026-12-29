//! Hub-to-hub cryptography, join proofs, framing and peer transport.

mod crypto;
mod error;
mod join;
mod wire;

pub use crypto::{
    BoxValue, Envelope, Identity, decrypt, digest, encrypt, identity, random_key, recovery, seal,
    sign, unseal, validate_identity, verify,
};
pub use error::NetError;
pub use join::{
    JoinTranscript, channel_topic, code_key, join_proof_v1, join_proof_v2, rendezvous_topic,
    same_proof,
};
pub use wire::{FrameDecoder, MAX_ENVELOPE_BYTES, MAX_FRAME, encode_frame};
