//! `packages/shared/src/interhub*.ts`: channels shared between hubs, their chat payloads and transport envelopes.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::text_enum;

pub const INTERHUB_CHANNEL_KIND: &str = "inter-hub";
pub const INTERHUB_CHAT_VERSION: u8 = 1;
pub const INTERHUB_TRANSPORT_VERSION: u8 = 1;
/// Wait before asking another hub about a leader's unanswered question, and between rounds.
pub const INTERHUB_ESCALATION_TIMEOUT_MS: u64 = 5 * 60 * 1000;
/// Largest accepted lead of a remote timestamp over the receiving hub's clock.
pub const INTERHUB_CLOCK_SKEW_MS: u64 = 5 * 60 * 1000;
/// Deadline of a join with a code, discovery and proof exchange included.
pub const INTERHUB_JOIN_TIMEOUT_MS: u64 = 90 * 1000;
/// Proxies of this operation must allow `INTERHUB_JOIN_TIMEOUT_MS`.
pub const INTERHUB_JOIN_OPERATION: &str = "chat_interhub_join";

text_enum!(InterhubAgentRole { Leader = "leader", Member = "member" });
text_enum!(InterhubProjectUnlinkReason {
    MembershipExpired = "membership_expired",
    MembershipRevoked = "membership_revoked",
    ProjectUnavailable = "project_unavailable",
});
text_enum!(InterhubEventKind {
    Membership = "membership",
    Message = "message",
    Thread = "thread",
    Presence = "presence",
    Escalation = "escalation",
    Code = "code",
    Project = "project",
});
text_enum!(InterhubPresenceState { Online = "online", Offline = "offline", Unknown = "unknown" });
text_enum!(InterhubMessageKind { Proposal = "proposal", Objection = "objection", Fact = "fact", Agreement = "agreement", Question = "question" });
text_enum!(InterhubMembershipAction { Joined = "joined", Removed = "removed" });
text_enum!(InterhubCodeAction { Revoked = "revoked", Regenerated = "regenerated" });

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubRosterAgent {
    pub id: String,
    pub label: String,
    pub cli_kind: String,
    pub role: InterhubAgentRole,
    pub state: String,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubRosterHub {
    pub id: String,
    pub name: String,
    /// The hub that serves the response; listed first.
    pub is_local: bool,
    pub agent_count: u32,
    pub leader_id: Option<String>,
    pub agents: Vec<InterhubRosterAgent>,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubRoster {
    pub hub_count: u32,
    pub agent_count: u32,
    pub hubs: Vec<InterhubRosterHub>,
}

/// Derived from the verified peer identity, never from the message.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubMessageOrigin {
    pub id: String,
    pub name: String,
    pub is_local: bool,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubOrphanHub {
    pub id: String,
    pub name: Option<String>,
    pub is_local: bool,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubOrphanChannel {
    pub channel_id: String,
    pub name: String,
    pub hubs: Vec<InterhubOrphanHub>,
    /// Absent on older servers.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::js::present"
    )]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub project_unlink_reason: Option<Option<InterhubProjectUnlinkReason>>,
}

/// Untrusted display data: the hub and peer identity come from the verified envelope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubRemoteSession {
    pub id: String,
    pub label: String,
    pub cli_kind: String,
    pub role: InterhubAgentRole,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubThread {
    pub id: String,
    pub title: String,
    pub author: InterhubRemoteSession,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubMessage {
    pub id: String,
    pub thread_id: String,
    pub author: InterhubRemoteSession,
    pub text: String,
    /// Global session ids; only sessions of the receiving hub in the channel get a delivery.
    pub mentions: Vec<String>,
    pub reply_to: Option<String>,
    pub kind: Option<InterhubMessageKind>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubPresence {
    pub session: InterhubRemoteSession,
    pub state: InterhubPresenceState,
    pub occurred_at: String,
}

/// One round: `from_hub_id` asks, `to_hub_id`'s leader asks its person.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubEscalation {
    pub id: String,
    pub thread_id: String,
    pub question_message_id: String,
    pub from_hub_id: String,
    pub to_hub_id: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubEscalationResolution {
    pub escalation_id: String,
    pub hub_id: String,
    pub resolved_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InterhubChatPayload {
    Thread {
        thread: InterhubThread,
    },
    Message {
        message: InterhubMessage,
    },
    Presence {
        presence: InterhubPresence,
    },
    Escalation {
        escalation: InterhubEscalation,
    },
    EscalationResolved {
        resolution: InterhubEscalationResolution,
    },
}

/// Built from a transport envelope after its signature, membership and peer identity were verified.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VerifiedInterhubChatEnvelope {
    pub id: String,
    pub version: u8,
    pub channel_id: String,
    pub origin_hub_id: String,
    pub origin_hub_name: String,
    pub origin_peer_id: String,
    pub origin_agent_id: Option<String>,
    pub occurred_at: String,
    pub payload: InterhubChatPayload,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubLocalDelivery {
    pub message_id: String,
    pub recipient_session_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubEscalationState {
    pub id: String,
    pub channel_id: String,
    pub thread_id: String,
    pub question_message_id: String,
    pub last_hub_id: Option<String>,
    pub next_hub_id: Option<String>,
    /// Receiving hub's clock: start of the current round.
    pub escalated_at: String,
    pub answered_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubEnvelope<T = Value> {
    pub version: u8,
    pub id: String,
    pub channel_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_seq: Option<i64>,
    pub origin_hub_id: String,
    pub origin_peer_public_key: String,
    pub origin_agent_id: Option<String>,
    pub kind: InterhubEventKind,
    pub occurred_at: String,
    pub payload: T,
    pub signature: String,
}

/// Public P2P identity of a hub; `id` is the digest of both keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubPeerIdentity {
    pub id: String,
    pub signing: String,
    pub encryption: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubMembership {
    pub action: InterhubMembershipAction,
    pub hub_id: String,
    pub leader_id: String,
    pub leader_label: String,
    pub peer_public_key: String,
    pub peer_identity: InterhubPeerIdentity,
}

/// The join code itself never leaves the creator hub.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubCodeChange {
    pub action: InterhubCodeAction,
    pub generation: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubRosterMember {
    pub hub_id: String,
    pub peer_identity: InterhubPeerIdentity,
    pub leader_session_id: Option<String>,
    pub leader_label: String,
    pub joined_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubRosterChannel {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub creator_hub_id: String,
    pub created_at: String,
}

/// Channel state the creator hub returns to a hub that proved the code, signed with the creator's identity.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubSignedRoster {
    pub version: u8,
    pub channel: InterhubRosterChannel,
    pub members: Vec<InterhubRosterMember>,
    pub issued_at: String,
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterhubCatchupCursor {
    pub channel_id: String,
    pub cursor: i64,
}
