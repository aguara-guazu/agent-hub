//! The chat within one transaction.

use hub_contracts::ContractError;
use hub_contracts::core::sha256;
use hub_contracts::error::check;
use hub_contracts::interhub::INTERHUB_CHANNEL_KIND;
use hub_js::{JsValue, parse_date};
use hub_store::vault::Vault;
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use super::access::{SESSION_LEASE_MS, iso};
use super::archive::{Timing, mark_activity};
use crate::caller::AgentContext;
use crate::data::object;
use crate::error::Result;
use crate::sql::{count, exists, one, text};

/// The assistant of a project, whose session only the hub itself uses.
pub const RESIDENT: &str = "resident-notifications";
/// Of a thread and of a team: `t.root_thread_id` is the first thread of the plan.
pub(super) const ROOT: &str = "COALESCE(t.team_root_thread_id,t.id)";
/// The channel of the coordinator of the plan that the channel `c` works for.
pub(super) const MASTER: &str = "(SELECT p.master_channel_id FROM chat_team_members m JOIN \
                                 chat_team_plans p ON p.id=m.team_id WHERE m.channel_id=c.id ORDER \
                                 BY p.created_at DESC,p.id DESC LIMIT 1)";

pub const NO_SHARING: &str = "Los canales entre hubs están desactivados.";

pub struct Room<'a, 't> {
    pub sql: &'a Transaction<'t>,
    pub vault: &'a Vault,
    pub now: i64,
    /// Without the module that shares projects, what comes from other hubs is out of sight.
    pub sharing: bool,
    pub timing: Timing,
    /// Whether the program of an agent may ask how much quota it has left.
    pub quotas: &'a (dyn Fn(&str) -> bool + Send + Sync),
}

/// A session as an operation names it.
#[derive(Clone, Copy, Debug)]
pub struct Asker<'a> {
    pub agent: &'a AgentContext,
    pub key: Option<&'a str>,
}

pub(super) fn refused(status: u16, message: impl Into<String>) -> crate::Error {
    ContractError::new(status, message).into()
}

pub(super) fn field<'a>(input: &'a Value, key: &str) -> &'a str {
    input[key].as_str().unwrap_or_default()
}

pub(super) fn date(row: &Row, column: &str) -> Option<i64> {
    row.text(column).and_then(parse_date)
}

/// Whether the session or the channel is still open.
pub(super) fn open(row: &Row) -> bool {
    row.text("closed_at").is_none()
}

pub(super) fn named(session: &Row) -> bool {
    let nickname = session.text("nickname");
    nickname.is_some_and(|nickname| !nickname.is_empty())
}

/// The channel of a session that nobody asked to use yet.
pub(super) fn dormant(channel: &Row) -> bool {
    channel.text("kind") == Some("virtual") && channel.text("activated_at").is_none()
}

pub(super) fn between_hubs(channel: &Row) -> bool {
    channel.text("kind") == Some(INTERHUB_CHANNEL_KIND)
}

impl Room<'_, '_> {
    pub fn session(&self, id: &str) -> Result<Option<Row>> {
        let query = "SELECT * FROM chat_sessions WHERE id=$1";
        one(self.sql, query, &[id.into()])
    }

    pub fn channel(&self, id: &str) -> Result<Option<Row>> {
        let query = "SELECT * FROM chat_channels WHERE id=$1";
        one(self.sql, query, &[id.into()])
    }

    pub(super) fn thread(&self, id: &str) -> Result<Option<Row>> {
        let query = "SELECT * FROM chat_threads WHERE id=$1";
        one(self.sql, query, &[id.into()])
    }

    pub(super) fn has(&self, query: &str, params: &[Param]) -> Result<bool> {
        exists(self.sql, query, params)
    }

    /// Until when a session counts as connected after it gave a sign.
    pub(super) fn lease(&self) -> String {
        iso(self.now.saturating_add(SESSION_LEASE_MS))
    }

    pub(super) fn seen(&self, session: &str) -> Result<()> {
        self.sql.query(
            "UPDATE chat_sessions SET last_seen_at=now(),lease_until=$2 WHERE id=$1 AND closed_at \
             IS NULL",
            &[session.into(), self.lease().into()],
        )?;
        Ok(())
    }

    pub(super) fn active(&self, session: &str) -> Result<()> {
        mark_activity(self.sql, session, self.timing, self.now)
    }

    /// Who was put out of a channel does not come back with another key.
    pub fn not_removed(&self, asker: Asker<'_>) -> Result<()> {
        let removed = self.has(
            "SELECT id FROM chat_sessions WHERE agent_id=$1 AND removed_at IS NOT NULL AND (id=$2 \
             OR gateway_session_id=$2 OR key_hash=$3) LIMIT 1",
            &[
                asker.agent.agent_id.as_str().into(),
                asker.agent.session_id.as_str().into(),
                asker.key.map(|key| sha256(key.as_bytes())).into(),
            ],
        )?;
        let message = "Esta sesión fue expulsada del canal. No puede reincorporarse ni participar; \
                       consultá a la persona.";
        Ok(check(!removed, message, 410)?)
    }

