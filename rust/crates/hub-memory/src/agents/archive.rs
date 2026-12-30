//! How a channel ends: the leader cleans its list of agents, and the hub archives what nobody
//! uses.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::collaboration::{
    CHAT_AGENT_INACTIVITY_MS, CHAT_CHANNEL_ARCHIVE_IDLE_MS, CHAT_CHANNEL_ARCHIVE_PROPOSED_MS,
    CHAT_CHANNEL_ARCHIVE_SWEEP_MS, ChatWrapUpEventKind,
};
use hub_contracts::error::check;
use hub_contracts::interhub::INTERHUB_CHANNEL_KIND;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, array, boolean, string};
use hub_js::{JsValue, parse_date};
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use super::access::{Decision, Kind, channel_project, iso};
use super::presence::Presence;
use super::{NOT_AGENTS, keyed};
use crate::data::{js, object};
use crate::error::Result;
use crate::presence::ACTIVE_PLANS;
use crate::sql::{exists, flag, one, text, texts};

/// Between two marks of activity of one session.
const SPACING_MS: i64 = 15_000;

/// How long until what nobody uses goes away. Only the tests change it.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub inactive_ms: i64,
    pub idle_ms: i64,
    pub proposed_ms: i64,
    /// Between two looks at what nobody uses.
    pub sweep_ms: i64,
}

const fn millis(value: u64) -> i64 {
    value as i64
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            inactive_ms: millis(CHAT_AGENT_INACTIVITY_MS),
            idle_ms: millis(CHAT_CHANNEL_ARCHIVE_IDLE_MS),
            proposed_ms: millis(CHAT_CHANNEL_ARCHIVE_PROPOSED_MS),
            sweep_ms: millis(CHAT_CHANNEL_ARCHIVE_SWEEP_MS),
        }
    }
}

pub static CLEAN: LazyLock<Schema> = LazyLock::new(|| {
    let participants = || array(string().min(8).max(200));
    keyed(vec![
        ("channel_id", id().optional()),
        ("apply", boolean().default(false)),
        ("participant_ids", participants().max(100).optional()),
        (
            "finished_ids",
            participants().max(100).default(Value::Array(Vec::new())),
        ),
        ("reason", string().trim().min(1).max(1000).optional()),
    ])
});
pub static PROPOSE: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("channel_id", id().optional()),
        ("reason", string().trim().min(1).max(1000)),
    ])
});

/// Keeps that a session did something, as the hub saw it. What only proves a connection never
/// comes here.
pub fn mark_activity(sql: &Transaction<'_>, session: &str, timing: Timing, now: i64) -> Result<()> {
    let query = format!("UPDATE chat_sessions SET activity_at=now() WHERE {UNMARKED}");
    sql.query(&query, &[session.into(), last_mark(timing, now)])?;
    Ok(())
}

/// Whether [`mark_activity`] has anything to keep.
pub fn activity_is_due(
    sql: &Transaction<'_>,
    session: &str,
    timing: Timing,
    now: i64,
) -> Result<bool> {
    let query = format!("SELECT 1 FROM chat_sessions WHERE {UNMARKED}");
    exists(sql, &query, &[session.into(), last_mark(timing, now)])
}

const UNMARKED: &str = "id=$1 AND removed_at IS NULL AND (activity_at IS NULL OR activity_at<$2 OR \
                        (dismissed_at IS NOT NULL AND activity_at<=dismissed_at))";

fn last_mark(timing: Timing, now: i64) -> Param {
    let spacing = SPACING_MS.min(timing.inactive_ms / 10);
    iso(now.saturating_sub(spacing)).into()
}

/// Of the session `s`: not cleaned by a leader, or active again since then.
pub const LISTED: &str =
    "(s.dismissed_at IS NULL OR COALESCE(s.activity_at,s.created_at)>s.dismissed_at)";

