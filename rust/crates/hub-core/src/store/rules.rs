use hub_contracts::core::{ResourceType, RuleState, now_iso};
use hub_js::JsValue;
use rusqlite::types::Value;
use rusqlite::{Row, params_from_iter};

use super::{Result, Sql, json, map, maybe, stored, text};

/// `resource_type` and `resource_id` name what the rule turns on or off.
#[derive(Clone, Debug)]
pub struct Rule {
    pub id: String,
    pub resource_type: String,
    pub resource_id: String,
    pub state: RuleState,
    pub reason: String,
}

pub struct NewRule<'a> {
    pub user_id: &'a str,
    /// `None` applies to every client of the person.
    pub agent_id: Option<&'a str>,
    pub resource_type: ResourceType,
    pub resource_id: &'a str,
    pub state: RuleState,
    pub reason: &'a str,
}

/// A link of the audit chain.
#[derive(Clone, Debug)]
pub struct AuditEvent {
    pub id: String,
    pub organization_id: String,
    pub actor_user_id: Option<String>,
    pub actor_label: String,
    pub action: String,
    pub target_type: String,
    pub target_id: String,
    pub detail: JsValue,
    pub prev_hash: String,
    pub event_hash: String,
    pub created_at: String,
}

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    pub created_at: String,
    pub agent_instance_id: Option<String>,
    pub server_slug: String,
    pub tool_name: String,
    pub exposed_name: String,
    pub decision: String,
    pub denial_reason: String,
    pub duration_ms: f64,
    pub error: String,
    pub principal: Option<String>,
    pub run_id: Option<String>,
    pub intent_id: Option<String>,
    pub call_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct NewToolCall {
    pub organization_id: String,
    pub agent_instance_id: Option<String>,
    pub user_id: Option<String>,
    pub server_slug: String,
    pub tool_name: String,
    pub exposed_name: String,
    pub decision: String,
    pub denial_reason: String,
    pub args_digest: String,
    pub duration_ms: f64,
    pub error: String,
    /// The hub calls without a client: who it was, and the run and intent it belongs to.
    pub principal: Option<String>,
    pub run_id: Option<String>,
    pub intent_id: Option<String>,
    pub call_id: Option<String>,
}

fn rule(row: &Row<'_>) -> rusqlite::Result<Rule> {
    Ok(Rule {
        id: text(row, "id")?,
        resource_type: text(row, "resource_type")?,
        resource_id: text(row, "resource_id")?,
        state: RuleState::parse(&text(row, "state")?).unwrap_or(RuleState::Off),
        reason: text(row, "reason")?,
    })
}

fn audit_event(row: &Row<'_>) -> rusqlite::Result<AuditEvent> {
    Ok(AuditEvent {
        id: text(row, "id")?,
        organization_id: text(row, "organization_id")?,
        actor_user_id: maybe(row, "actor_user_id")?,
        actor_label: text(row, "actor_label")?,
        action: text(row, "action")?,
        target_type: text(row, "target_type")?,
        target_id: text(row, "target_id")?,
        detail: map(row, "detail")?,
        prev_hash: text(row, "prev_hash")?,
        event_hash: text(row, "event_hash")?,
        created_at: text(row, "created_at")?,
    })
}

fn tool_call(row: &Row<'_>) -> rusqlite::Result<ToolCall> {
    Ok(ToolCall {
        id: text(row, "id")?,
        created_at: text(row, "created_at")?,
        agent_instance_id: maybe(row, "agent_instance_id")?,
        server_slug: text(row, "server_slug")?,
        tool_name: text(row, "tool_name")?,
        exposed_name: text(row, "exposed_name")?,
        decision: text(row, "decision")?,
        denial_reason: text(row, "denial_reason")?,
        duration_ms: row.get("duration_ms")?,
        error: text(row, "error")?,
        principal: maybe(row, "principal")?,
        run_id: maybe(row, "run_id")?,
        intent_id: maybe(row, "intent_id")?,
        call_id: maybe(row, "call_id")?,
    })
}

