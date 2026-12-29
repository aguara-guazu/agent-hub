//! `policy.ts`: the indexed view of a policy snapshot and the exposure decision at call time.
//!
//! Listing is cache, calling is policy: `tools/list` answers from the cached snapshot and
//! `tools/call` consults the current one again. A denial is a tool result with `isError`, never a
//! protocol error, so the model reads the reason.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use hub_contracts::core::{build_exposed_name, sha256};
use hub_js::{JsValue, KeyOrder, locale_compare};
use serde_json::{Value, json};

use crate::spec::{UpstreamSpec, text_or};

pub const DECISION_ALLOW: &str = "allow";
pub const DECISION_DENY: &str = "deny";

/// Cadence of `reload` while idle. A gateway runs per open client, so wakeups are kept rare.
pub const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Digest of the arguments of a call, reported in their place.
pub fn args_digest(arguments: Option<&JsValue>) -> String {
    let empty = JsValue::Object(Vec::new());
    let arguments = arguments
        .filter(|value| **value != JsValue::Null)
        .unwrap_or(&empty);
    sha256(hub_js::canonical(arguments, KeyOrder::Locale).as_bytes())
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExposedTool {
    pub exposed_name: String,
    pub server_slug: String,
    pub tool_name: String,
    pub title: String,
    pub description: String,
    pub input_schema: Value,
    pub definition_hash: String,
    pub server_id: String,
    pub tool_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeniedTool {
    pub exposed_name: String,
    pub slug: String,
    pub resource_id: String,
    pub source: String,
    pub detail: String,
    pub locked_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillOrigin {
    /// The body travels in the snapshot.
    Hub,
    /// The skill lives in the person's library at `source_path`.
    External,
}

/// A skill enabled for the agent, as `use_skill` delivers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExposedSkill {
    pub slug: String,
    pub display_name: String,
    pub description: String,
    pub body: String,
    pub source: SkillOrigin,
    pub source_path: String,
}

pub fn denial_message(denied: &DeniedTool) -> String {
    let name = &denied.exposed_name;
    let mut parts = vec![
        format!("The hub turned off tool '{name}' for this agent; the call did not run."),
        "This CLI shows a stale list; the current hub decision prevails.".to_owned(),
    ];
    if !denied.detail.is_empty() {
        parts.push(format!("Reason: {}.", denied.detail));
    }
    if !denied.source.is_empty() {
        parts.push(format!("Deciding level: {}.", denied.source));
    }
    if let Some(level) = denied.locked_at.as_ref().filter(|level| !level.is_empty()) {
        parts.push(format!("Locked at level {level}."));
    }
    parts.push(format!(
        "Details: 'agenthub why {name}'. Re-enable it in the hub panel."
    ));
    parts.join(" ")
}

pub fn server_off_message(exposed_name: &str, server: &DeniedTool) -> String {
    let mut parts = vec![format!(
        "The hub turned off MCP server '{}' for this client; tool '{exposed_name}' is not exposed and did not run.",
        server.slug
    )];
    let reason = server.detail.trim();
    if !reason.is_empty() {
        parts.push(format!("Reason: {}.", reason.trim_end_matches('.')));
    }
    if !server.source.is_empty() {
        parts.push(format!("Deciding level: {}.", server.source));
    }
    parts.push("Re-enable the server in the hub panel.".to_owned());
    parts.join(" ")
}

pub fn unknown_tool_message(exposed_name: &str) -> String {
    format!(
        "The hub exposes no tool named '{exposed_name}' for this agent. \
         This CLI may show a stale list, or the tool left the catalog. \
         List tools again for the current ones."
    )
}

/// The snapshot payload does not have the shape of a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidSnapshot;

fn entries(value: Option<&Value>) -> Result<&[Value], InvalidSnapshot> {
    match value {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) if items.iter().all(|item| !item.is_null()) => Ok(items),
        Some(_) => Err(InvalidSnapshot),
    }
}

/// An immutable snapshot indexed by exposed name; a policy change replaces the whole view.
#[derive(Default)]
pub struct SnapshotView {
    pub agent_instance_id: String,
    pub cli_kind: String,
    pub snapshot_hash: String,
    pub generated_at: String,
    pub user_email: String,
    /// Ordered by exposed name.
    pub tools: Vec<ExposedTool>,
    /// Ordered by slug.
    pub skills: Vec<ExposedSkill>,
    specs: BTreeMap<String, UpstreamSpec>,
    denied: HashMap<String, DeniedTool>,
    denied_servers: HashMap<String, DeniedTool>,
    denied_skills: HashMap<String, DeniedTool>,
    by_name: HashMap<String, usize>,
}

impl SnapshotView {
    /// The view before the first snapshot: nothing is exposed.
    pub fn empty(agent_instance_id: &str) -> Self {
        Self {
            agent_instance_id: agent_instance_id.to_owned(),
            ..Self::default()
        }
    }

    pub fn from_snapshot(payload: &Value) -> Result<Self, InvalidSnapshot> {
        if payload.is_null() {
            return Err(InvalidSnapshot);
        }
        let top = |name: &str| text_or(payload.get(name), "");
        let mut view = Self {
            agent_instance_id: top("agent_instance_id"),
            cli_kind: top("cli_kind"),
            snapshot_hash: top("snapshot_hash"),
            generated_at: top("generated_at"),
            user_email: top("user_email"),
            ..Self::default()
        };
        for server in entries(payload.get("servers"))? {
            let slug = text_or(server.get("slug"), "undefined");
            view.specs
                .insert(slug.clone(), UpstreamSpec::from_snapshot(server));
            for tool in entries(server.get("tools"))? {
                let field = |name: &str, default: &str| text_or(tool.get(name), default);
                view.tools.push(ExposedTool {
                    exposed_name: field("exposed_name", "undefined"),
                    server_slug: slug.clone(),
                    tool_name: field("name", "undefined"),
                    title: field("title", ""),
                    description: field("description", ""),
                    input_schema: tool
                        .get("input_schema")
                        .filter(|schema| !schema.is_null())
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                    definition_hash: field("definition_hash", ""),
                    server_id: text_or(server.get("id"), ""),
                    tool_id: field("id", ""),
                });
            }
        }
        view.tools
            .sort_by(|a, b| locale_compare(&a.exposed_name, &b.exposed_name));
        view.by_name = view
            .tools
            .iter()
            .enumerate()
            .map(|(index, tool)| (tool.exposed_name.clone(), index))
            .collect();

        for skill in entries(payload.get("skills"))? {
            let field = |name: &str| text_or(skill.get(name), "");
            let slug = field("slug");
            if slug.is_empty() {
                continue;
            }
            let source_path = field("source_path");
            let external = skill.get("source").and_then(Value::as_str) == Some("external")
                && !source_path.is_empty();
            view.skills.push(ExposedSkill {
                slug,
                display_name: field("display_name"),
                description: field("description"),
                body: field("body"),
                source: if external {
                    SkillOrigin::External
                } else {
                    SkillOrigin::Hub
                },
                source_path,
            });
        }
        view.skills.sort_by(|a, b| locale_compare(&a.slug, &b.slug));

        for item in entries(payload.get("denied"))? {
            view.index_denied(item);
        }
        Ok(view)
    }

    fn index_denied(&mut self, item: &Value) {
        let field = |name: &str| text_or(item.get(name), "");
        let slug = field("slug");
        let entry = |exposed_name: String| DeniedTool {
            exposed_name,
            slug: slug.clone(),
            resource_id: field("resource_id"),
            source: field("source"),
            detail: field("detail"),
            locked_at: item
                .get("locked_at")
                .filter(|level| !level.is_null())
                .map(|level| text_or(Some(level), "")),
        };
        match item.get("resource_type").and_then(Value::as_str) {
            Some("skill") if !slug.is_empty() => {
                self.denied_skills.insert(slug.clone(), entry(slug.clone()));
            }
            Some("mcp_server") if !slug.is_empty() => {
                self.denied_servers
                    .insert(slug.clone(), entry(slug.clone()));
            }
            Some("mcp_tool") => {
                let name = match item.get("exposed").and_then(Value::as_str) {
                    Some(exposed) if !exposed.is_empty() => exposed.to_owned(),
                    _ => match slug.split('/').collect::<Vec<_>>().as_slice() {
                        [server, tool] => build_exposed_name(server, tool),
                        _ => slug.clone(),
                    },
                };
                self.denied.insert(name.clone(), entry(name));
            }
            _ => {}
        }
    }

    pub fn tool(&self, exposed_name: &str) -> Option<&ExposedTool> {
        self.by_name
            .get(exposed_name)
            .and_then(|index| self.tools.get(*index))
    }

    pub fn skill(&self, slug: &str) -> Option<&ExposedSkill> {
        self.skills.iter().rev().find(|skill| skill.slug == slug)
    }

    pub fn denied_skill(&self, slug: &str) -> Option<&DeniedTool> {
        self.denied_skills.get(slug)
    }

    pub fn denial_for(&self, exposed_name: &str) -> Option<&DeniedTool> {
        self.denied.get(exposed_name)
    }

    /// The turned off server that would serve the tool: `hint` first, then the longest slug
    /// prefixing the exposed name.
    pub fn denied_server_for(&self, exposed_name: &str, hint: &str) -> Option<&DeniedTool> {
        if let Some(found) = self.denied_servers.get(hint).filter(|_| !hint.is_empty()) {
            return Some(found);
        }
        self.denied_servers
            .iter()
            .filter(|(slug, _)| {
                exposed_name
                    .strip_prefix(slug.as_str())
                    .is_some_and(|rest| rest.starts_with('_'))
            })
            .max_by_key(|(slug, _)| slug.len())
            .map(|(_, server)| server)
    }

    pub fn spec_for(&self, server_slug: &str) -> Option<&UpstreamSpec> {
        self.specs.get(server_slug)
    }

    /// Ordered by slug.
    pub fn upstreams(&self) -> impl Iterator<Item = &UpstreamSpec> {
        self.specs.values()
    }

    /// One sentence about the state of a tool, as `agenthub why` shows it.
    pub fn explain(&self, exposed_name: &str, server_slug: &str) -> String {
        if let Some(tool) = self.tool(exposed_name) {
            return format!(
                "'{exposed_name}' esta disponible: la sirve el server '{}' como '{}'.",
                tool.server_slug, tool.tool_name
            );
        }
        if let Some(denied) = self.denial_for(exposed_name) {
            return denial_message(denied);
        }
        match self.denied_server_for(exposed_name, server_slug) {
            Some(server) => server_off_message(exposed_name, server),
            None => unknown_tool_message(exposed_name),
        }
    }
}

/// The store holds a snapshot of another agent.
#[derive(Debug)]
pub struct ForeignSnapshot {
    pub expected: String,
    pub found: String,
}

impl std::fmt::Display for ForeignSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "el snapshot es del agente {} y este store es de {}",
            self.found, self.expected
        )
    }
}