/// The last use of the channel `c` that the hub saw. The activity of the session that `except`
/// names does not count, only what it wrote in the channel. A leader that goes away is not a use:
/// taking the leadership is, and says so by itself.
pub fn last_use(except: &str) -> String {
    format!(
        "max(c.created_at,COALESCE(c.activated_at,c.created_at),COALESCE(c.unarchived_at,\
         c.created_at),COALESCE((SELECT max(t.updated_at) FROM chat_threads t WHERE \
         t.channel_id=c.id),c.created_at),COALESCE((SELECT max(m.created_at) FROM chat_threads t \
         JOIN chat_messages m ON m.thread_id=t.id WHERE \
         t.channel_id=c.id),c.created_at),COALESCE((SELECT max(w.updated_at) FROM chat_threads t \
         JOIN chat_work_state w ON w.thread_id=t.id WHERE \
         t.channel_id=c.id),c.created_at),COALESCE((SELECT max(COALESCE(s.activity_at,\
         s.created_at)) FROM chat_sessions s WHERE s.channel_id=c.id AND s.removed_at IS NULL AND \
         s.cli_kind NOT IN ({NOT_AGENTS}) AND s.id IS NOT {except}),c.created_at),COALESCE((SELECT \
         max(COALESCE(s.activity_at,s.created_at)) FROM chat_team_members tm JOIN chat_team_plans p \
         ON p.id=tm.team_id JOIN chat_sessions s ON s.id=tm.session_id WHERE \
         p.master_channel_id=c.id AND s.removed_at IS NULL AND s.id IS NOT {except}),c.created_at))"
    )
}

/// Sessions `s` that keep the channel `c` open: the connected ones of the channel, its leader and
/// who joined its live plans.
fn holders(except: &str, now: &str) -> String {
    format!(
        "s.closed_at IS NULL AND s.removed_at IS NULL AND s.lease_until>{now} AND s.cli_kind NOT \
         IN ({NOT_AGENTS}) AND s.id IS NOT {except} AND (s.channel_id=c.id OR s.id=c.leader_id OR \
         s.id IN (SELECT tm.session_id FROM chat_team_members tm JOIN chat_team_plans p ON \
         p.id=tm.team_id WHERE p.master_channel_id=c.id AND tm.state='joined' AND p.state IN \
         ({ACTIVE_PLANS})))"
    )
}

fn column(row: &Row, name: &str) -> JsValue {
    row.text(name).map_or(JsValue::Null, js)
}

/// Who used a channel.
#[derive(Clone, Copy, Debug, Default)]
pub struct By<'a> {
    pub session: Option<&'a str>,
    pub user: Option<&'a str>,
}

fn activity(at: &str) -> Vec<(&'static str, JsValue)> {
    vec![("activity_at", js(at))]
}

fn tell(
    sql: &Transaction<'_>,
    channel: &str,
    by: By<'_>,
    target: Option<&str>,
    (kind, reason): (ChatWrapUpEventKind, &str),
    evidence: Vec<(&str, JsValue)>,
) -> Result<String> {
    let project = channel_project(sql, channel)?;
    let evidence = evidence.into_iter().map(|(key, value)| (key.into(), value));
    Decision {
        channel: Some(channel),
        project: project.as_deref(),
        session: by.session,
        user: by.user,
        target,
        evidence: JsValue::Object(evidence.collect()),
        ..Decision::new(Kind::WrapUp(kind), reason)
    }
    .record(sql)
}