    /// The registered session that asks for anything of the chat.
    pub fn registered(&self, asker: Asker<'_>) -> Result<Row> {
        let agent = asker.agent;
        let message = "La identidad residente requiere su autorización de ejecución.";
        check(agent.agent_id != RESIDENT, message, 403)?;
        let (query, id) = match asker.key {
            Some(key) => (
                "SELECT * FROM chat_sessions WHERE agent_id=$1 AND key_hash=$2",
                sha256(key.as_bytes()),
            ),
            None => (
                "SELECT * FROM chat_sessions WHERE agent_id=$1 AND (id=$2 OR gateway_session_id=$2)",
                agent.session_id.clone(),
            ),
        };
        let params = [agent.agent_id.as_str().into(), id.into()];
        let mut found = self.sql.query(query, &params)?;
        let only = found.len() == 1;
        let message = "Registrate con memory_chat_join y elegí tu nick con memory_chat_set_nick \
                       antes de consultar colaboración.";
        let who = found.pop().filter(|who| only && named(who));
        who.filter(|who| who.text("removed_at").is_none())
            .ok_or_else(|| refused(409, message))
    }

    /// The session that acts, which the gateway names with its own id or the agent with its key.
    pub fn identity(&self, asker: Option<Asker<'_>>) -> Result<Row> {
        let message = "La colaboración local requiere la sesión de un agente registrado.";
        let asker = asker.filter(|asker| asker.agent.agent_id != RESIDENT);
        let asker = asker.ok_or_else(|| refused(403, message))?;
        let (query, id) = match asker.key {
            Some(key) => (
                "SELECT * FROM chat_sessions WHERE key_hash=$1 AND agent_id=$2",
                sha256(key.as_bytes()),
            ),
            None => (
                "SELECT * FROM chat_sessions WHERE id=$1 AND agent_id=$2",
                asker.agent.session_id.clone(),
            ),
        };
        let params = [id.into(), asker.agent.agent_id.as_str().into()];
        let message = "Registrate con chat_join o usá la session_key que recibiste al iniciar. No \
                       se puede adivinar la sesión.";
        let who = one(self.sql, query, &params)?.ok_or_else(|| refused(409, message))?;
        let message = "Esta sesión fue expulsada del canal";
        check(who.text("removed_at").is_none(), message, 410)?;
        Ok(who)
    }

    pub fn writable(&self, channel: &str) -> Result<Row> {
        let missing = "Este canal está cerrado o eliminado.";
        let channel = self
            .channel(channel)?
            .ok_or_else(|| refused(409, missing))?;
        let there = open(&channel) && channel.text("deleted_at").is_none();
        check(there, missing, 409)?;
        let message = "La sesión no tiene un canal activo. Consultá a la persona antes de crear \
                       uno.";
        check(!dormant(&channel), message, 409)?;
        check(!between_hubs(&channel) || self.sharing, NO_SHARING, 404)?;
        Ok(channel)
    }

    /// Refuses what goes to another hub while the module that shares is off.
    pub(super) fn reachable(&self, channel: &str) -> Result<()> {
        let channel = self.channel(channel)?;
        let remote = channel.is_some_and(|channel| between_hubs(&channel));
        Ok(check(!remote || self.sharing, NO_SHARING, 404)?)
    }

    pub(super) fn page(
        &self,
        query: &str,
        mut params: Vec<Param>,
        order: &str,
        input: &Value,
    ) -> Result<Page> {
        let counted = format!("SELECT count(*) AS n FROM ({query})");
        let total = count(one(self.sql, &counted, &params)?.as_ref(), "n");
        let number = |key: &str| input[key].as_f64().unwrap_or_default();
        let (limit, offset) = (number("limit"), number("offset"));
        params.extend([limit.into(), offset.into()]);
        let query = format!(
            "SELECT * FROM ({query}) ORDER BY {order} LIMIT ${} OFFSET ${}",
            params.len() - 1,
            params.len()
        );
        Ok(Page {
            rows: self.sql.query(&query, &params)?,
            total,
            limit,
            offset,
        })
    }

    pub(super) fn flags(&self) -> Param {
        i32::from(self.sharing).into()
    }
}

pub(super) struct Page {
    pub rows: Vec<Row>,
    pub total: f64,
    pub limit: f64,
    pub offset: f64,
}

impl Page {
    pub fn answer(&self, items: Vec<JsValue>) -> JsValue {
        object([
            ("items", JsValue::Array(items)),
            ("total", JsValue::Number(self.total)),
            ("limit", JsValue::Number(self.limit)),
            ("offset", JsValue::Number(self.offset)),
        ])
    }
}

/// Text of a column that has to be there.
pub(super) fn id_of(row: &Row) -> String {
    text(row, "id")
}
