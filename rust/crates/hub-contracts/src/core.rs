//! `packages/shared/src/index.ts`: client kinds, the policy snapshot and its hashing.

use std::time::{SystemTime, UNIX_EPOCH};

use hub_js::{JsValue, KeyOrder};
use icu_normalizer::DecomposingNormalizerBorrowed;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::js;

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[cfg_attr(feature = "ts", derive(ts_rs::TS))]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        pub enum $name {
            $(#[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            pub fn parse(value: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|item| item.as_str() == value)
            }
        }
    };
}
pub(crate) use text_enum;

text_enum!(OrgRole { Owner = "owner", Admin = "admin", Member = "member" });
text_enum!(SquadRole { Lead = "lead", Member = "member" });
text_enum!(CliKind {
    ClaudeCode = "claude_code",
    CodexCli = "codex_cli",
    GeminiCli = "gemini_cli",
    Kiro = "kiro",
    ClaudeDesktop = "claude_desktop",
    Opencode = "opencode",
    Antigravity = "antigravity",
});
text_enum!(Transport { Stdio = "stdio", Http = "http" });
text_enum!(
    /// How the hub authenticates against an HTTP MCP server.
    ServerAuth { None = "none", Oauth = "oauth" }
);
text_enum!(ResourceType { McpServer = "mcp_server", McpTool = "mcp_tool", Skill = "skill" });
text_enum!(
    /// `External` skills live in the person's `~/.agents/skills` folder and are linked, never copied.
    SkillSource { Hub = "hub", External = "external" }
);
text_enum!(RuleState { On = "on", Off = "off", Inherit = "inherit" });
text_enum!(RuleScope { User = "user", Client = "client" });
text_enum!(PropagationState {
    AppliedLive = "applied_live",
    AppliedStaleList = "applied_stale_list",
    PendingRestart = "pending_restart",
    PendingSync = "pending_sync",
    Unknown = "unknown",
});
text_enum!(Decision { Allowed = "allowed", Denied = "denied", Error = "error" });

impl CliKind {
    /// Whether the client picks up configuration changes without restarting.
    pub fn hot_reload(self) -> bool {
        self == Self::ClaudeCode
    }

    /// Whether the client loads skills from disk. Claude Desktop gets them through `SKILL_TOOL_NAME`.
    pub fn file_skills(self) -> bool {
        self != Self::ClaudeDesktop
    }
}