fn cancel_proposal(
    sql: &Transaction<'_>,
    id: &str,
    cause: &str,
    by: By<'_>,
    more: Vec<(&str, JsValue)>,
) -> Result<bool> {
    let query = "SELECT archive_proposed_at,archive_proposed_by FROM chat_channels WHERE id=$1 AND \
                 archive_proposed_at IS NOT NULL AND archived_at IS NULL";
    let Some(channel) = one(sql, query, &[id.into()])? else {
        return Ok(false);
    };
    sql.query(
        "UPDATE chat_channels SET archive_proposed_at=NULL,archive_proposed_by=NULL,\
         archive_proposal_reason=NULL WHERE id=$1",
        &[id.into()],
    )?;
    let mut evidence = vec![
        ("cause", js(cause)),
        ("proposed_at", column(&channel, "archive_proposed_at")),
    ];
    evidence.extend(more);
    let what = (
        ChatWrapUpEventKind::ChannelArchiveProposalCancelled,
        "Propuesta de archivado cancelada por un uso posterior del canal",
    );
    let proposer = channel.text("archive_proposed_by");
    tell(sql, id, by, proposer, what, evidence)?;
    Ok(true)
}

fn revive(
    sql: &Transaction<'_>,
    id: &str,
    cause: &str,
    by: By<'_>,
    more: Vec<(&str, JsValue)>,
) -> Result<bool> {
    let query = "SELECT archived_at,archive_cause,archive_proposed_by FROM chat_channels WHERE \
                 id=$1 AND archived_at IS NOT NULL";
    let Some(channel) = one(sql, query, &[id.into()])? else {
        return Ok(false);
    };
    sql.query(
        "UPDATE chat_channels SET archived_at=NULL,archive_cause=NULL,unarchived_at=now(),\
         archive_proposed_at=NULL,archive_proposed_by=NULL,archive_proposal_reason=NULL WHERE id=$1",
        &[id.into()],
    )?;
    let mut evidence = vec![
        ("cause", js(cause)),
        ("archived_at", column(&channel, "archived_at")),
        ("archive_cause", column(&channel, "archive_cause")),
        ("proposed_by", column(&channel, "archive_proposed_by")),
    ];
    evidence.extend(more);
    let what = (
        ChatWrapUpEventKind::ChannelUnarchived,
        "El canal archivado volvió a usarse",
    );
    tell(sql, id, by, None, what, evidence)?;
    Ok(true)
}

/// Whether using a channel brought it back, or ended the proposal to archive it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Used {
    pub unarchived: bool,
    pub proposal_cancelled: bool,
}

/// A message in a channel, or taking its leadership. The sweep sees any other use.
pub fn used(sql: &Transaction<'_>, channel: &str, cause: &str, by: By<'_>) -> Result<Used> {
    let unarchived = revive(sql, channel, cause, by, Vec::new())?;
    Ok(Used {
        unarchived,
        proposal_cancelled: !unarchived && cancel_proposal(sql, channel, cause, by, Vec::new())?,
    })
}

/// Channels that one sweep changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Swept {
    pub archived: Vec<String>,
    pub unarchived: Vec<String>,
    pub proposals_cancelled: Vec<String>,
}

