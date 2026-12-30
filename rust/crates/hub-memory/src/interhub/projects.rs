//! `interhub/project-association.ts`: which project of this hub a channel between hubs belongs to.
//!
//! The only evidence is the current policy of the shared projects: a project is a candidate when
//! every active hub of the channel is an active member of it. A project already set is never read
//! as wrong or replaced by inference.

use hub_contracts::error::check;
use hub_contracts::interhub::INTERHUB_CHANNEL_KIND;
use hub_js::JsValue;
use hub_store::Transaction;

use super::chat::identity_name;
use crate::agents::access::iso;
use crate::data::{js, object, truthy};
use crate::error::Result;
use crate::sharing::policy::{active, member, time};
use crate::sql::{exists, one, text};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unlink {
    Expired,
    Revoked,
    Unavailable,
}

impl Unlink {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "membership_expired",
            Self::Revoked => "membership_revoked",
            Self::Unavailable => "project_unavailable",
        }
    }
}

struct Hub {
    id: String,
    name: Option<String>,
    local: bool,
}

/// Active hubs of the channel; removed ones are no evidence.
fn hubs(sql: &Transaction<'_>, channel: &str, local: &str) -> Result<Vec<Hub>> {
    let rows = sql.query(
        "SELECT hub_id,peer_identity FROM interhub_members WHERE channel_id=$1 AND removed_at IS \
         NULL ORDER BY joined_at,hub_id",
        &[channel.into()],
    )?;
    Ok(rows
        .iter()
        .map(|row| {
            let id = text(row, "hub_id");
            Hub {
                name: identity_name(row),
                local: id == local,
                id,
            }
        })
        .collect())
}

/// Shared projects that can be evidence: enabled, without a conflict and with their entity. At
/// least one other hub is required, or a channel only its creator joined would match them all.
fn candidates(sql: &Transaction<'_>, hubs: &[Hub], now: i64) -> Result<Vec<(String, String)>> {
    if !hubs.iter().any(|hub| !hub.local) {
        return Ok(Vec::new());
    }
    let rows = sql.query(
        "SELECT p.id,e.title,v.document AS policy FROM shared_projects p JOIN shared_policies v ON \
         v.hash=p.policy_hash JOIN entities e ON e.id=p.id AND e.kind='project' WHERE p.enabled=1 \
         AND p.conflict IS NULL ORDER BY p.id",
        &[],
    )?;
    let mut found = Vec::new();
    for row in &rows {
        let Ok(Some(policy)) = row.json("policy") else {
            continue;
        };
        if policy.get("members").is_none() {
            continue;
        }
        if hubs.iter().all(|hub| active(member(policy, &hub.id), now)) {
            found.push((text(row, "id"), text(row, "title")));
        }
    }
    Ok(found)
}

fn policy_of(sql: &Transaction<'_>, project: &str, condition: &str) -> Result<Option<JsValue>> {
    let query = format!(
        "SELECT v.document AS policy FROM shared_projects p JOIN shared_policies v ON \
         v.hash=p.policy_hash JOIN entities e ON e.id=p.id AND e.kind='project' WHERE \
         p.id=$1{condition}"
    );
    let row = one(sql, &query, &[project.into()])?;
    Ok(row.and_then(|row| row.json("policy").ok().flatten().cloned()))
}

/// The project is a shared one of this hub, enabled and without a conflict, and every hub of
/// `hubs` is an active member of it.
pub(super) fn usable(
    sql: &Transaction<'_>,
    project: &str,
    hubs: &[&str],
    now: i64,
) -> Result<bool> {
    let condition = " AND p.conflict IS NULL AND p.enabled=1";
    let policy = policy_of(sql, project, condition)?;
    Ok(policy.is_some_and(|policy| {
        policy.get("members").is_some() && hubs.iter().all(|hub| active(member(&policy, hub), now))
    }))
}

/// Whether an association already stored still holds for this hub. A pause and a conflict are
/// recoverable and keep it.
fn stored(sql: &Transaction<'_>, project: &str, local: &str, now: i64) -> Result<Option<Unlink>> {
    let policy = policy_of(sql, project, "")?;
    let Some(found) = policy.as_ref().and_then(|policy| member(policy, local)) else {
        return Ok(Some(Unlink::Unavailable));
    };
    Ok(if truthy(found.get("revoked")) {
        Some(Unlink::Revoked)
    } else if active(Some(found), now) {
        None
    } else {
        Some(Unlink::Expired)
    })
}

