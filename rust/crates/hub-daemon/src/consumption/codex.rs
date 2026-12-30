//! Codex rollouts (`usage-consumption/codex.ts`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use hub_contracts::usage::{ConsumptionEvent, classify_tool};
use hub_js::JsValue;

use super::Sources;
use super::claude::sorted_entries;
use super::files::{
    Link, ReadResult, breakdown, num, occurred_at, parse_line, read_from, string, text_length,
};
use super::origins::{Chars, distribute};
use crate::js::{coerce, object, set, text};

/// The characters of each origin plus what earlier records carry forward.
#[derive(Default)]
struct Scan {
    chars: Chars,
    tools: Vec<(String, String)>,
    model: Option<String>,
    reasoning_included: Option<bool>,
    context_window: Option<f64>,
    pending_compaction: bool,
}

impl Scan {
    fn from_value(value: &JsValue) -> Self {
        let tools = match value.get("tools") {
            Some(JsValue::Object(entries)) => entries
                .iter()
                .filter_map(|(id, origin)| Some((id.to_string_lossy(), string(Some(origin))?)))
                .collect(),
            _ => Vec::new(),
        };
        Self {
            chars: Chars::from_value(value.get("chars")),
            tools,
            model: string(value.get("model")),
            reasoning_included: match value.get("reasoning_included") {
                Some(JsValue::Bool(found)) => Some(*found),
                _ => None,
            },
            context_window: match value.get("context_window") {
                Some(JsValue::Number(found)) => Some(*found),
                _ => None,
            },
            pending_compaction: value.get("pending_compaction") == Some(&JsValue::Bool(true)),
        }
    }

    fn to_value(&self) -> JsValue {
        let mut tools = object([]);
        for (id, origin) in &self.tools {
            set(&mut tools, id, text(origin));
        }
        object([
            ("chars", self.chars.to_value()),
            ("tools", tools),
            ("model", self.model.as_deref().map_or(JsValue::Null, text)),
            (
                "reasoning_included",
                self.reasoning_included.map_or(JsValue::Null, JsValue::Bool),
            ),
            (
                "context_window",
                self.context_window.map_or(JsValue::Null, JsValue::Number),
            ),
            ("pending_compaction", JsValue::Bool(self.pending_compaction)),
        ])
    }

    fn restart(&mut self) {
        self.chars = Chars::default();
        self.tools.clear();
        self.pending_compaction = false;
    }
}

struct Pending {
    id: String,
    model: Option<String>,
    occurred_at: String,
    usage: JsValue,
    reasoning_included: Option<bool>,
    context_window: Option<f64>,
    compaction: bool,
    snapshot: Chars,
}

#[derive(Default)]
struct Responses {
    index: HashMap<String, usize>,
    entries: Vec<Pending>,
}

fn output_length(value: Option<&JsValue>) -> f64 {
    match value {
        None => 0.0,
        Some(JsValue::String(_) | JsValue::Array(_)) => text_length(value),
        Some(other) => hub_js::stringify(other).encode_utf16().count() as f64,
    }
}

/// Codex calls MCP tools from inside `exec`, classified by the tool names its code mentions.
fn call_origin(name: &str, args: Option<&JsValue>) -> &'static str {
    if name != "exec" {
        return classify_tool(name, None);
    }
    let code = match args {
        Some(JsValue::String(code)) => code.to_string_lossy(),
        None | Some(JsValue::Null) => "\"\"".into(),
        Some(other) => hub_js::stringify(other),
    };
    if code.contains("mcp__hub.") || code.contains("mcp__hub_") {
        "hub_tools"
    } else if code.contains("mcp__") {
        "mcp_tools"
    } else {
        "cli_tools"
    }
}

fn scan_item(payload: &JsValue, scan: &mut Scan) {
    let call = string(payload.get("call_id"));
    match string(payload.get("type")).as_deref() {
        Some("message") => {
            let origin = match string(payload.get("role")).as_deref() {
                Some("user") => "person",
                Some("assistant") => "model",
                _ => "fixed",
            };
            scan.chars.add(origin, text_length(payload.get("content")));
        }
        Some("reasoning") => scan.chars.add("model", text_length(payload.get("summary"))),
        Some("function_call" | "custom_tool_call") => {
            let name = string(payload.get("name")).unwrap_or_default();
            let args = payload
                .get("arguments")
                .filter(|found| **found != JsValue::Null)
                .or_else(|| payload.get("input"));
            scan.chars
                .add(classify_tool(&name, None), output_length(args));
            // The output of the call is classified by the call, remembered by origin.
            if let Some(call) = call {
                let origin = call_origin(&name, args).to_owned();
                match scan.tools.iter_mut().find(|(known, _)| *known == call) {
                    Some(entry) => entry.1 = origin,
                    None => scan.tools.push((call, origin)),
                }
            }
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            let origin = call
                .as_ref()
                .and_then(|call| scan.tools.iter().find(|(known, _)| known == call))
                .map(|(_, origin)| origin.clone())
                .filter(|origin| !origin.is_empty())
                .unwrap_or_else(|| "cli_tools".into());
            scan.chars
                .add(&origin, output_length(payload.get("output")));
            if let Some(call) = call {
                scan.tools.retain(|(known, _)| *known != call);
            }
        }
        _ => {}
    }
}