pub const SKILL_TOOL_NAME: &str = "use_skill";
pub const SKILL_FILENAME: &str = "SKILL.md";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotTool {
    pub id: String,
    pub name: String,
    pub exposed_name: String,
    pub title: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
    pub definition_hash: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotServer {
    pub id: String,
    pub slug: String,
    pub display_name: String,
    pub transport: Transport,
    pub command: String,
    pub args: Vec<String>,
    pub env: Map<String, Value>,
    pub cwd: String,
    pub url: String,
    pub headers: Map<String, Value>,
    pub secret_refs: Map<String, Value>,
    /// Absent in old snapshots, which means `none`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<ServerAuth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requires_host_access: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_hosts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_ports: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_mounts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_mounts: Option<Vec<String>>,
    pub tools: Vec<SnapshotTool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotSkill {
    pub id: String,
    pub slug: String,
    pub display_name: String,
    pub description: String,
    pub body: String,
    pub version: i64,
    pub content_hash: String,
    /// Only external skills carry the three fields below.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SkillSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotDenied {
    pub resource_type: ResourceType,
    pub resource_id: String,
    pub slug: String,
    pub exposed: String,
    pub source: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolicySnapshot {
    pub agent_instance_id: String,
    pub cli_kind: CliKind,
    pub user_id: String,
    pub user_email: String,
    pub machine_id: String,
    pub agent_hub_priority: bool,
    pub servers: Vec<SnapshotServer>,
    pub skills: Vec<SnapshotSkill>,
    pub denied: Vec<SnapshotDenied>,
    pub snapshot_hash: String,
    pub generated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentInstance {
    pub id: String,
    pub machine_id: String,
    pub machine_hostname: String,
    pub cli_kind: CliKind,
    pub cli_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    pub enabled: bool,
    pub last_connected_at: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "js::present"
    )]
    pub last_snapshot_hash: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "js::present"
    )]
    pub last_listed_hash: Option<Option<String>>,
    pub drift_detected: bool,
    pub drift_detail: String,
    pub hot_reload: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCallReport {
    pub agent_id: String,
    pub server_slug: String,
    pub tool_name: String,
    pub exposed_name: String,
    pub decision: Decision,
    pub denial_reason: String,
    pub args_digest: String,
    #[serde(serialize_with = "js::serialize")]
    pub duration_ms: f64,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UpgradeStatus {
    pub phase: String,
    #[serde(serialize_with = "js::serialize")]
    pub progress: f64,
    pub revision: i64,
    #[serde(serialize_with = "js::serialize")]
    pub elapsed: f64,
    #[serde(serialize_with = "js::serialize_option")]
    pub remaining: Option<f64>,
    pub error: Option<String>,
    pub status: i64,
    pub pid: i64,
}

/// `canonicalJson`: keys in `localeCompare` order.
pub fn canonical_json(value: &Value) -> String {
    canonical_js(&JsValue::from(value))
}

/// [`canonical_json`] over a JavaScript value, which also holds strings with unpaired surrogates.
pub fn canonical_js(value: &JsValue) -> String {
    hub_js::canonical(value, KeyOrder::Locale)
}

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn digest_json(value: &Value) -> String {
    sha256(canonical_json(value).as_bytes())
}

/// The hash covers the snapshot without `snapshot_hash` and `generated_at`.
pub fn snapshot_hash(snapshot: &PolicySnapshot) -> Result<String, serde_json::Error> {
    let mut value = serde_json::to_value(snapshot)?;
    if let Value::Object(map) = &mut value {
        map.shift_remove("snapshot_hash");
        map.shift_remove("generated_at");
    }
    Ok(digest_json(&value))
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn now_iso() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(0));
    hub_js::iso_string(millis).unwrap_or_default()
}

/// Lowercase ASCII words of `value` joined with `_`; `tool` when nothing is left.
pub fn slugify_segment(value: &str) -> String {
    let decomposed = DecomposingNormalizerBorrowed::new_nfkd().normalize(value);
    let plain: String = decomposed
        .chars()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect();
    let lowered = hub_js::lower(&plain);
    let slug = lowered
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if slug.is_empty() {
        "tool".to_owned()
    } else {
        slug
    }
}

/// Tool name published to the clients, at most 64 characters; longer ones end in a digest of the full name.
pub fn build_exposed_name(server_slug: &str, tool_name: &str) -> String {
    let base = format!(
        "{}_{}",
        slugify_segment(server_slug),
        slugify_segment(tool_name)
    );
    if base.len() <= 64 {
        return base;
    }
    let head: String = base.chars().take(55).collect();
    let digest: String = sha256(base.as_bytes()).chars().take(8).collect();
    format!("{}_{digest}", head.trim_end_matches('_'))
}

/// A YAML scalar, always between double quotes.
pub fn yaml_scalar(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("\r\n", " ")
        .replace(['\n', '\t'], " ");
    format!("\"{}\"", js::trim(&escaped))
}

/// The SKILL.md of a hub skill. `name` is the slug because clients require it to match the folder.
pub fn render_skill_md(slug: &str, display_name: &str, description: &str, body: &str) -> String {
    let description = [description, display_name, slug]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_default();
    format!(
        "---\nname: {}\ndescription: {}\n---\n\n{}\n",
        yaml_scalar(slug),
        yaml_scalar(description),
        body.trim_matches('\n')
    )
}
