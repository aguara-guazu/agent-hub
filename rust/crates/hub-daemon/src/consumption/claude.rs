//! Claude Code sessions and their subagents (`usage-consumption/claude.ts`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use hub_contracts::usage::{ConsumptionEvent, classify_tool};
use hub_js::JsValue;

use super::Sources;
use super::files::{
    Link, ReadResult, blocks, breakdown, num, occurred_at, parse_line, read_from, string,
    text_length, units,
};
use super::origins::{Chars, distribute};
use crate::js::{object, set, text};

/// The state of one file: a session, or a subagent with its own characters.
#[derive(Clone, Default)]
struct Scan {
    chars: Chars,
    tools: Vec<(String, String)>,
    pending_compaction: bool,
}

impl Scan {
    fn from_value(value: &JsValue) -> Self {
        let tools = match value.get("tools") {
            Some(JsValue::Object(entries)) => entries
                .iter()
                .filter_map(|(id, name)| Some((id.to_string_lossy(), string(Some(name))?)))
                .collect(),
            _ => Vec::new(),
        };
        Self {
            chars: Chars::from_value(value.get("chars")),
            tools,
            pending_compaction: value.get("pending_compaction") == Some(&JsValue::Bool(true)),
        }
    }

    fn to_value(&self) -> JsValue {
        let mut tools = object([]);
        for (id, name) in &self.tools {
            set(&mut tools, id, text(name));
        }
        object([
            ("chars", self.chars.to_value()),
            ("tools", tools),
            ("pending_compaction", JsValue::Bool(self.pending_compaction)),
        ])
    }

    fn restart(&mut self) {
        *self = Self::default();
    }
}

struct Pending {
    /// Shared by every file, so a response counts once even when several files hold it.
    dedupe_key: String,
    model: Option<String>,
    occurred_at: String,
    usage: JsValue,
    compaction: bool,
    snapshot: Chars,
    subagent: bool,
}

/// The last usage of each message of each file, in order of appearance.
#[derive(Default)]
struct Responses {
    index: HashMap<String, usize>,
    entries: Vec<Pending>,
}

fn scan_line(line: &str, scan: &mut Scan, found: &mut Responses, file: &str, subagent: bool) {
    let Some(row) = parse_line(line) else {
        return;
    };
    let message = row
        .get("message")
        .filter(|message| matches!(message, JsValue::Object(_)));
    if row.get("isCompactSummary") == Some(&JsValue::Bool(true)) {
        let length = text_length(message.and_then(|message| message.get("content")));
        scan.chars = Chars(vec![("compaction".into(), length)]);
        scan.pending_compaction = true;
        return;
    }
    let Some(message) = message else {
        return;
    };
    let content = message.get("content");
    let kind = string(row.get("type"));
    let id = string(message.get("id"));
    if let (Some("assistant"), Some(id)) = (kind.as_deref(), id) {
        for block in blocks(content) {
            match string(block.get("type")).as_deref() {
                Some("text" | "thinking") => {
                    let body = block
                        .get("text")
                        .filter(|body| **body != JsValue::Null)
                        .or_else(|| block.get("thinking"));
                    scan.chars.add("model", units(body).unwrap_or(0.0));
                }
                Some("tool_use") => {
                    let input = block
                        .get("input")
                        .filter(|input| **input != JsValue::Null)
                        .map_or_else(|| "{}".into(), hub_js::stringify);
                    scan.chars.add("model", input.encode_utf16().count() as f64);
                    let named = (string(block.get("id")), string(block.get("name")));
                    if let (Some(id), Some(name)) = named
                        && !id.is_empty()
                        && !name.is_empty()
                    {
                        match scan.tools.iter_mut().find(|(known, _)| *known == id) {
                            Some(entry) => entry.1 = name,
                            None => scan.tools.push((id, name)),
                        }
                    }
                }
                _ => {}
            }
        }
        let Some(usage @ (JsValue::Object(_) | JsValue::Array(_))) = message.get("usage") else {
            return;
        };
        let key = format!("{file}|{id}");
        if let Some(at) = found.index.get(&key) {
            let existing = &mut found.entries[*at];
            existing.usage = usage.clone();
            existing.snapshot = scan.chars.clone();
            return;
        }
        let compaction = std::mem::take(&mut scan.pending_compaction);
        found.index.insert(key, found.entries.len());
        found.entries.push(Pending {
            dedupe_key: format!("cc:{id}"),
            model: string(message.get("model")),
            occurred_at: occurred_at(&row),
            usage: usage.clone(),
            compaction,
            snapshot: scan.chars.clone(),
            subagent,
        });
    } else if kind.as_deref() == Some("user") {
        if let Some(length) = units(content) {
            scan.chars.add("person", length);
            return;
        }
        for block in blocks(content) {
            match string(block.get("type")).as_deref() {
                Some("text") => {
                    scan.chars
                        .add("person", units(block.get("text")).unwrap_or(0.0));
                }
                Some("tool_result") => {
                    let id = string(block.get("tool_use_id")).filter(|id| !id.is_empty());
                    let name = id
                        .as_ref()
                        .and_then(|id| scan.tools.iter().find(|(known, _)| known == id))
                        .map_or("", |(_, name)| name.as_str());
                    let origin = classify_tool(name, None);
                    scan.chars.add(origin, text_length(block.get("content")));
                    if let Some(id) = id {
                        scan.tools.retain(|(known, _)| *known != id);
                    }
                }
                _ => {}
            }
        }
    }
}

