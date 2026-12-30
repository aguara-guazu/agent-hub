//! The audit chain: each event carries the hash of the one before it, so a changed or missing row
//! is found.

use hub_contracts::core::{canonical_js, new_id, now_iso, sha256};
use hub_js::JsValue;
use hub_memory::data::{js, object};
use hub_memory::error::Result;

use crate::store::{AuditEvent, Sql, User};

pub enum Actor<'a> {
    User(&'a User),
    Named(&'a str),
}

pub struct Entry<'a> {
    pub organization_id: &'a str,
    pub actor: Actor<'a>,
    pub action: &'a str,
    /// Type and id.
    pub target: (&'a str, &'a str),
    pub detail: JsValue,
}

fn hash(event: &AuditEvent) -> String {
    let actor = event.actor_user_id.as_deref().unwrap_or_default();
    let body = object([
        ("id", js(event.id.as_str())),
        ("organization_id", js(event.organization_id.as_str())),
        ("actor_user_id", js(actor)),
        ("actor_label", js(event.actor_label.as_str())),
        ("action", js(event.action.as_str())),
        ("target_type", js(event.target_type.as_str())),
        ("target_id", js(event.target_id.as_str())),
        ("detail", event.detail.clone()),
        ("created_at", js(event.created_at.as_str())),
    ]);
    sha256(format!("{}{}", event.prev_hash, canonical_js(&body)).as_bytes())
}

/// Adds an event at the end. Its instant is always after the last one, because the chain is read in
/// that order.
pub fn record(sql: &Sql<'_>, entry: Entry<'_>) -> Result<()> {
    let previous = sql.last_audit_event(entry.organization_id)?;
    let mut created_at = now_iso();
    if let Some(previous) = &previous
        && created_at <= previous.created_at
        && let Some(last) = hub_js::parse_date(&previous.created_at)
        && let Some(next) = hub_js::iso_string(last + 1)
    {
        created_at = next;
    }
    let (actor_user_id, actor_label) = match entry.actor {
        Actor::User(user) => (Some(user.id.clone()), user.email.clone()),
        Actor::Named(name) => (None, name.to_owned()),
    };
    let mut event = AuditEvent {
        id: new_id(),
        organization_id: entry.organization_id.to_owned(),
        actor_user_id,
        actor_label,
        action: entry.action.to_owned(),
        target_type: entry.target.0.to_owned(),
        target_id: entry.target.1.to_owned(),
        detail: entry.detail,
        prev_hash: previous.map(|event| event.event_hash).unwrap_or_default(),
        event_hash: String::new(),
        created_at,
    };
    event.event_hash = hash(&event);
    sql.insert_audit_event(&event)
}

/// Id of the first event that was changed or does not follow from the one before it.
pub fn broken_at(sql: &Sql<'_>, organization: &str) -> Result<Option<String>> {
    let mut previous = String::new();
    for event in sql.audit_chain(organization)? {
        if event.prev_hash != previous || hash(&event) != event.event_hash {
            return Ok(Some(event.id));
        }
        previous = event.event_hash;
    }
    Ok(None)
}
