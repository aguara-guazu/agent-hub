//! The agents that work together on this computer: their channels, threads and teams.

use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, boolean, number, object, string};

pub mod access;
pub mod allowance;
pub mod archive;
pub mod between_hubs;
pub mod channels;
pub mod chat;
pub mod consumption;
mod deliveries;
pub mod folders;
pub mod guidance;
pub mod leadership;
pub mod messages;
pub mod notices;
pub mod operations;
pub mod presence;
mod prices;
pub mod quota;
pub mod reading;
pub mod room;
pub mod runtime;
pub mod sessions;
pub mod spending;
pub mod teams;
pub mod threads;
pub mod turns;
pub mod usage;
pub mod watchdog;
pub mod work;

/// The Hub itself, and those of another hub, among the authors of the messages.
pub(crate) const NOT_AGENTS: &str = "'hub','interhub-remote'";

type Fields = Vec<(&'static str, Schema)>;

fn key() -> Schema {
    string().min(32).max(200)
}

/// The input of an operation of the chat, with the key of the session that asks.
fn keyed(fields: Fields) -> Schema {
    let mut all = vec![("session_key", key().optional())];
    all.extend(fields);
    object(all).strict()
}

/// What is asked for of a project or of a channel, or of those that have no project.
fn scoped() -> Fields {
    vec![
        ("project_id", id().optional()),
        ("channel_id", id().optional()),
        ("unassigned", boolean().default(false)),
    ]
}

fn paged(mut fields: Fields) -> Fields {
    fields.extend([
        ("limit", number().int().min(1).max(100).default(40)),
        ("offset", number().int().min(0).default(0)),
    ]);
    fields
}