/// Decides again from what the database keeps, so it may stop at any moment. The proposals go
/// first: one that a later use cancels must not shorten the wait.
pub fn sweep(sql: &Transaction<'_>, timing: Timing, archive: bool, now: i64) -> Result<Swept> {
    let at = iso(now);
    let mut swept = Swept::default();
    let query = format!(
        "SELECT c.id,c.archive_proposed_at,{} AS last_activity_at FROM chat_channels c WHERE \
         c.archive_proposed_at IS NOT NULL AND c.archived_at IS NULL AND c.deleted_at IS NULL",
        last_use("c.archive_proposed_by")
    );
    for channel in sql.query(&query, &[])? {
        let (id, last) = (text(&channel, "id"), text(&channel, "last_activity_at"));
        if last > text(&channel, "archive_proposed_at")
            && cancel_proposal(sql, &id, "activity", By::default(), activity(&last))?
        {
            swept.proposals_cancelled.push(id);
        }
    }
    let query = format!(
        "SELECT c.id,c.archived_at,{} AS last_activity_at FROM chat_channels c WHERE c.archived_at \
         IS NOT NULL AND c.deleted_at IS NULL AND c.closed_at IS NULL",
        last_use("CASE WHEN c.archive_cause='proposed' THEN c.archive_proposed_by END")
    );
    for channel in sql.query(&query, &[])? {
        let (id, last) = (text(&channel, "id"), text(&channel, "last_activity_at"));
        if last > text(&channel, "archived_at")
            && revive(sql, &id, "activity", By::default(), activity(&last))?
        {
            swept.unarchived.push(id);
        }
    }
    if !archive {
        return Ok(swept);
    }
    // Never the ones between hubs, of an automation, of a worker or not active yet.
    let query = format!(
        "SELECT c.id,c.archive_proposed_at,c.archive_proposed_by,{} AS last_activity_at,\
         EXISTS(SELECT 1 FROM chat_sessions s WHERE {}) AS connected,EXISTS(SELECT 1 FROM \
         chat_sessions s WHERE {}) AS others_connected FROM chat_channels c WHERE c.archived_at IS \
         NULL AND c.deleted_at IS NULL AND c.kind<>'{INTERHUB_CHANNEL_KIND}' AND \
         (c.kind<>'virtual' OR c.activated_at IS NOT NULL) AND c.scope_key NOT LIKE 'automation:%' \
         AND NOT EXISTS(SELECT 1 FROM chat_team_members m WHERE m.channel_id=c.id)",
        last_use("NULL"),
        holders("NULL", "$1"),
        holders("c.archive_proposed_by", "$1"),
    );
    for channel in sql.query(&query, &[at.as_str().into()])? {
        let date = |name: &str| channel.text(name).and_then(parse_date);
        let due = |from: Option<i64>, wait: i64| from.is_some_and(|from| from + wait <= now);
        let proposed = due(date("archive_proposed_at"), timing.proposed_ms);
        let idle = due(date("last_activity_at"), timing.idle_ms);
        let (cause, reason, delay) = if !flag(&channel, "others_connected") && proposed {
            let reason = "Archivado por la propuesta del líder";
            ("proposed", reason, timing.proposed_ms)
        } else if !flag(&channel, "connected") && idle {
            ("inactive", "Archivado por inactividad", timing.idle_ms)
        } else {
            continue;
        };
        let id = text(&channel, "id");
        let query = "UPDATE chat_channels SET archived_at=$2,archive_cause=$3 WHERE id=$1 AND \
                     archived_at IS NULL AND deleted_at IS NULL RETURNING id";
        if !exists(
            sql,
            query,
            &[id.as_str().into(), at.as_str().into(), cause.into()],
        )? {
            continue;
        }
        let evidence = vec![
            ("cause", js(cause)),
            ("last_activity_at", column(&channel, "last_activity_at")),
            (
                "archive_proposed_at",
                column(&channel, "archive_proposed_at"),
            ),
            ("proposed_by", column(&channel, "archive_proposed_by")),
            ("delay_ms", js(delay)),
        ];
        let what = (ChatWrapUpEventKind::ChannelArchived, reason);
        tell(sql, &id, By::default(), None, what, evidence)?;
        swept.archived.push(id);
    }
    Ok(swept)
}

/// The channel that `caller` leads: the one it names, or else its own.
fn led(sql: &Transaction<'_>, caller: &Row, input: &Value, refusal: &str) -> Result<Row> {
    let id = input["channel_id"].as_str().or(caller.text("channel_id"));
    let channel = one(sql, "SELECT * FROM chat_channels WHERE id=$1", &[id.into()])?;
    let channel = channel.filter(|channel| channel.text("deleted_at").is_none());
    let channel = channel.ok_or_else(|| ContractError::new(404, "Canal inexistente."))?;
    let leads = channel.text("leader_id") == caller.text("id");
    check(leads, refusal, 403)?;
    Ok(channel)
}