/// Takes the project off a channel and records why and which, so the same one can come back.
fn unlink(
    sql: &Transaction<'_>,
    channel: &str,
    project: &str,
    reason: Unlink,
    now: i64,
) -> Result<bool> {
    let updated = sql.query(
        "UPDATE chat_channels SET project_id=NULL,updated_at=now() WHERE id=$1 AND project_id=$2 \
         RETURNING id",
        &[channel.into(), project.into()],
    )?;
    if updated.is_empty() {
        return Ok(false);
    }
    sql.query(
        "UPDATE interhub_channels SET \
         project_unlink_reason=$2,project_unlinked_id=$3,project_unlinked_at=$4 WHERE \
         channel_id=$1",
        &[
            channel.into(),
            reason.as_str().into(),
            project.into(),
            iso(now).into(),
        ],
    )?;
    Ok(true)
}

/// Forgets the unlink once the channel has a project again.
fn clear_unlink(sql: &Transaction<'_>, channel: &str) -> Result<()> {
    sql.query(
        "UPDATE interhub_channels SET \
         project_unlink_reason=NULL,project_unlinked_id=NULL,project_unlinked_at=NULL,\
         project_pending_id=NULL,project_pending_reason=NULL,project_pending_attempt=NULL WHERE \
         channel_id=$1",
        &[channel.into()],
    )?;
    Ok(())
}

/// Associations whose policy no longer vouches for this hub. Only the local policy and clock take
/// part. `local` creates the identity of the hub, so it is asked for only when needed.
pub(super) fn unlink_invalid(
    sql: &Transaction<'_>,
    channel: Option<&str>,
    local: impl FnOnce() -> Result<String>,
    now: i64,
) -> Result<Vec<(String, Unlink)>> {
    let rows = sql.query(
        "SELECT id,project_id FROM chat_channels WHERE kind=$1 AND project_id IS NOT NULL AND \
         deleted_at IS NULL AND ($2 IS NULL OR id=$2)",
        &[INTERHUB_CHANNEL_KIND.into(), channel.into()],
    )?;
    let mut unlinked = Vec::new();
    if rows.is_empty() {
        return Ok(unlinked);
    }
    let local = local()?;
    for row in &rows {
        let (id, project) = (text(row, "id"), text(row, "project_id"));
        if let Some(reason) = stored(sql, &project, &local, now)?
            && unlink(sql, &id, &project, reason, now)?
        {
            unlinked.push((id, reason));
        }
    }
    Ok(unlinked)
}

/// The next expiry of the membership of this hub in the projects of the assigned channels.
pub(super) fn next_expiry(
    sql: &Transaction<'_>,
    local: impl FnOnce() -> Result<String>,
    now: i64,
) -> Result<Option<i64>> {
    let rows = sql.query(
        "SELECT DISTINCT c.project_id,v.document AS policy FROM chat_channels c JOIN \
         shared_projects p ON p.id=c.project_id JOIN shared_policies v ON v.hash=p.policy_hash \
         WHERE c.kind=$1 AND c.project_id IS NOT NULL AND c.deleted_at IS NULL",
        &[INTERHUB_CHANNEL_KIND.into()],
    )?;
    if rows.is_empty() {
        return Ok(None);
    }
    let local = local()?;
    let mut earliest: Option<i64> = None;
    for row in &rows {
        let Ok(Some(policy)) = row.json("policy") else {
            continue;
        };
        let expires = member(policy, &local).and_then(|member| time(member, "expires_at"));
        if let Some(expires) = expires.filter(|expires| *expires > now) {
            earliest = Some(earliest.map_or(expires, |found| found.min(expires)));
        }
    }
    Ok(earliest)
}

/// The project of a channel after a membership change. A stored one stays while this hub is valid
/// in it; `requested` replaces an invalid one or fills a missing one when this hub and the creator
/// are both active members of it.
pub(super) fn settle(
    sql: &Transaction<'_>,
    channel: &str,
    local: &str,
    creator: &str,
    requested: Option<&str>,
    now: i64,
) -> Result<Option<String>> {
    let row = one(
        sql,
        "SELECT project_id FROM chat_channels WHERE id=$1 AND kind=$2",
        &[channel.into(), INTERHUB_CHANNEL_KIND.into()],
    )?;
    let Some(row) = row else {
        return Ok(None);
    };
    let current = row
        .text("project_id")
        .filter(|project| !project.is_empty())
        .map(str::to_owned);
    let invalid = match &current {
        Some(current) => stored(sql, current, local, now)?,
        None => None,
    };
    if let Some(current) = &current
        && invalid.is_none()
    {
        clear_unlink(sql, channel)?;
        return Ok(Some(current.clone()));
    }
    let replacement = match requested {
        Some(requested) if usable(sql, requested, &[local, creator], now)? => {
            Some(requested.to_owned())
        }
        _ => None,
    };
    if let Some(replacement) = &replacement {
        sql.query(
            "UPDATE chat_channels SET project_id=$2,updated_at=now() WHERE id=$1",
            &[channel.into(), replacement.as_str().into()],
        )?;
        clear_unlink(sql, channel)?;
    } else if let (Some(current), Some(reason)) = (&current, invalid) {
        unlink(sql, channel, current, reason, now)?;
    }
    Ok(replacement)
}