impl std::error::Error for ForeignSnapshot {}

pub type PolicyListener = Box<dyn Fn(&SnapshotView) + Send + Sync>;

type Stamp = (SystemTime, u64, u64);

/// Identity of a file version. Without it every reload compares the content.
#[cfg(unix)]
fn stamp_of(info: &std::fs::Metadata) -> Option<Stamp> {
    let file_id = std::os::unix::fs::MetadataExt::ino(info);
    info.modified()
        .ok()
        .map(|modified| (modified, info.len(), file_id))
}

#[cfg(not(unix))]
fn stamp_of(_info: &std::fs::Metadata) -> Option<Stamp> {
    None
}

#[derive(Default)]
struct DiskState {
    content: String,
    stamp: Option<Stamp>,
}

/// The current snapshot of one agent, replaceable at run time.
///
/// With a path, `reload` reads the file the daemon writes for this agent. A missing, unreadable or
/// foreign file keeps the last valid view. Callers reload before every list and call, and every
/// `POLL_INTERVAL` to notice panel changes while idle.
pub struct PolicyStore {
    agent_instance_id: String,
    view: Mutex<Arc<SnapshotView>>,
    listeners: Mutex<Vec<PolicyListener>>,
    path: Option<PathBuf>,
    disk: Mutex<DiskState>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PolicyStore {
    pub fn new(agent_instance_id: &str) -> Self {
        Self {
            agent_instance_id: agent_instance_id.to_owned(),
            view: Mutex::new(Arc::new(SnapshotView::empty(agent_instance_id))),
            listeners: Mutex::default(),
            path: None,
            disk: Mutex::default(),
        }
    }

    /// A store backed by a snapshot file, already loaded when the file is valid.
    pub fn on_disk(agent_instance_id: &str, path: impl Into<PathBuf>) -> Self {
        let mut store = Self::new(agent_instance_id);
        store.path = Some(path.into());
        store.reload();
        store
    }

    pub fn agent_instance_id(&self) -> &str {
        &self.agent_instance_id
    }

    pub fn snapshot_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn current(&self) -> Arc<SnapshotView> {
        Arc::clone(&lock(&self.view))
    }

    /// Listeners run on the thread that installs the view and must not subscribe.
    pub fn subscribe(&self, listener: PolicyListener) {
        lock(&self.listeners).push(listener);
    }

    /// Installs a view. Returns `true` when the hash changed.
    pub fn replace(&self, view: SnapshotView) -> Result<bool, ForeignSnapshot> {
        if !view.agent_instance_id.is_empty() && view.agent_instance_id != self.agent_instance_id {
            return Err(ForeignSnapshot {
                expected: self.agent_instance_id.clone(),
                found: view.agent_instance_id,
            });
        }
        let view = Arc::new(view);
        let changed = {
            let mut current = lock(&self.view);
            let changed = view.snapshot_hash != current.snapshot_hash;
            *current = Arc::clone(&view);
            changed
        };
        if changed {
            for listener in lock(&self.listeners).iter() {
                listener(&view);
            }
        }
        Ok(changed)
    }

    /// Reads the file again. Returns `true` when the hash changed.
    pub fn reload(&self) -> bool {
        let Some(path) = self.path.as_deref() else {
            return false;
        };
        let mut disk = lock(&self.disk);
        let Ok(info) = std::fs::metadata(path) else {
            return false;
        };
        let stamp = stamp_of(&info);
        if stamp.is_some() && stamp == disk.stamp {
            return false;
        }
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        disk.stamp = stamp;
        let raw = String::from_utf8_lossy(&bytes);
        if raw == disk.content {
            return false;
        }
        // Parsed as JavaScript does, which admits the lone surrogates `serde_json` refuses.
        let Some(view) = hub_js::parse(&raw)
            .ok()
            .map(|payload| payload.to_serde())
            .and_then(|payload| SnapshotView::from_snapshot(&payload).ok())
        else {
            return false;
        };
        if !view.agent_instance_id.is_empty() && view.agent_instance_id != self.agent_instance_id {
            return false;
        }
        disk.content = raw.into_owned();
        drop(disk);
        self.replace(view).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests;
