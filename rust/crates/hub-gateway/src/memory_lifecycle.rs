//! Which native session of a client a gateway call belongs to, from the receipts its hooks leave
//! (`memory-lifecycle.ts`). A receipt holds a digest, never arguments, prompts or transcripts.

use std::io;
use std::path::Path;

use hub_contracts::core::sha256;
use hub_js::{JsValue, KeyOrder};

use crate::files::{create_private_dir, replace_private, uuid};
use crate::js::{get_str, object, set, string};
use crate::memory_bridge::MEMORY_META_KEY;
use crate::memory_outbox::{MemoryDelivery, MemoryOutbox, Operation, now_ms};
use crate::orca_workspace::orca_workspace_id;
use crate::tui_session::{TuiEnv, bind_tui_session};

const RECEIPT_TTL_MS: f64 = 120_000.0;
const MAX_PATH_UNITS: usize = 4000;
const MAX_SESSION_UNITS: usize = 300;

fn digest(value: &JsValue) -> String {
    sha256(hub_js::canonical(value, KeyOrder::Locale).as_bytes())
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The identity the memory attributes notes to.
pub fn native_session(
    agent_id: &str,
    cli_kind: &str,
    session_id: &str,
    cwd: Option<&str>,
) -> JsValue {
    let id = digest(&JsValue::Array(vec![string(agent_id), string(session_id)]));
    object([
        ("agent_id", string(agent_id)),
        ("cli_kind", string(cli_kind)),
        ("client", string(cli_kind)),
        ("session_id", string(&format!("native:{id}"))),
        (
            "cwd",
            cwd.filter(|cwd| units(cwd) <= MAX_PATH_UNITS)
                .map_or(JsValue::Null, string),
        ),
    ])
}

/// The tool name without the prefix a client adds to the tools of the hub.
fn exposed_tool(name: &str) -> &str {
    if let Some(rest) = name.strip_prefix("mcp__hub__") {
        return rest;
    }
    if let Some(rest) = name.strip_prefix("mcp_hub_") {
        return rest;
    }
    if let Some(rest) = name.strip_prefix("hub__") {
        return rest.trim_start_matches('_');
    }
    name.strip_prefix("hub_").unwrap_or(name)
}

fn receipt_key(name: &str, args: &JsValue) -> String {
    digest(&JsValue::Array(vec![
        string(exposed_tool(name)),
        args.clone(),
    ]))
}

/// Records what a hook of a client reports: a receipt before a tool runs, and the end of the
/// notes when a turn or session ends.
pub fn record_lifecycle(
    directory: &Path,
    agent_id: &str,
    cli_kind: &str,
    event: &JsValue,
    env: impl Fn(&str) -> Option<String>,
) -> io::Result<()> {
    let antigravity = cli_kind == "antigravity";
    let mut name = get_str(event, "hook_event_name").unwrap_or_default();
    let mut session = event
        .get("session_id")
        .filter(|value| **value != JsValue::Null)
        .or_else(|| event.get("sessionID"));
    let mut cwd = get_str(event, "cwd");
    let mut tool_name = get_str(event, "tool_name");
    let mut tool_input = event.get("tool_input");
    if antigravity {
        // `Stop` also fires while background work runs; those notes stay open.
        if name == "Stop" && event.get("fullyIdle") != Some(&JsValue::Bool(true)) {
            return Ok(());
        }
        let call = event.get("toolCall");
        session = event.get("conversationId");
        cwd = match event.get("workspacePaths") {
            Some(JsValue::Array(paths)) => paths
                .first()
                .and_then(JsValue::as_str_units)
                .map(hub_js::JsString::to_string_lossy),
            _ => None,
        };
        tool_name = call.and_then(|call| get_str(call, "name"));
        tool_input = call.and_then(|call| call.get("args"));
        let failed = crate::js::truthy(event.get("error"))
            || get_str(event, "terminationReason").as_deref() == Some("error");
        if name == "Stop" && failed {
            name = "StopFailure".to_owned();
        }
    }
    let Some(session) = session
        .and_then(JsValue::as_str_units)
        .map(hub_js::JsString::to_string_lossy)
        .filter(|session| !session.is_empty() && units(session) <= MAX_SESSION_UNITS)
    else {
        return Ok(());
    };
    let tui = TuiEnv::of(agent_id, &env);
    if let Some(tui) = &tui {
        bind_tui_session(tui, &session);
    }
    let owner = env("AGENTHUB_TUI_AGENT").is_some_and(|agent| agent == agent_id);
    let session = env("AGENTHUB_TUI_SESSION")
        .filter(|value| owner && !value.is_empty())
        .unwrap_or(session);
    let mut who = native_session(agent_id, cli_kind, &session, cwd.as_deref());
    let workspace = env("ORCA_WORKTREE_ID");
    if let Some(id) = orca_workspace_id(workspace.as_deref()) {
        set(&mut who, "orca_workspace_id", string(id));
    }

    match name.as_str() {
        "PreToolUse" | "BeforeTool" => {
            let Some(tool_name) = tool_name else {
                return Ok(());
            };
            let receipts = directory.join("calls");
            create_private_dir(&receipts)?;
            let empty = JsValue::Object(Vec::new());
            let input = tool_input
                .filter(|input| **input != JsValue::Null)
                .unwrap_or(&empty);
            let file = format!("{}-{}.json", receipt_key(&tool_name, input), uuid()?);
            let receipt = object([("who", who), ("at", JsValue::Number(now_ms() as f64))]);
            replace_private(&receipts.join(file), hub_js::stringify(&receipt).as_bytes())
        }
        "Stop" | "AfterAgent" | "SessionEnd" | "Interrupt" | "StopFailure" => {
            let reason = if name == "SessionEnd" {
                "session_end"
            } else {
                "turn_end"
            };
            let mut args = object([("reason", string(reason))]);
            if name == "Interrupt" || name == "StopFailure" {
                set(&mut args, "state", string("blocked"));
            }
            set(
                &mut args,
                "before",
                string(&crate::memory_outbox::now_iso()),
            );
            MemoryOutbox::new(directory)
                .enqueue(MemoryDelivery {
                    operation: Operation::FinishNotes,
                    args,
                    meta: object([(MEMORY_META_KEY, who)]),
                    site_lookup: None,
                    reread: None,
                })
                .map(drop)
        }
        _ => Ok(()),
    }
}

/// The session of the receipt of this exact call. Two sessions making the same call at once are
/// not guessed apart.
pub fn session_for_call(directory: &Path, name: &str, args: &JsValue) -> Option<JsValue> {
    let receipts = directory.join("calls");
    let prefix = receipt_key(name, args);
    let mut files: Vec<String> = std::fs::read_dir(&receipts)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|file| file.ends_with(".json"))
        .collect();
    files.sort();
    let mut matches = Vec::new();
    for file in files {
        let path = receipts.join(&file);
        // Another gateway may have consumed it meanwhile.
        let Some(receipt) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| hub_js::parse(&String::from_utf8_lossy(&bytes)).ok())
        else {
            continue;
        };
        if let Some(JsValue::Number(at)) = receipt.get("at")
            && now_ms() as f64 - at > RECEIPT_TTL_MS
        {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if file.starts_with(&prefix)
            && let Some(who) = receipt.get("who")
        {
            matches.push((path, who.clone()));
        }
    }
    let (path, who) = matches.first()?;
    if matches
        .iter()
        .any(|(_, other)| other.get("session_id") != who.get("session_id"))
    {
        return None;
    }
    // Renaming claims the receipt: only one gateway consumes it.
    let claimed = path.with_extension("json.claimed");
    std::fs::rename(path, &claimed).ok()?;
    let _ = std::fs::remove_file(claimed);
    Some(who.clone())
}