fn scan_line(line: &str, scan: &mut Scan, found: &mut Responses, native_id: &str) {
    let Some(row) = parse_line(line) else {
        return;
    };
    let empty = object([]);
    let payload = row
        .get("payload")
        .filter(|payload| **payload != JsValue::Null)
        .unwrap_or(&empty);
    match string(row.get("type")).as_deref() {
        Some("turn_context") => {
            if let Some(model) = string(payload.get("model")) {
                scan.model = Some(model);
            }
        }
        Some("event_msg") => {
            let info = payload.get("info");
            if string(payload.get("type")).as_deref() == Some("token_count")
                && let Some(info @ JsValue::Object(_)) = info
            {
                if let Some(JsValue::Bool(found)) = info.get("last_usage_includes_reasoning") {
                    scan.reasoning_included = Some(*found);
                }
                if let Some(JsValue::Number(found)) = info.get("model_context_window") {
                    scan.context_window = Some(*found);
                }
            }
        }
        Some("compacted") => {
            let length = hub_js::stringify(payload).encode_utf16().count() as f64;
            scan.chars = Chars(vec![("compaction".into(), length)]);
            scan.pending_compaction = true;
        }
        Some("token_usage_record") => {
            let usage = payload
                .get("usage")
                .filter(|usage| **usage != JsValue::Null)
                .unwrap_or(&empty)
                .clone();
            let key = match string(payload.get("response_id")).filter(|id| !id.is_empty()) {
                Some(id) => format!("cx:{id}"),
                None => {
                    let ordinal = row
                        .get("ordinal")
                        .filter(|ordinal| **ordinal != JsValue::Null)
                        .map_or_else(|| found.entries.len().to_string(), coerce);
                    format!("cx:{native_id}:{ordinal}")
                }
            };
            if let Some(at) = found.index.get(&key) {
                let existing = &mut found.entries[*at];
                existing.usage = usage;
                existing.snapshot = scan.chars.clone();
                return;
            }
            let compaction = std::mem::take(&mut scan.pending_compaction);
            found.index.insert(key.clone(), found.entries.len());
            found.entries.push(Pending {
                id: key,
                model: scan.model.clone(),
                occurred_at: occurred_at(&row),
                usage,
                reasoning_included: scan.reasoning_included,
                context_window: scan.context_window,
                compaction,
                snapshot: scan.chars.clone(),
            });
        }
        Some("response_item") => scan_item(payload, scan),
        _ => {}
    }
}

fn event(entry: &Pending, link: &Link) -> ConsumptionEvent {
    let usage = &entry.usage;
    let cache_read = num(usage.get("cached_input_tokens"));
    let input = (num(usage.get("input_tokens")) - cache_read).max(0.0);
    let cache_write = num(usage.get("cache_write_input_tokens"));
    let reasoning = if entry.reasoning_included == Some(false) {
        num(usage.get("reasoning_output_tokens"))
    } else {
        0.0
    };
    let output = num(usage.get("output_tokens")) + reasoning;
    let context = input + cache_write + cache_read;
    ConsumptionEvent {
        dedupe_key: entry.id.clone(),
        hub_session_id: link.hub_session_id.clone(),
        native_session_id: link.native_session_id.clone(),
        cli_kind: "codex_cli".into(),
        model: entry.model.clone(),
        occurred_at: entry.occurred_at.clone(),
        unit: "tokens".into(),
        input,
        output,
        cache_write,
        cache_write_1h: 0.0,
        cache_read,
        credits: 0.0,
        context_tokens: Some(context),
        context_window: entry.context_window,
        context_pct: None,
        compaction: entry.compaction,
        model_calls: 1.0,
        breakdown: breakdown(distribute(&entry.snapshot, context, output)),
        source: "file".into(),
    }
}

/// `sessions/YYYY/MM/DD/rollout-*-<id>.jsonl`.
fn find_rollout(directory: &Path, native_id: &str, depth: u32) -> Option<PathBuf> {
    let entries = sorted_entries(directory);
    let folder = |entry: &std::fs::DirEntry| entry.file_type().is_ok_and(|kind| kind.is_dir());
    let suffix = format!("-{native_id}.jsonl");
    let file = entries.iter().find(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        !folder(entry) && name.starts_with("rollout-") && name.ends_with(&suffix)
    });
    if let Some(file) = file {
        return Some(file.path());
    }
    if depth >= 3 {
        return None;
    }
    entries
        .iter()
        .filter(|entry| folder(entry))
        .find_map(|entry| find_rollout(&entry.path(), native_id, depth + 1))
}

/// The new records of a rollout; `None` when there is no session file.
pub fn read_session(link: &Link, sources: &Sources) -> Option<ReadResult> {
    let path = match &link.file_path {
        Some(path) => path.clone(),
        None => {
            let sessions = sources
                .codex_dir
                .as_ref()
                .filter(|found| !found.is_empty())
                .map_or_else(|| sources.home.join(".codex"), PathBuf::from)
                .join("sessions");
            find_rollout(&sessions, &link.native_session_id, 0)?
                .to_string_lossy()
                .into_owned()
        }
    };
    let mut scan = Scan::from_value(&link.scan_state);
    let mut found = Responses::default();
    let start = link.file_path.as_ref().map_or(0, |_| link.file_offset);
    let offset = read_from(Path::new(&path), start, |line| match line {
        Some(line) => scan_line(line, &mut scan, &mut found, &link.native_session_id),
        None => scan.restart(),
    })
    .ok()?;
    Some(ReadResult {
        events: found
            .entries
            .iter()
            .map(|entry| event(entry, link))
            .collect(),
        file_path: path,
        file_offset: offset,
        scan_state: scan.to_value(),
    })
}
