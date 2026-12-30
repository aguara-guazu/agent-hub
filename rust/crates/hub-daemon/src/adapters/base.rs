//! What every client adapter shares: the one MCP entry they write and the names they deny.

use std::path::PathBuf;

use hub_contracts::core::{build_exposed_name, slugify_segment};
use hub_js::{JsString, JsValue};

use crate::js::{field, object, text};
use crate::naming::final_name_for;

pub const CLI_KINDS: [&str; 7] = [
    "claude_code",
    "codex_cli",
    "gemini_cli",
    "kiro",
    "claude_desktop",
    "opencode",
    "antigravity",
];

/// How a client reaches the gateway of the daemon. The token travels in `env` or in `headers`,
/// which is why client configurations are born private.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
}

impl Default for Endpoint {
    fn default() -> Self {
        Self {
            transport: "stdio".into(),
            command: String::new(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: String::new(),
            url: String::new(),
            headers: Vec::new(),
        }
    }
}

/// The values of `env` and `headers` are left out.
impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names = |pairs: &[(String, String)]| -> Vec<String> {
            pairs.iter().map(|(name, _)| name.clone()).collect()
        };
        f.debug_struct("Endpoint")
            .field("transport", &self.transport)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &names(&self.env))
            .field("cwd", &self.cwd)
            .field("url", &self.url)
            .field("headers", &names(&self.headers))
            .finish()
    }
}

impl Endpoint {
    pub fn is_stdio(&self) -> bool {
        self.transport == "stdio"
    }

    pub(crate) fn args_value(&self) -> JsValue {
        JsValue::Array(self.args.iter().map(|arg| text(arg)).collect())
    }
}

pub(crate) fn pairs(values: &[(String, String)]) -> JsValue {
    JsValue::Object(
        values
            .iter()
            .map(|(name, value)| (name.as_str().into(), text(value)))
            .collect(),
    )
}

/// Appends a property to an object under construction.
pub(crate) fn push(object: &mut JsValue, key: &str, value: JsValue) {
    if let JsValue::Object(entries) = object {
        entries.push((key.into(), value));
    }
}

/// The stdio entry shared by the clients.
pub(crate) fn stdio_entry(endpoint: &Endpoint) -> JsValue {
    let mut entry = object([
        ("command", text(&endpoint.command)),
        ("args", endpoint.args_value()),
    ]);
    if !endpoint.env.is_empty() {
        push(&mut entry, "env", pairs(&endpoint.env));
    }
    if !endpoint.cwd.is_empty() {
        push(&mut entry, "cwd", text(&endpoint.cwd));
    }
    entry
}

/// A client found on the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Detection {
    pub cli_kind: String,
    pub home: PathBuf,
    pub config_path: PathBuf,
    pub evidence: PathBuf,
}

/// The names, as the model sees them, of the tools turned off.
pub fn denied_tool_names(snapshot: &JsValue, cli_kind: &str) -> Vec<String> {
    let Some(JsValue::Array(denied)) = snapshot.get("denied") else {
        return Vec::new();
    };
    let mut names: Vec<JsString> = denied
        .iter()
        .filter(|item| field(item, "resource_type") == "mcp_tool")
        .map(|item| {
            // `slug` is `<server>/<tool>`; the name follows the grammar of the catalog.
            let slug = field(item, "slug");
            let exposed = match slug.split_once('/') {
                Some((server, tool)) if !server.is_empty() && !tool.is_empty() => {
                    build_exposed_name(server, tool)
                }
                _ => slugify_segment(&slug),
            };
            final_name_for(cli_kind, &exposed).as_str().into()
        })
        .collect();
    names.sort();
    names.dedup();
    names.iter().map(JsString::to_string_lossy).collect()
}