/// The session is the open leader of the hub `local` in the channel.
pub(super) fn leads(
    sql: &Transaction<'_>,
    channel: &str,
    local: &str,
    session: &str,
) -> Result<bool> {
    exists(
        sql,
        "SELECT 1 FROM interhub_members m JOIN chat_sessions s ON s.id=m.leader_session_id WHERE \
         m.channel_id=$1 AND m.hub_id=$2 AND m.removed_at IS NULL AND m.leader_session_id=$3 AND \
         s.closed_at IS NULL AND s.removed_at IS NULL",
        &[channel.into(), local.into(), session.into()],
    )
}

struct Evidence {
    project: Option<String>,
    creator: String,
    /// The project the creator declared; while it exists nothing is inferred.
    hint: Option<String>,
    unlinked: Option<String>,
    hubs: Vec<Hub>,
}

fn evidence(sql: &Transaction<'_>, channel: &str, local: &str) -> Result<Option<Evidence>> {
    let row = one(
        sql,
        "SELECT c.id,c.project_id,i.creator_hub_id,i.shared_project_hint,i.project_unlinked_id \
         FROM chat_channels c JOIN interhub_channels i ON i.channel_id=c.id WHERE c.id=$1 AND \
         c.kind=$2 AND c.deleted_at IS NULL",
        &[channel.into(), INTERHUB_CHANNEL_KIND.into()],
    )?;
    let Some(row) = row else {
        return Ok(None);
    };
    let filled = |name: &str| {
        row.text(name)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let creator = text(&row, "creator_hub_id");
    Ok(Some(Evidence {
        project: filled("project_id"),
        hint: filled("shared_project_hint").filter(|_| creator != local),
        unlinked: filled("project_unlinked_id"),
        hubs: hubs(sql, channel, local)?,
        creator,
    }))
}

/// Channels without a project, archived and closed ones included, those in the trash not.
pub(super) fn orphans(
    sql: &Transaction<'_>,
    local: impl FnOnce() -> Result<String>,
    now: i64,
) -> Result<Vec<JsValue>> {
    let rows = sql.query(
        "SELECT c.id,c.name,c.created_at,c.archived_at,c.closed_at,i.shared_project_hint AS \
         hint,i.project_unlink_reason AS reason FROM chat_channels c LEFT JOIN interhub_channels i \
         ON i.channel_id=c.id WHERE c.kind=$1 AND c.project_id IS NULL AND c.deleted_at IS NULL \
         ORDER BY c.updated_at DESC,c.id",
        &[INTERHUB_CHANNEL_KIND.into()],
    )?;
    let mut result = Vec::new();
    if rows.is_empty() {
        return Ok(result);
    }
    let local = local()?;
    let project = |id: &str, title: &str| object([("project_id", js(id)), ("title", js(title))]);
    for row in &rows {
        let channel = text(row, "id");
        let hubs = hubs(sql, &channel, &local)?;
        // A declared project replaces the inferred candidates.
        let found = match row.text("hint").filter(|hint| !hint.is_empty()) {
            Some(hint) => {
                let declared = one(
                    sql,
                    "SELECT id,title FROM entities WHERE id=$1 AND kind='project'",
                    &[hint.into()],
                )?;
                declared
                    .iter()
                    .map(|row| project(&text(row, "id"), &text(row, "title")))
                    .collect()
            }
            None => candidates(sql, &hubs, now)?
                .iter()
                .map(|(id, title)| project(id, title))
                .collect::<Vec<_>>(),
        };
        let filled = |name: &str| {
            row.text(name)
                .filter(|value| !value.is_empty())
                .map_or(JsValue::Null, js)
        };
        let hubs = hubs
            .iter()
            .map(|hub| {
                object([
                    ("id", js(hub.id.as_str())),
                    ("name", hub.name.as_deref().map_or(JsValue::Null, js)),
                    ("is_local", js(hub.local)),
                ])
            })
            .collect();
        result.push(object([
            ("channel_id", js(channel.as_str())),
            ("name", js(text(row, "name"))),
            ("created_at", js(text(row, "created_at"))),
            ("archived_at", filled("archived_at")),
            ("closed_at", filled("closed_at")),
            ("hubs", JsValue::Array(hubs)),
            ("candidates", JsValue::Array(found)),
            ("project_unlink_reason", filled("reason")),
        ]));
    }
    Ok(result)
}

fn assign_empty(sql: &Transaction<'_>, channel: &str, project: &str) -> Result<bool> {
    let updated = sql.query(
        "UPDATE chat_channels SET project_id=$2,updated_at=now() WHERE id=$1 AND project_id IS \
         NULL AND deleted_at IS NULL RETURNING id",
        &[channel.into(), project.into()],
    )?;
    if updated.is_empty() {
        return Ok(false);
    }
    clear_unlink(sql, channel)?;
    Ok(true)
}

/// Channels without a project that may have one now.
pub(super) fn orphan_ids(sql: &Transaction<'_>) -> Result<Vec<String>> {
    let rows = sql.query(
        "SELECT id FROM chat_channels WHERE kind=$1 AND project_id IS NULL AND deleted_at IS NULL \
         ORDER BY id",
        &[INTERHUB_CHANNEL_KIND.into()],
    )?;
    Ok(rows.iter().map(|row| text(row, "id")).collect())
}

/// Assigns to one channel without a project the single one its evidence allows. A declared project
/// or the one it had are the only candidates while they exist.
pub(super) fn backfill(
    sql: &Transaction<'_>,
    channel: &str,
    local: &str,
    now: i64,
) -> Result<Option<String>> {
    let Some(found) = evidence(sql, channel, local)? else {
        return Ok(None);
    };
    if found.project.is_some() {
        return Ok(None);
    }
    let project = match found.hint.or(found.unlinked) {
        Some(named) => usable(sql, &named, &[local, &found.creator], now)?.then_some(named),
        None => {
            let mut candidates = candidates(sql, &found.hubs, now)?;
            match candidates.len() {
                1 => candidates.pop().map(|(id, _)| id),
                _ => None,
            }
        }
    };
    let Some(project) = project else {
        return Ok(None);
    };
    Ok(assign_empty(sql, channel, &project)?.then_some(project))
}

/// Explicit assignment by the current leader of this hub in the channel.
pub(super) fn assign(
    sql: &Transaction<'_>,
    local: &str,
    caller: &str,
    channel: &str,
    project: &str,
    now: i64,
) -> Result<()> {
    let row = one(
        sql,
        "SELECT id,project_id,leader_id FROM chat_channels WHERE id=$1 AND kind=$2 AND deleted_at \
         IS NULL",
        &[channel.into(), INTERHUB_CHANNEL_KIND.into()],
    )?;
    check(row.is_some(), "Canal entre hubs inexistente.", 404)?;
    let taken = "El canal ya pertenece a un proyecto.";
    let free = row
        .as_ref()
        .and_then(|row| row.text("project_id"))
        .is_none_or(str::is_empty);
    check(free, taken, 409)?;
    let own = row.as_ref().and_then(|row| row.text("leader_id")) == Some(caller)
        && leads(sql, channel, local, caller)?;
    check(
        own,
        "Sólo el líder de tu hub en el canal puede asignarle un proyecto.",
        403,
    )?;
    let allowed = match evidence(sql, channel, local)? {
        Some(found) => usable(sql, project, &[local, &found.creator], now)?,
        None => false,
    };
    check(
        allowed,
        "El proyecto no es un proyecto compartido activo de tu hub y del hub creador del canal.",
        422,
    )?;
    check(assign_empty(sql, channel, project)?, taken, 409)?;
    Ok(())
}

/// The project an invitation is for.
pub(super) fn project_of(packet: &JsValue) -> String {
    let id = packet.get("genesis").and_then(|genesis| genesis.get("id"));
    crate::data::string(id).unwrap_or_default()
}

/// The policy in force of an invitation, the last of its chain.
pub(super) fn latest_policy(packet: &JsValue) -> Option<&JsValue> {
    match packet.get("policies") {
        Some(JsValue::Array(policies)) => policies.last(),
        _ => None,
    }
}

/// Releases the channels of a deleted project; the deletion log keeps no trace to come back to.
pub(crate) fn release_deleted(
    sql: &Transaction<'_>,
    project: &str,
    now: i64,
) -> Result<Vec<String>> {
    let rows = sql.query(
        "SELECT id FROM chat_channels WHERE kind=$1 AND project_id=$2",
        &[INTERHUB_CHANNEL_KIND.into(), project.into()],
    )?;
    let channels: Vec<String> = rows.iter().map(|row| text(row, "id")).collect();
    for channel in &channels {
        sql.query(
            "UPDATE chat_channels SET project_id=NULL,updated_at=now() WHERE id=$1",
            &[channel.as_str().into()],
        )?;
        sql.query(
            "UPDATE interhub_channels SET \
             project_unlink_reason='project_unavailable',project_unlinked_id=NULL,\
             project_unlinked_at=$2 WHERE channel_id=$1",
            &[channel.as_str().into(), iso(now).into()],
        )?;
    }
    Ok(channels)
}