fn given(input: &Value, key: &str) -> Vec<String> {
    let items = input[key].as_array().into_iter().flatten();
    items
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

struct Candidate {
    id: String,
    label: String,
    last: String,
    /// Why it may be cleaned, or else what keeps it.
    basis: Result<&'static str, &'static str>,
    row: JsValue,
}

impl Candidate {
    fn new(row: &Row, displaced: Option<&str>, finished: &[String], rules: Rules<'_>) -> Self {
        let id = text(row, "id");
        let last = row.text("activity_at").or(row.text("created_at"));
        let last = last.unwrap_or_default().to_owned();
        let inactive = rules
            .now
            .saturating_sub(parse_date(&last).unwrap_or_default());
        let inactive = inactive.max(0);
        let basis = if displaced == Some(&id) {
            Err("reclaim_right")
        } else if inactive >= rules.inactive_ms {
            Ok("inactive")
        } else if finished.contains(&id) {
            Ok("declared_finished")
        } else {
            Err("recent_activity")
        };
        let status = (rules.presence)(row, rules.now);
        let role = match row.text("team_id") {
            Some(_) => "team_member",
            None => "member",
        };
        let told = |value: Option<&str>| value.map_or(JsValue::Null, js);
        Self {
            row: object([
                ("id", js(id.as_str())),
                ("label", column(row, "label")),
                ("cli_kind", column(row, "cli_kind")),
                ("role", js(role)),
                ("team_id", column(row, "team_id")),
                ("member_state", column(row, "member_state")),
                ("state", js(status.state)),
                ("connection_state", js(status.connection)),
                ("closed_at", column(row, "closed_at")),
                ("last_activity_at", js(last.as_str())),
                ("inactive_ms", js(inactive)),
                ("eligible", js(basis.is_ok())),
                ("basis", told(basis.ok())),
                ("blocked", told(basis.err())),
            ]),
            label: text(row, "label"),
            id,
            last,
            basis,
        }
    }
}

/// How the presence of a session is told.
pub type Told = fn(&Row, i64) -> Presence;

#[derive(Clone, Copy)]
struct Rules<'a> {
    inactive_ms: i64,
    now: i64,
    presence: &'a Told,
}

fn skipped(id: &str, code: &str) -> JsValue {
    object([("id", js(id)), ("code", js(code))])
}

