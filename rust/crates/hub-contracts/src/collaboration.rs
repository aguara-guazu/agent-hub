//! `packages/shared/src/collaboration.ts`: collaboration fields the UI reads and the archive timings.

use serde::{Deserialize, Serialize};

use crate::core::text_enum;

text_enum!(
    /// Optional stance of an agent message.
    ChatMessageKind { Proposal = "proposal", Objection = "objection", Fact = "fact", Agreement = "agreement", Question = "question" }
);
text_enum!(ChatAuthorSource { Agent = "agent", Hub = "hub" });
text_enum!(
    /// `Inactive`: the 48 h rule; `Proposed`: a leader's proposal shortened it to 24 h.
    ChatChannelArchiveCause { Inactive = "inactive", Proposed = "proposed" }
);
text_enum!(ChatCleanupBasis { Inactive = "inactive", DeclaredFinished = "declared_finished" });
text_enum!(
    /// `ReclaimRight`: the displaced leader of the channel.
    ChatCleanupBlock { RecentActivity = "recent_activity", ReclaimRight = "reclaim_right" }
);
text_enum!(
    /// `NotListed`: the id is not in the channel's agent list.
    ChatCleanupSkip { RecentActivity = "recent_activity", ReclaimRight = "reclaim_right", NotListed = "not_listed" }
);
text_enum!(ChatMemberRole { Member = "member", TeamMember = "team_member" });
text_enum!(ChatWrapUpEventKind {
    AgentsCleaned = "agents_cleaned",
    ChannelArchiveProposed = "channel_archive_proposed",
    ChannelArchiveProposalCancelled = "channel_archive_proposal_cancelled",
    ChannelArchived = "channel_archived",
    ChannelUnarchived = "channel_unarchived",
});

pub const CHAT_CHANNEL_DESCRIPTION_MAX: usize = 300;
/// Agents without observed activity for this long may be cleaned by the channel leader.
pub const CHAT_AGENT_INACTIVITY_MS: u64 = 6 * 60 * 60 * 1000;
/// A local channel with no connected agent or leader is archived this long after its last activity.
pub const CHAT_CHANNEL_ARCHIVE_IDLE_MS: u64 = 48 * 60 * 60 * 1000;
/// Delay after a leader proposes the archive, unless the channel is used again.
pub const CHAT_CHANNEL_ARCHIVE_PROPOSED_MS: u64 = 24 * 60 * 60 * 1000;
pub const CHAT_CHANNEL_ARCHIVE_SWEEP_MS: u64 = 60 * 1000;

/// Archive fields of `chat_channels` items. Inter-hub, automation and team worker channels are never archived.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatChannelArchiveFields {
    pub archived_at: Option<String>,
    pub archive_cause: Option<ChatChannelArchiveCause>,
    pub archive_proposed_at: Option<String>,
    pub archive_proposed_by: Option<String>,
    pub archive_proposal_reason: Option<String>,
    /// Last revival; the idle count restarts from it.
    pub unarchived_at: Option<String>,
    pub last_activity_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatSessionActivityFields {
    pub last_activity_at: String,
    pub dismissed_at: Option<String>,
    /// `agent:<session id>` of the leader that cleaned it.
    pub dismissed_by: Option<String>,
    pub dismissal_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatCleanupCandidate {
    pub id: String,
    pub label: String,
    pub cli_kind: String,
    pub role: ChatMemberRole,
    pub team_id: Option<String>,
    pub member_state: Option<String>,
    pub state: String,
    pub connection_state: String,
    pub closed_at: Option<String>,
    pub last_activity_at: String,
    pub inactive_ms: i64,
    pub eligible: bool,
    pub basis: Option<ChatCleanupBasis>,
    pub blocked: Option<ChatCleanupBlock>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatCleanedAgent {
    pub id: String,
    pub label: String,
    pub basis: ChatCleanupBasis,
    pub dismissed_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatSkippedAgent {
    pub id: String,
    pub code: ChatCleanupSkip,
}

/// Result of `memory_chat_clean_agents`; without `apply` it only evaluates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatCleanAgentsResult {
    pub channel_id: String,
    pub evaluated_at: String,
    pub inactivity_threshold_ms: u64,
    pub applied: bool,
    pub candidates: Vec<ChatCleanupCandidate>,
    pub cleaned: Vec<ChatCleanedAgent>,
    pub skipped: Vec<ChatSkippedAgent>,
    pub event_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatAgentRef {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatProposeArchiveResult {
    pub channel_id: String,
    pub archive_proposed_at: String,
    pub archive_proposed_by: String,
    pub archive_due_at: String,
    pub unchanged: bool,
    /// Connected agents of the channel, other than the proposer, that hold the archive.
    pub waiting_for: Vec<ChatAgentRef>,
    pub event_id: Option<String>,
}

/// Coordination tools behind the global collaboration switch. Memory stays available without it.
pub fn is_collaboration_tool(name: &str) -> bool {
    name.starts_with("chat_")
        || name.starts_with("team_")
        || matches!(
            name,
            "send_message" | "read_messages" | "ack_message" | "claim_work"
        )
}
