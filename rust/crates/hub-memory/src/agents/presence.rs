//! What the hub knows of a session, apart from what it says of itself.

use hub_js::{JsValue, parse_date};
use hub_store::Row;

use crate::data::{js, object};

/// After this without news, a session that was busy is not known to be.
const BUSY_MS: i64 = 90_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Presence {
    pub state: String,
    /// Why the state is not known.
    pub reason: Option<&'static str>,
    pub connection: &'static str,
}

/// A process that lives only proves the connection. What it writes may keep it busy; only its own
/// events begin and end that.
pub fn presence(session: &Row, now: i64) -> Presence {
    presence_by(|column| session.text(column), now)
}

/// [`presence`] of a session whose columns have other names in the row.
pub(super) fn presence_by<'a>(of: impl Fn(&str) -> Option<&'a str>, now: i64) -> Presence {
    let date = |column: &str| of(column).and_then(parse_date);
    let connected = date("lease_until").is_some_and(|until| until > now);
    let own = of("state").unwrap_or_default();
    let last = date("event_at").max(date("output_at"));
    let recent = last.unwrap_or_default() >= now.saturating_sub(BUSY_MS);
    let stale = own == "busy" && !recent;
    let removed = of("removed_at").is_some();
    let closed = of("closed_at").is_some();
    let state = if removed {
        "removed"
    } else if closed {
        "offline"
    } else if !connected || stale {
        "unknown"
    } else {
        own
    };
    let reason = match (state, connected) {
        ("unknown", true) => Some("activity_stale"),
        ("unknown", false) => Some("connection_stale"),
        _ => None,
    };
    Presence {
        state: state.to_owned(),
        reason,
        connection: match (removed || closed, connected) {
            (true, _) => "offline",
            (false, true) => "online",
            (false, false) => "unknown",
        },
    }
}

/// A text column, or null when the row does not have it.
pub(super) fn column(row: &Row, name: &str) -> JsValue {
    row.text(name).map_or(JsValue::Null, js)
}

/// What anybody may see of a session.
pub fn told(session: &Row, now: i64) -> JsValue {
    let status = presence(session, now);
    let of = |name| column(session, name);
    let named = session
        .text("nickname")
        .is_some_and(|name| !name.is_empty());
    let active = session.text("activity_at").or(session.text("created_at"));
    object([
        ("id", of("id")),
        ("label", of("label")),
        ("nickname", of("nickname")),
        ("needs_nickname", js(!named)),
        ("cli_kind", of("cli_kind")),
        ("channel_id", of("channel_id")),
        ("state", js(status.state)),
        ("state_reason", status.reason.map_or(JsValue::Null, js)),
        ("state_observed_at", of("event_at")),
        ("output_observed_at", of("output_at")),
        ("connection_state", js(status.connection)),
        ("capability", of("capability")),
        ("last_seen_at", of("last_seen_at")),
        ("created_at", of("created_at")),
        ("closed_at", of("closed_at")),
        ("wake_error", of("wake_error")),
        ("removed_at", of("removed_at")),
        ("removed_by", of("removed_by")),
        ("removal_reason", of("removal_reason")),
        ("last_activity_at", active.map_or(JsValue::Null, js)),
        ("dismissed_at", of("dismissed_at")),
        ("dismissed_by", of("dismissed_by")),
        ("dismissal_reason", of("dismissal_reason")),
    ])
}
