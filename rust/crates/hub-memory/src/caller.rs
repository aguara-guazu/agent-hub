//! Who asks for an operation.

use std::sync::LazyLock;

use hub_contracts::schema::{Schema, object, string};
use hub_js::JsValue;
use serde_json::Value;

use crate::data::{hash, js};

/// Key of the agent identity in `params._meta`, added by the gateway.
pub const AGENT_META_KEY: &str = "agenthub/agent";

/// Actor of the MCP endpoint, which serves agents only.
pub const MCP_ACTOR: &str = "mcp";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentContext {
    pub agent_id: String,
    pub cli_kind: String,
    pub client: String,
    pub session_id: String,
    pub cwd: Option<String>,
    pub orca_workspace_id: Option<String>,
}

const ORCA_WORKSPACE: &str = r"^(?:folder:[a-f0-9-]{36}|[a-f0-9-]{36}::[^\r\n]+)$";

pub(crate) fn orca_workspace() -> Schema {
    string().max(4000).regex_any_case(ORCA_WORKSPACE)
}

static AGENT_META: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("agent_id", string().min(1).max(200)),
        ("cli_kind", string().max(60).default("")),
        ("client", string().max(200).default("")),
        ("session_id", string().min(8).max(200)),
        ("cwd", string().max(4000).nullable().default(Value::Null)),
        ("orca_workspace_id", orca_workspace().optional()),
    ])
});

impl AgentContext {
    /// The one whose program calls its conversation `session`. The gateway names it the same.
    pub fn native(agent: &str, cli: &str, session: &str, cwd: &str) -> Self {
        let id = hash(&JsValue::Array(vec![js(agent), js(session)]));
        Self {
            agent_id: agent.to_owned(),
            cli_kind: cli.to_owned(),
            client: cli.to_owned(),
            session_id: format!("native:{id}"),
            cwd: Some(cwd.to_owned()),
            orca_workspace_id: None,
        }
    }

    /// `None` without a valid identity: the call then counts as made by nobody known.
    pub fn from_meta(meta: Option<&JsValue>) -> Option<Self> {
        let raw = meta?.get(AGENT_META_KEY)?.to_serde();
        let parsed = AGENT_META.parse(Some(&raw)).ok()?;
        let text = |key: &str| parsed.get(key).and_then(Value::as_str).map(str::to_owned);
        Some(Self {
            agent_id: text("agent_id")?,
            cli_kind: text("cli_kind")?,
            client: text("client")?,
            session_id: text("session_id")?,
            cwd: text("cwd"),
            orca_workspace_id: text("orca_workspace_id"),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Caller {
    /// Id of the person, or [`MCP_ACTOR`].
    pub actor: String,
    pub agent: Option<AgentContext>,
}

impl Caller {
    pub fn is_owner(&self) -> bool {
        self.actor != MCP_ACTOR
    }

    /// Author recorded with a write.
    pub fn author(&self) -> String {
        let Some(agent) = &self.agent else {
            return self.actor.clone();
        };
        let kind = match agent.cli_kind.as_str() {
            "" => MCP_ACTOR,
            kind => kind,
        };
        let session: Vec<u16> = agent.session_id.encode_utf16().take(8).collect();
        format!("agent:{kind}:{}", String::from_utf16_lossy(&session))
    }
}
