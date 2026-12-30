//! Who may write in a channel, and the audit of what the coordinators decide.
//!
//! Only what the Hub itself keeps counts: the session, the leader of the channel and the members
//! that joined a team. Reading is wider, and never gives this.

use hub_contracts::collaboration::ChatWrapUpEventKind;
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::{Param, Row, Transaction};

use crate::data::{head, list, new_id, object};
use crate::error::Result;
use crate::presence::ACTIVE_PLANS;
use crate::sql::{count, exists, jsons, one, text, texts};

/// A leader silent for longer may be replaced by an agent of the same project.
pub const LEADER_SILENCE_MS: i64 = 20 * 60_000;
/// Who lost the leadership of a channel cannot take it again before this.
pub const LEADERSHIP_COOLDOWN_MS: i64 = 10 * 60_000;
/// Given by every hook, look at the process or probe of the fleet.
pub const SESSION_LEASE_MS: i64 = 90_000;
pub const LEADERSHIP_ATTEMPT_WINDOW_MS: i64 = 10 * 60_000;
pub const LEADERSHIP_ATTEMPTS_PER_SESSION: f64 = 3.0;
pub const LEADERSHIP_ATTEMPTS_PER_CHANNEL: f64 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Membership {
    Leader,
    Member,
    /// By a live plan: only for the threads bound to it.
    Team,
}

impl Membership {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Leader => "leader",
            Self::Member => "member",
            Self::Team => "team",
        }
    }
}

pub fn iso(millis: i64) -> String {
    iso_string(millis).unwrap_or_default()
}

pub fn membership(
    sql: &Transaction<'_>,
    session: &str,
    channel: &str,
) -> Result<Option<Membership>> {
    let query = "SELECT id,channel_id,closed_at,removed_at FROM chat_sessions WHERE id=$1";
    let Some(row) = one(sql, query, &[session.into()])? else {
        return Ok(None);
    };
    if row.text("closed_at").is_some() || row.text("removed_at").is_some() {
        return Ok(None);
    }
    let query = "SELECT 1 FROM chat_channels WHERE id=$1 AND leader_id=$2";
    if exists(sql, query, &[channel.into(), session.into()])? {
        return Ok(Some(Membership::Leader));
    }
    if row.text("channel_id") == Some(channel) || is_inter_hub_agent(sql, session, channel)? {
        return Ok(Some(Membership::Member));
    }
    let teams = team_channels(sql, session)?;
    Ok(teams
        .iter()
        .any(|id| id == channel)
        .then_some(Membership::Team))
}

const INTER_HUB_AGENT: &str = "SELECT a.channel_id FROM interhub_local_agents a JOIN chat_channels \
                               c ON c.id=a.channel_id WHERE a.session_id=$1 AND a.removed_at IS \
                               NULL AND c.kind='inter-hub' AND c.deleted_at IS NULL";

/// Whether the leader of this hub in that channel added the session to it, and did not let it go.
pub fn is_inter_hub_agent(sql: &Transaction<'_>, session: &str, channel: &str) -> Result<bool> {
    let query = format!("{INTER_HUB_AGENT} AND a.channel_id=$2");
    exists(sql, &query, &[session.into(), channel.into()])
}

pub fn inter_hub_channels(sql: &Transaction<'_>, session: &str) -> Result<Vec<String>> {
    let rows = sql.query(INTER_HUB_AGENT, &[session.into()])?;
    Ok(texts(&rows, "channel_id"))
}

/// Channels of the live plans that the session coordinates or joined.
pub fn team_channels(sql: &Transaction<'_>, session: &str) -> Result<Vec<String>> {
    let own = "(p.created_by=$1 OR EXISTS(SELECT 1 FROM chat_team_members m WHERE m.team_id=p.id \
               AND m.session_id=$1 AND m.state='joined'))";
    let query = format!(
        "SELECT p.master_channel_id AS channel_id FROM chat_team_plans p WHERE p.state IN \
         ({ACTIVE_PLANS}) AND {own} UNION SELECT m2.channel_id FROM chat_team_members m2 JOIN \
         chat_team_plans p ON p.id=m2.team_id WHERE m2.channel_id IS NOT NULL AND \
         m2.state='joined' AND p.state IN ({ACTIVE_PLANS}) AND {own}"
    );
    let rows = sql.query(&query, &[session.into()])?;
    Ok(texts(&rows, "channel_id"))
}

/// The project a channel works in: the one of a worker is the one of its coordinator.
pub fn channel_project(sql: &Transaction<'_>, channel: &str) -> Result<Option<String>> {
    let row = one(
        sql,
        "SELECT COALESCE((SELECT master.project_id FROM chat_team_members m JOIN chat_team_plans p \
         ON p.id=m.team_id JOIN chat_channels master ON master.id=p.master_channel_id WHERE \
         m.channel_id=c.id ORDER BY p.created_at DESC,p.id DESC LIMIT 1),c.project_id) AS \
         project_id FROM chat_channels c WHERE c.id=$1",
        &[channel.into()],
    )?;
    Ok(row.and_then(|row| row.text("project_id").map(str::to_owned)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Takeover,
    Kick,
    Reclaim,
    Rejected,
    Designated,
    Assigned,
    SessionKicked,
    ReadInterest,
    ReadRequest,
    ReadGranted,
    ReadRejected,
    ReadRevoked,
    ReadCancelled,
    WrapUp(ChatWrapUpEventKind),
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Takeover => "leadership_takeover",
            Self::Kick => "leadership_kick",
            Self::Reclaim => "leadership_reclaim",
            Self::Rejected => "leadership_rejected",
            Self::Designated => "leadership_designated",
            Self::Assigned => "leadership_assigned",
            Self::SessionKicked => "session_kicked",
            Self::ReadInterest => "read_interest",
            Self::ReadRequest => "read_request",
            Self::ReadGranted => "read_granted",
            Self::ReadRejected => "read_rejected",
            Self::ReadRevoked => "read_revoked",
            Self::ReadCancelled => "read_cancelled",
            Self::WrapUp(kind) => kind.as_str(),
        }
    }
}