fn event(entry: &Pending, link: &Link) -> ConsumptionEvent {
    let usage = &entry.usage;
    let input = num(usage.get("input_tokens"));
    let output = num(usage.get("output_tokens"));
    let cache_write = num(usage.get("cache_creation_input_tokens"));
    let cache_write_1h = cache_write.min(num(usage
        .get("cache_creation")
        .and_then(|creation| creation.get("ephemeral_1h_input_tokens"))));
    let cache_read = num(usage.get("cache_read_input_tokens"));
    let context = input + cache_write + cache_read;
    ConsumptionEvent {
        dedupe_key: entry.dedupe_key.clone(),
        hub_session_id: link.hub_session_id.clone(),
        native_session_id: link.native_session_id.clone(),
        cli_kind: "claude_code".into(),
        model: entry.model.clone(),
        occurred_at: entry.occurred_at.clone(),
        unit: "tokens".into(),
        input,
        output,
        cache_write,
        cache_write_1h,
        cache_read,
        credits: 0.0,
        // A subagent does not report the context window of the session.
        context_tokens: (!entry.subagent).then_some(context),
        context_window: None,
        context_pct: None,
        compaction: entry.compaction,
        model_calls: 1.0,
        breakdown: breakdown(distribute(&entry.snapshot, context, output)),
        source: "file".into(),
    }
}

/// The entries of a folder in the order `readdir` of 1.0.x lists them.
pub(crate) fn sorted_entries(directory: &Path) -> Vec<std::fs::DirEntry> {
    let mut entries: Vec<_> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    entries
}

fn find_main_file(native_id: &str, sources: &Sources) -> Option<PathBuf> {
    let projects = sources
        .claude_dir
        .as_ref()
        .filter(|found| !found.is_empty())
        .map_or_else(|| sources.home.join(".claude"), PathBuf::from)
        .join("projects");
    sorted_entries(&projects)
        .into_iter()
        .map(|entry| entry.path().join(format!("{native_id}.jsonl")))
        .find(|candidate| candidate.is_file())
}

fn subagent_files(main: &str, native_id: &str) -> Vec<PathBuf> {
    let suffix = format!("{native_id}.jsonl");
    let folder = main.get(..main.len().saturating_sub(suffix.len()));
    let Some(folder) = folder else {
        return Vec::new();
    };
    let directory = Path::new(folder).join(native_id).join("subagents");
    sorted_entries(&directory)
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(".jsonl"))
        .collect()
}

fn members(value: Option<&JsValue>) -> JsValue {
    match value {
        Some(found @ JsValue::Object(_)) => found.clone(),
        _ => object([]),
    }
}

/// The new lines of a session and its subagents; `None` when there is no session file.
pub fn read_session(link: &Link, sources: &Sources) -> Option<ReadResult> {
    let main = match &link.file_path {
        Some(path) => path.clone(),
        None => find_main_file(&link.native_session_id, sources)?
            .to_string_lossy()
            .into_owned(),
    };
    let mut scan = Scan::from_value(&link.scan_state);
    let mut offsets = members(link.scan_state.get("offsets"));
    let mut subagents = members(link.scan_state.get("subagents"));
    let mut found = Responses::default();
    let start = link.file_path.as_ref().map_or(0, |_| link.file_offset);
    let offset = read_from(Path::new(&main), start, |line| match line {
        Some(line) => scan_line(line, &mut scan, &mut found, &main, false),
        None => scan.restart(),
    })
    .ok()?;
    for path in subagent_files(&main, &link.native_session_id) {
        let path = path.to_string_lossy().into_owned();
        let mut own = subagents
            .get(&path)
            .map(Scan::from_value)
            .unwrap_or_default();
        let mut entries = Responses::default();
        let start = num(offsets.get(&path)) as u64;
        let next = read_from(Path::new(&path), start, |line| match line {
            Some(line) => scan_line(line, &mut own, &mut entries, &path, true),
            None => own.restart(),
        });
        let Ok(next) = next else {
            continue;
        };
        found.entries.append(&mut entries.entries);
        set(&mut subagents, &path, own.to_value());
        set(&mut offsets, &path, JsValue::Number(next as f64));
    }
    let events = found
        .entries
        .iter()
        .map(|entry| event(entry, link))
        .collect();
    let mut state = scan.to_value();
    set(&mut state, "offsets", offsets);
    set(&mut state, "subagents", subagents);
    Some(ReadResult {
        events,
        file_path: main,
        file_offset: offset,
        scan_state: state,
    })
}
