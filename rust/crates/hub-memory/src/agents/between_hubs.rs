//! What the chat of this hub shows of the channels it shares with others.

use hub_contracts::core::sha256;
use hub_contracts::interhub::INTERHUB_CHANNEL_KIND;
use hub_js::{JsValue, parse};
use hub_store::Row;

use super::room::{Room, id_of};
use crate::data::{Data, js, list, object, string};
use crate::error::Result;
use crate::sharing::projects::Book;
use crate::sql::{count, one, text};

/// Of the closed session that stands for an author of another hub.
pub const REMOTE: &str = "interhub-remote";
const ESCALATION: &str = "interhub-escalation:";

/// The session that stands here for `remote`: one for each channel, hub and session.
pub fn stand_in(channel: &str, hub: &str, remote: &str) -> String {
    let id = sha256(format!("{channel}\n{hub}\n{remote}").as_bytes());
    format!("interhub:{}", id.get(..40).unwrap_or_default())
}

/// The name in a stored identity, which may be broken.
fn name_of(member: &Row) -> Option<String> {
    let identity = match member.json("peer_identity") {
        Ok(Some(identity)) => Some(identity.clone()),
        _ => member
            .text("peer_identity")
            .and_then(|text| parse(text).ok()),
    };
    let name = identity.and_then(|identity| string(identity.get("name")));
    name.filter(|name| !name.trim().is_empty())
}

fn hub(id: &str, name: Option<&str>, local: bool) -> JsValue {
    object([
        ("id", js(id)),
        ("name", name.map_or(JsValue::Null, js)),
        ("is_local", js(local)),
    ])
}

pub(super) struct LocalHub {
    pub id: String,
    pub name: String,
}

impl Room<'_, '_> {
    pub(super) fn local_hub(&self) -> Result<LocalHub> {
        let book = Book {
            sql: self.sql,
            vault: self.vault,
            now_ms: self.now,
        };
        let identity = book.identity()?;
        Ok(LocalHub {
            id: identity.public().id.clone(),
            name: identity.public().name.clone(),
        })
    }

    pub(super) fn hubs_of(&self, channel: &str, local: &str) -> Result<JsValue> {
        let query = "SELECT hub_id,peer_identity FROM interhub_members WHERE channel_id=$1 AND \
                     removed_at IS NULL ORDER BY joined_at,hub_id";
        let members = self.sql.query(query, &[channel.into()])?;
        let told = |member: &Row| {
            let id = text(member, "hub_id");
            hub(&id, name_of(member).as_deref(), id == local)
        };
        Ok(JsValue::Array(members.iter().map(told).collect()))
    }

    pub(super) fn hub_count(&self, channel: &str) -> Result<f64> {
        let query = "SELECT count(*) AS n FROM interhub_members WHERE removed_at IS NULL AND \
                     channel_id=$1";
        Ok(count(
            one(self.sql, query, &[channel.into()])?.as_ref(),
            "n",
        ))
    }

    /// How many hubs wrote in each thread of a channel between hubs.
    pub(super) fn count_hubs(&self, threads: &mut [Data]) -> Result<()> {
        // What came with an origin is of that hub; the rest was written here. The hub is no agent.
        let query = "SELECT count(DISTINCT o.hub_id)+max(CASE WHEN o.message_id IS NULL THEN 1 \
                     ELSE 0 END) AS n FROM chat_messages m JOIN chat_sessions s ON s.id=m.author_id \
                     LEFT JOIN interhub_message_origins o ON o.message_id=m.id WHERE m.thread_id=$1 \
                     AND s.cli_kind<>'hub'";
        for thread in threads {
            let channel = thread.string("channel_id").unwrap_or_default();
            let kind = "SELECT 1 FROM chat_channels WHERE id=$1 AND kind=$2";
            if !self.has(kind, &[channel.into(), INTERHUB_CHANNEL_KIND.into()])? {
                continue;
            }
            let id = thread.string("id").unwrap_or_default();
            let hubs = count(one(self.sql, query, &[id.into()])?.as_ref(), "n");
            thread.put("hub_count".into(), JsValue::Number(hubs));
        }
        Ok(())
    }