/// One line of the audit, written with what it tells.
pub struct Decision<'a> {
    pub kind: Kind,
    pub reason: &'a str,
    pub channel: Option<&'a str>,
    pub project: Option<&'a str>,
    pub session: Option<&'a str>,
    pub user: Option<&'a str>,
    pub target: Option<&'a str>,
    pub evidence: JsValue,
}

impl<'a> Decision<'a> {
    pub fn new(kind: Kind, reason: &'a str) -> Self {
        Self {
            kind,
            reason,
            channel: None,
            project: None,
            session: None,
            user: None,
            target: None,
            evidence: object([]),
        }
    }

    /// Returns the id of the line.
    pub fn record(self, sql: &Transaction<'_>) -> Result<String> {
        let id = new_id();
        sql.query(
            "INSERT INTO chat_authority_events(id,kind,channel_id,project_id,actor_session_id,\
             actor_user_id,target_session_id,reason,evidence) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
            &[
                id.as_str().into(),
                self.kind.as_str().into(),
                self.channel.into(),
                self.project.into(),
                self.session.into(),
                self.user.into(),
                self.target.into(),
                head(self.reason, 2000).to_string_lossy().into(),
                Param::Json(self.evidence),
            ],
        )?;
        Ok(id)
    }
}

pub struct Page {
    pub limit: f64,
    pub offset: f64,
}

impl Page {
    pub fn answer(self, items: &[Row], total: Option<&Row>) -> Result<JsValue> {
        Ok(object([
            ("items", jsons(items)?),
            ("total", JsValue::Number(count(total, "n"))),
            ("limit", JsValue::Number(self.limit)),
            ("offset", JsValue::Number(self.offset)),
        ]))
    }
}

pub fn decisions(
    sql: &Transaction<'_>,
    project: Option<&str>,
    channel: Option<&str>,
    kinds: &[&str],
    page: Page,
) -> Result<JsValue> {
    let filter = "($1 IS NULL OR e.project_id=$1) AND ($2 IS NULL OR e.channel_id=$2) AND ($3 IS \
                  NULL OR e.kind IN (SELECT value FROM json_each($3)))";
    let kinds = match kinds {
        [] => Param::Null,
        kinds => list(kinds),
    };
    let mut params = vec![project.into(), channel.into(), kinds];
    let query = format!("SELECT count(*) AS n FROM chat_authority_events e WHERE {filter}");
    let total = one(sql, &query, &params)?;
    params.extend([page.limit.into(), page.offset.into()]);
    let query = format!(
        "SELECT e.*,actor.label AS actor_label,target.label AS target_label,c.name AS \
         channel_name,p.title AS project_title FROM chat_authority_events e LEFT JOIN \
         chat_sessions actor ON actor.id=e.actor_session_id LEFT JOIN chat_sessions target ON \
         target.id=e.target_session_id LEFT JOIN chat_channels c ON c.id=e.channel_id LEFT JOIN \
         entities p ON p.id=e.project_id WHERE {filter} ORDER BY e.seq DESC LIMIT $4 OFFSET $5"
    );
    page.answer(&sql.query(&query, &params)?, total.as_ref())
}

/// [`membership`] without the leader that was displaced from the channel, whose rights wait until
/// it takes it back.
pub fn may_write(
    sql: &Transaction<'_>,
    session: &str,
    channel: &str,
) -> Result<Option<Membership>> {
    match membership(sql, session, channel)? {
        Some(Membership::Member) => {}
        Some(Membership::Team) => return Ok(None),
        other => return Ok(other),
    }
    let query = "SELECT 1 FROM chat_channels WHERE id=$1 AND displaced_leader_id=$2";
    let displaced = exists(sql, query, &[channel.into(), session.into()])?;
    Ok((!displaced).then_some(Membership::Member))
}

/// The last sign of a session that the Hub itself saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Liveness {
    pub at: String,
    pub source: &'static str,
    pub silent_ms: i64,
}

fn date(session: &Row, column: &str) -> Option<i64> {
    session.text(column).and_then(parse_date)
}

pub fn last_liveness(session: &Row, now: i64) -> Liveness {
    let lease = date(session, "lease_until").map(|until| until.saturating_sub(SESSION_LEASE_MS));
    let seen = date(session, "last_seen_at");
    let (mut at, mut source) = match (lease, seen) {
        (Some(lease), seen) if seen.is_none_or(|seen| seen <= lease) => (Some(lease), "lease"),
        (_, Some(seen)) => (Some(seen), "last_seen"),
        _ => (date(session, "created_at"), "created"),
    };
    if let (Some(closed), Some(before)) = (date(session, "closed_at"), at)
        && closed < before
    {
        (at, source) = (Some(closed), "closed");
    }
    let at = at.unwrap_or_default();
    Liveness {
        at: iso(at),
        source,
        silent_ms: now.saturating_sub(at).max(0),
    }
}

pub fn has_lease(session: &Row, now: i64) -> bool {
    text(session, "closed_at").is_empty()
        && text(session, "removed_at").is_empty()
        && date(session, "lease_until").is_some_and(|until| until > now)
}