/// Hides from the list of a channel the agents that no longer work there. They keep their history,
/// their rights and their inbox, and come back with any activity.
pub fn clean(
    sql: &Transaction<'_>,
    caller: &Row,
    input: &Value,
    presence: Told,
    timing: Timing,
    now: i64,
) -> Result<JsValue> {
    let message = "Sólo una sesión de agente abierta puede limpiar la lista de agentes.";
    check(caller.text("closed_at").is_none(), message, 403)?;
    let refusal = "Sólo el líder vigente del canal puede limpiar su lista de agentes.";
    let channel = led(sql, caller, input, refusal)?;
    let message = "En un canal entre hubs los agentes locales se retiran con \
                   memory_chat_interhub_remove_local_agent.";
    let local = channel.text("kind") != Some(INTERHUB_CHANNEL_KIND);
    check(local, message, 409)?;
    let (apply, reason) = (input["apply"] == true, input["reason"].as_str());
    let message = "apply=true requiere reason.";
    check(!apply || reason.is_some(), message, 400)?;
    let (id, own) = (text(&channel, "id"), text(caller, "id"));
    let finished = given(input, "finished_ids");
    // The rows that the list of the channel shows, with the history of its teams.
    let query = format!(
        "SELECT s.*,m.team_id,m.state AS member_state FROM chat_sessions s JOIN chat_channels c ON \
         c.id=s.channel_id LEFT JOIN chat_team_members m ON m.session_id=s.id AND m.channel_id=c.id \
         AND m.state IN ('joined','closed') LEFT JOIN chat_team_plans p ON p.id=m.team_id WHERE \
         (c.id=$1 OR p.master_channel_id=$1) AND s.id<>$2 AND s.removed_at IS NULL AND s.nickname \
         IS NOT NULL AND trim(s.nickname)<>'' AND s.cli_kind NOT IN ({NOT_AGENTS}) AND c.deleted_at \
         IS NULL AND (c.kind<>'virtual' OR c.activated_at IS NOT NULL) AND (m.team_id IS NOT NULL \
         OR (s.closed_at IS NULL AND c.closed_at IS NULL)) AND {LISTED} ORDER BY s.created_at,s.id"
    );
    let rows = sql.query(&query, &[id.as_str().into(), own.as_str().into()])?;
    let displaced = channel.text("displaced_leader_id");
    let rules = Rules {
        inactive_ms: timing.inactive_ms,
        now,
        presence: &presence,
    };
    let candidates: Vec<Candidate> = rows
        .iter()
        .map(|row| Candidate::new(row, displaced, &finished, rules))
        .collect();
    let requested = input["participant_ids"]
        .is_array()
        .then(|| given(input, "participant_ids"));
    let mut named: Vec<&String> = Vec::new();
    for id in requested.iter().flatten().chain(&finished) {
        if !named.contains(&id) && !candidates.iter().any(|one| one.id == *id) {
            named.push(id);
        }
    }
    let mut left: Vec<JsValue> = named.iter().map(|id| skipped(id, "not_listed")).collect();
    let mut cleaned: Vec<(&Candidate, &str, String)> = Vec::new();
    let mut event = JsValue::Null;
    if apply {
        let reason = reason.unwrap_or_default();
        let wanted = |one: &&Candidate| requested.as_ref().is_none_or(|ids| ids.contains(&one.id));
        for one in candidates.iter().filter(wanted) {
            let basis = match one.basis {
                Ok(basis) => basis,
                Err(blocked) => {
                    left.push(skipped(&one.id, blocked));
                    continue;
                }
            };
            let query = "UPDATE chat_sessions SET dismissed_at=now(),dismissed_by=$2,\
                         dismissal_reason=$3 WHERE id=$1 AND removed_at IS NULL RETURNING \
                         dismissed_at";
            let by = format!("agent:{own}");
            let row = crate::sql::one(
                sql,
                query,
                &[one.id.as_str().into(), by.into(), reason.into()],
            )?;
            if let Some(row) = row {
                cleaned.push((one, basis, text(&row, "dismissed_at")));
            }
        }
        if !cleaned.is_empty() {
            let told = |(one, basis, _): &(&Candidate, &str, String)| {
                object([
                    ("id", js(one.id.as_str())),
                    ("basis", js(*basis)),
                    ("last_activity_at", js(one.last.as_str())),
                ])
            };
            let evidence = vec![
                (
                    "cleaned",
                    JsValue::Array(cleaned.iter().map(told).collect()),
                ),
                ("skipped", JsValue::Array(left.clone())),
                ("inactivity_threshold_ms", js(timing.inactive_ms)),
            ];
            let target = match cleaned.as_slice() {
                [(one, ..)] => Some(one.id.as_str()),
                _ => None,
            };
            let by = By {
                session: Some(&own),
                user: None,
            };
            let what = (ChatWrapUpEventKind::AgentsCleaned, reason);
            event = js(tell(sql, &id, by, target, what, evidence)?);
        }
    }
    let told = |(one, basis, at): &(&Candidate, &str, String)| {
        object([
            ("id", js(one.id.as_str())),
            ("label", js(one.label.as_str())),
            ("basis", js(*basis)),
            ("dismissed_at", js(at.as_str())),
        ])
    };
    let cleaned = cleaned.iter().map(told).collect();
    Ok(object([
        ("channel_id", js(id)),
        ("evaluated_at", js(iso(now))),
        ("inactivity_threshold_ms", js(timing.inactive_ms)),
        (
            "candidates",
            JsValue::Array(candidates.into_iter().map(|one| one.row).collect()),
        ),
        ("applied", js(apply)),
        ("cleaned", JsValue::Array(cleaned)),
        ("skipped", JsValue::Array(left)),
        ("event_id", event),
    ]))
}