impl Sql<'_> {
    pub fn user_rules(&self, user: &str) -> Result<Vec<Rule>> {
        let query = "SELECT * FROM exposure_rules WHERE user_id = ? AND agent_instance_id IS NULL";
        self.all(query, [user], rule)
    }

    pub fn client_rules(&self, agent: &str) -> Result<Vec<Rule>> {
        let query = "SELECT * FROM exposure_rules WHERE agent_instance_id = ?";
        self.all(query, [agent], rule)
    }

    pub fn rule(
        &self,
        user: &str,
        agent: Option<&str>,
        resource_type: ResourceType,
        resource: &str,
    ) -> Result<Option<Rule>> {
        let query = "SELECT * FROM exposure_rules WHERE user_id = ? AND resource_type = ? \
                     AND resource_id = ? AND agent_instance_id IS ?";
        let params = (user, resource_type.as_str(), resource, agent);
        self.one(query, params, rule)
    }

    /// Replaces the rule of that scope; `Inherit` leaves none.
    pub fn set_rule(&self, new: NewRule<'_>) -> Result<()> {
        let existing = self.rule(
            new.user_id,
            new.agent_id,
            new.resource_type,
            new.resource_id,
        )?;
        let decided = vec![
            ("state", Value::from(new.state.as_str().to_owned())),
            ("reason", new.reason.to_owned().into()),
        ];
        match (existing, new.state) {
            (None, RuleState::Inherit) => Ok(()),
            (Some(rule), RuleState::Inherit) => {
                self.run("DELETE FROM exposure_rules WHERE id = ?", [rule.id])?;
                Ok(())
            }
            (Some(rule), _) => self.update("exposure_rules", &rule.id, decided),
            (None, _) => {
                let mut fields = vec![
                    ("user_id", new.user_id.to_owned().into()),
                    ("agent_instance_id", new.agent_id.map(str::to_owned).into()),
                    (
                        "resource_type",
                        new.resource_type.as_str().to_owned().into(),
                    ),
                    ("resource_id", new.resource_id.to_owned().into()),
                ];
                fields.extend(decided);
                self.insert("exposure_rules", fields).map(drop)
            }
        }
    }

    /// Removes what each client of the person says of a resource.
    pub fn reset_client_rules(
        &self,
        user: &str,
        resource_type: ResourceType,
        resource: &str,
    ) -> Result<()> {
        let query = "DELETE FROM exposure_rules WHERE user_id = ? AND resource_type = ? \
                     AND resource_id = ? AND agent_instance_id IS NOT NULL";
        self.run(query, [user, resource_type.as_str(), resource])?;
        Ok(())
    }

    pub(super) fn forget_resource(&self, resource_type: &str, resource: &str) -> Result<()> {
        let query = "DELETE FROM exposure_rules WHERE resource_type = ? AND resource_id = ?";
        self.run(query, [resource_type, resource])?;
        Ok(())
    }

    pub fn stored_snapshot(&self, agent: &str, hash: &str) -> Result<Option<JsValue>> {
        let query = "SELECT payload FROM exposure_snapshots WHERE agent_instance_id = ? \
                     AND snapshot_hash = ? ORDER BY created_at DESC LIMIT 1";
        let payload = self.one(query, [agent, hash], |row| json(row, "payload"))?;
        Ok(payload.flatten())
    }

    /// Kept by hash, to tell later what changed since a client listed it.
    pub fn store_snapshot(&self, agent: &str, hash: &str, payload: &JsValue) -> Result<()> {
        let query = "SELECT snapshot_hash FROM exposure_snapshots WHERE agent_instance_id = ? \
                     ORDER BY created_at DESC, id DESC LIMIT 1";
        let last = self.one(query, [agent], |row| text(row, "snapshot_hash"))?;
        if last.as_deref() == Some(hash) {
            return Ok(());
        }
        let fields = vec![
            ("agent_instance_id", agent.to_owned().into()),
            ("snapshot_hash", hash.to_owned().into()),
            ("payload", stored(payload)),
        ];
        self.insert("exposure_snapshots", fields).map(drop)
    }

    /// Hash and instant of what the daemon wrote last for a client.
    pub fn client_sync(&self, agent: &str) -> Result<Option<(String, String)>> {
        let query = "SELECT snapshot_hash, synced_at FROM local_client_sync WHERE agent_id = ?";
        self.one(query, [agent], |row| {
            Ok((text(row, "snapshot_hash")?, text(row, "synced_at")?))
        })
    }

    pub fn save_client_sync(&self, agent: &str, hash: &str) -> Result<()> {
        self.run(
            "INSERT INTO local_client_sync (agent_id, snapshot_hash, synced_at) VALUES (?, ?, ?) \
             ON CONFLICT(agent_id) DO UPDATE SET snapshot_hash = excluded.snapshot_hash, \
             synced_at = excluded.synced_at",
            [agent, hash, &now_iso()],
        )?;
        Ok(())
    }

    pub fn last_audit_event(&self, organization: &str) -> Result<Option<AuditEvent>> {
        let query = "SELECT * FROM audit_events WHERE organization_id = ? \
                     ORDER BY created_at DESC, id DESC LIMIT 1";
        self.one(query, [organization], audit_event)
    }

    pub fn audit_events(
        &self,
        organization: &str,
        action: Option<&str>,
        limit: u32,
    ) -> Result<Vec<AuditEvent>> {
        let query = "SELECT * FROM audit_events WHERE organization_id = ?1 \
                     AND (?2 IS NULL OR action = ?2) ORDER BY created_at DESC, id DESC LIMIT ?3";
        self.all(query, (organization, action, limit), audit_event)
    }

    /// In the order in which the chain was made.
    pub fn audit_chain(&self, organization: &str) -> Result<Vec<AuditEvent>> {
        let query = "SELECT * FROM audit_events WHERE organization_id = ? ORDER BY created_at, id";
        self.all(query, [organization], audit_event)
    }

    pub fn insert_audit_event(&self, event: &AuditEvent) -> Result<()> {
        let row = vec![
            ("id", event.id.clone().into()),
            ("organization_id", event.organization_id.clone().into()),
            ("actor_user_id", event.actor_user_id.clone().into()),
            ("actor_label", event.actor_label.clone().into()),
            ("action", event.action.clone().into()),
            ("target_type", event.target_type.clone().into()),
            ("target_id", event.target_id.clone().into()),
            ("detail", stored(&event.detail)),
            ("prev_hash", event.prev_hash.clone().into()),
            ("event_hash", event.event_hash.clone().into()),
            ("created_at", event.created_at.clone().into()),
            ("updated_at", event.created_at.clone().into()),
        ];
        self.insert_row("audit_events", row)
    }

    pub fn insert_tool_call(&self, call: NewToolCall) -> Result<()> {
        let fields = vec![
            ("organization_id", call.organization_id.into()),
            ("agent_instance_id", call.agent_instance_id.into()),
            ("user_id", call.user_id.into()),
            ("server_slug", call.server_slug.into()),
            ("tool_name", call.tool_name.into()),
            ("exposed_name", call.exposed_name.into()),
            ("decision", call.decision.into()),
            ("denial_reason", call.denial_reason.into()),
            ("args_digest", call.args_digest.into()),
            ("duration_ms", call.duration_ms.into()),
            ("error", call.error.into()),
            ("call_id", call.call_id.into()),
            ("principal", call.principal.into()),
            ("run_id", call.run_id.into()),
            ("intent_id", call.intent_id.into()),
        ];
        self.insert("tool_call_logs", fields).map(drop)
    }

    pub fn tool_calls(
        &self,
        organization: &str,
        user: Option<&str>,
        agent: Option<&str>,
        limit: u32,
    ) -> Result<Vec<ToolCall>> {
        let mut query = "SELECT * FROM tool_call_logs WHERE organization_id = ?".to_owned();
        let mut params = vec![Value::from(organization.to_owned())];
        for (column, value) in [("user_id", user), ("agent_instance_id", agent)] {
            if let Some(value) = value {
                query.push_str(&format!(" AND {column} = ?"));
                params.push(value.to_owned().into());
            }
        }
        query.push_str(" ORDER BY created_at DESC, rowid DESC LIMIT ?");
        params.push(limit.into());
        self.all(&query, params_from_iter(params), tool_call)
    }
}
