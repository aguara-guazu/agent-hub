//! Binding of the conversation id of a client to the Hub identity of its terminal
//! (`tui-session.ts`). No tokens are stored.

use std::path::Path;

use hub_contracts::core::sha256;

use crate::js::{get_str, object, string};

fn alias(native_id: &str) -> String {
    format!("{}.json", sha256(native_id.as_bytes()))
}

/// What the terminal that owns a TUI agent exports.
pub struct TuiEnv {
    pub agent: String,
    pub session: String,
    pub bindings: String,
}

impl TuiEnv {
    /// `None` unless the terminal belongs to `agent_id`.
    pub fn of(agent_id: &str, env: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let set = |name| env(name).filter(|value: &String| !value.is_empty());
        Some(Self {
            agent: set("AGENTHUB_TUI_AGENT").filter(|agent| agent == agent_id)?,
            session: set("AGENTHUB_TUI_SESSION")?,
            bindings: set("AGENTHUB_TUI_BINDINGS")?,
        })
    }
}

/// An alias that cannot be written never fails a hook or a call.
pub fn bind_tui_session(tui: &TuiEnv, native_id: &str) {
    if native_id.is_empty() {
        return;
    }
    let directory = Path::new(&tui.bindings);
    let record = hub_js::stringify(&object([("id", string(&tui.session))]));
    let _ = crate::files::create_private_dir(directory).and_then(|()| {
        crate::files::replace_private(&directory.join(alias(native_id)), record.as_bytes())
    });
}

/// `^tui:[a-f0-9-]{36}$`
fn is_tui_id(id: &str) -> bool {
    id.strip_prefix("tui:").is_some_and(|rest| {
        rest.len() == 36
            && rest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f' | b'-'))
    })
}

pub fn resumed_tui_session(directory: &Path, native_id: Option<&str>) -> Option<String> {
    let native_id = native_id.filter(|id| !id.is_empty())?;
    let bytes = std::fs::read(directory.join(alias(native_id))).ok()?;
    let data = hub_js::parse(&String::from_utf8_lossy(&bytes)).ok()?;
    get_str(&data, "id").filter(|id| is_tui_id(id))
}
