//! Connection data of an upstream MCP server (`UpstreamSpec` of `runtime.ts`).

use hub_contracts::core::{canonical_json, sha256};
use serde_json::{Map, Value, json};

use hub_js::JsValue;

pub const AUTH_NONE: &str = "none";

/// `String(value ?? default)` for the scalar values a snapshot carries.
pub(crate) fn text_or(value: Option<&Value>, default: &str) -> String {
    match value {
        None | Some(Value::Null) => default.to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => hub_js::stringify(&JsValue::from(other)),
    }
}

/// `Boolean(value)`.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

fn pairs(value: Option<&Value>) -> Vec<(String, String)> {
    value
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(name, value)| (name.clone(), text_or(Some(value), "null")))
                .collect()
        })
        .unwrap_or_default()
}

fn object(pairs: &[(String, String)]) -> Value {
    Value::Object(
        pairs
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect::<Map<_, _>>(),
    )
}

/// `env` and `headers` may hold literal credentials, so the type has no `Debug`.
#[derive(Clone, PartialEq)]
pub struct UpstreamSpec {
    /// Catalog id; names the OAuth credential file.
    pub id: String,
    pub slug: String,
    pub transport: String,
    pub auth: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub secret_refs: Vec<(String, String)>,
    pub requires_host_access: bool,
}

impl UpstreamSpec {
    pub fn from_snapshot(server: &Value) -> Self {
        let field = |name: &str, default: &str| text_or(server.get(name), default);
        Self {
            id: field("id", ""),
            slug: field("slug", "undefined"),
            transport: field("transport", "undefined"),
            auth: field("auth", AUTH_NONE),
            command: field("command", ""),
            args: server
                .get("args")
                .and_then(Value::as_array)
                .map(|args| args.iter().map(|arg| text_or(Some(arg), "null")).collect())
                .unwrap_or_default(),
            env: pairs(server.get("env")),
            cwd: field("cwd", ""),
            url: field("url", ""),
            headers: pairs(server.get("headers")),
            secret_refs: pairs(server.get("secret_refs")),
            requires_host_access: truthy(server.get("requires_host_access")),
        }
    }

    /// Stable hash of everything that affects the connection. Literal `env` and `headers` values
    /// are part of it, so a rotated literal retires the connection; `secret_refs` contribute the
    /// references only.
    pub fn fingerprint(&self) -> String {
        let payload = json!({
            "slug": self.slug,
            "transport": self.transport,
            "auth": self.auth,
            "command": self.command,
            "args": self.args,
            "env": object(&self.env),
            "cwd": self.cwd,
            "url": self.url,
            "headers": object(&self.headers),
            "secret_refs": object(&self.secret_refs),
            "requires_host_access": self.requires_host_access,
        });
        sha256(canonical_json(&payload).as_bytes())
    }
}