/// Shortens the wait of a finished channel. Any later use of it ends the proposal, except what the
/// leader goes on doing in its terminal.
pub fn propose(
    sql: &Transaction<'_>,
    caller: &Row,
    input: &Value,
    timing: Timing,
    now: i64,
) -> Result<JsValue> {
    let message = "Sólo una sesión de agente abierta puede proponer el archivado.";
    check(caller.text("closed_at").is_none(), message, 403)?;
    let refusal = "Sólo el líder vigente del canal puede proponer archivarlo.";
    let channel = led(sql, caller, input, refusal)?;
    let kind = channel.text("kind");
    let message = "Los canales entre hubs no se archivan.";
    check(kind != Some(INTERHUB_CHANNEL_KIND), message, 409)?;
    let active = kind != Some("virtual") || channel.text("activated_at").is_some();
    check(active, "El canal no está activo.", 409)?;
    let (id, own) = (text(&channel, "id"), text(caller, "id"));
    let query = "SELECT 1 FROM chat_team_members WHERE channel_id=$1 LIMIT 1";
    let ordinary = !text(&channel, "scope_key").starts_with("automation:")
        && !exists(sql, query, &[id.as_str().into()])?;
    let message = "Los canales de automatización y de workers de equipo no se archivan.";
    check(ordinary, message, 409)?;
    let message = "El canal ya está archivado; usarlo lo devuelve a la lista.";
    check(channel.text("archived_at").is_none(), message, 409)?;
    let proposer = channel.text("archive_proposed_by");
    let mut proposed = text(&channel, "archive_proposed_at");
    let unchanged = !proposed.is_empty() && proposer == Some(&own);
    let query = format!(
        "SELECT s.id,s.label FROM chat_channels c JOIN chat_sessions s ON {} WHERE c.id=$2 ORDER \
         BY s.created_at,s.id",
        holders("$3", "$1")
    );
    let params = [iso(now).into(), id.as_str().into(), own.as_str().into()];
    let waiting = sql.query(&query, &params)?;
    let mut event = JsValue::Null;
    if !unchanged {
        let reason = input["reason"].as_str().unwrap_or_default();
        let row = one(
            sql,
            "UPDATE chat_channels SET archive_proposed_at=now(),archive_proposed_by=$2,\
             archive_proposal_reason=$3 WHERE id=$1 RETURNING archive_proposed_at",
            &[id.as_str().into(), own.as_str().into(), reason.into()],
        )?;
        proposed = row
            .map(|row| text(&row, "archive_proposed_at"))
            .unwrap_or_default();
        let ids = texts(&waiting, "id").into_iter().map(js).collect();
        let evidence = vec![
            ("waiting_for", JsValue::Array(ids)),
            (
                "replaced_proposal_by",
                column(&channel, "archive_proposed_by"),
            ),
        ];
        let by = By {
            session: Some(&own),
            user: None,
        };
        let what = (ChatWrapUpEventKind::ChannelArchiveProposed, reason);
        event = js(tell(sql, &id, by, None, what, evidence)?);
    }
    let due = parse_date(&proposed).unwrap_or_default();
    let told = |row: &Row| object([("id", column(row, "id")), ("label", column(row, "label"))]);
    Ok(object([
        ("channel_id", js(id)),
        ("archive_proposed_at", js(proposed)),
        ("archive_proposed_by", js(own)),
        (
            "archive_due_at",
            js(iso(due.saturating_add(timing.proposed_ms))),
        ),
        ("unchanged", js(unchanged)),
        (
            "waiting_for",
            JsValue::Array(waiting.iter().map(told).collect()),
        ),
        ("event_id", event),
    ]))
}