    /// Of which hub each message of the channel is, and with what part in it.
    pub(super) fn tell_origins(&self, channel: &Row, messages: &mut [Data]) -> Result<()> {
        if channel.text("kind") != Some(INTERHUB_CHANNEL_KIND) || messages.is_empty() {
            return Ok(());
        }
        let id = id_of(channel);
        let ids: Vec<String> = messages.iter().filter_map(|one| one.string("id")).collect();
        let origins = self.sql.query(
            "SELECT o.message_id,o.hub_id,o.hub_name,o.author_role,m.peer_identity FROM \
             interhub_message_origins o LEFT JOIN interhub_members m ON m.channel_id=$2 AND \
             m.hub_id=o.hub_id WHERE o.message_id IN (SELECT value FROM json_each($1))",
            &[list(&ids), id.as_str().into()],
        )?;
        let query = "SELECT hub_id,session_id,cli_kind FROM interhub_remote_sessions WHERE \
                     channel_id=$1";
        let remote = match origins.is_empty() {
            true => Vec::new(),
            false => self.sql.query(query, &[id.as_str().into()])?,
        };
        let origin = |message: &Data| {
            let id = message.string("id");
            let found = |row: &&Row| row.text("message_id") == id.as_deref();
            origins.iter().find(found)
        };
        let local = match messages.iter().all(|message| origin(message).is_some()) {
            true => None,
            false => Some(self.local_hub()?),
        };
        for message in messages {
            let author = message.string("author_id");
            let role = |leader: bool| js(if leader { "leader" } else { "member" });
            let (from, role) = match (origin(message), &local) {
                (Some(origin), _) => {
                    let stands = |row: &&Row| {
                        let (hub, session) = (text(row, "hub_id"), text(row, "session_id"));
                        author.as_deref() == Some(&stand_in(&id, &hub, &session))
                    };
                    let kind = remote.iter().rev().find(stands);
                    if let Some(kind) = kind.map(|row| text(row, "cli_kind"))
                        && !kind.is_empty()
                    {
                        message.set("cli_kind", kind);
                    }
                    let name = name_of(origin).unwrap_or_else(|| text(origin, "hub_name"));
                    let leader = origin.text("author_role") == Some("leader");
                    let from = hub(&text(origin, "hub_id"), Some(&name), false);
                    (from, role(leader))
                }
                (None, Some(here)) => {
                    let of_hub = message.string("author_source").as_deref() == Some("hub");
                    let part = match of_hub {
                        true => JsValue::Null,
                        false => role(author.as_deref() == channel.text("leader_id")),
                    };
                    (hub(&here.id, Some(&here.name), true), part)
                }
                (None, None) => continue,
            };
            message.put("origin_hub".into(), from);
            message.put("author_role".into(), role);
        }
        Ok(())
    }

    /// An agent of another hub is named by the id it has there. Here its mention goes to the
    /// session that stands for it, created when it did not write yet. Any other id is left as it
    /// is, for whoever checks it.
    pub(super) fn resolve_mentions(
        &self,
        channel: &str,
        mentions: Vec<String>,
    ) -> Result<Vec<String>> {
        let mut resolved = Vec::with_capacity(mentions.len());
        for mention in mentions {
            if self.session(&mention)?.is_some() {
                resolved.push(mention);
                continue;
            }
            let remote = one(
                self.sql,
                "SELECT r.hub_id,r.label FROM interhub_remote_sessions r JOIN interhub_members m \
                 ON m.channel_id=r.channel_id AND m.hub_id=r.hub_id AND m.removed_at IS NULL WHERE \
                 r.channel_id=$1 AND r.session_id=$2 UNION ALL SELECT hub_id,leader_label FROM \
                 interhub_members WHERE channel_id=$1 AND leader_session_id=$2 AND removed_at IS \
                 NULL LIMIT 1",
                &[channel.into(), mention.as_str().into()],
            )?;
            let Some(remote) = remote else {
                resolved.push(mention);
                continue;
            };
            let id = stand_in(channel, &text(&remote, "hub_id"), &mention);
            self.sql.query(
                "INSERT OR IGNORE INTO chat_sessions(id,agent_id,key_hash,label,cli_kind,\
                 channel_id,state,event_at,closed_at) \
                 VALUES($1,$1,$1,$2,$3,$4,'offline',now(),now())",
                &[
                    id.as_str().into(),
                    text(&remote, "label").into(),
                    REMOTE.into(),
                    channel.into(),
                ],
            )?;
            let ours = self.session(&id)?.is_some_and(|row| {
                row.text("cli_kind") == Some(REMOTE) && row.text("channel_id") == Some(channel)
            });
            resolved.push(if ours { id } else { mention });
        }
        Ok(resolved)
    }

    /// Whether the notice of a question for the hub is still for who has it.
    pub(super) fn escalation_stands(&self, notice: &Row) -> Result<bool> {
        let to = notice.text("recipient_id");
        let query = "SELECT 1 FROM chat_sessions WHERE id=$1 AND removed_at IS NULL";
        let known = self.has(query, &[to.into()])?;
        if !known || notice.text("cause") != Some("interhub_escalation") {
            return Ok(known);
        }
        let session = text(notice, "session_id");
        let id = session.get(ESCALATION.len()..).unwrap_or_default();
        self.has(
            "SELECT 1 FROM interhub_escalations e JOIN chat_channels c ON c.id=e.channel_id WHERE \
             e.id=$1 AND e.answered_at IS NULL AND c.closed_at IS NULL AND c.deleted_at IS NULL \
             AND c.leader_id=$2",
            &[id.into(), to.into()],
        )
    }
}
