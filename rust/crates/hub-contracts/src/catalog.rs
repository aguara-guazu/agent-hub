//! `catalog-restore.ts`, `entity-summary.ts`, `unmanaged.ts` and the skill archive limits of `skill-files.ts`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::text_enum;

/// Window of `POST /api/catalog/{servers,skills}/:id/restore`; afterwards the resource is purged with its OAuth file.
pub const CATALOG_RESTORE_WINDOW_MS: u64 = 30 * 60_000;
/// Window of `POST /api/memory/schedules/:id/restore`.
pub const SCHEDULE_RESTORE_WINDOW_MS: u64 = 10 * 60_000;
/// Body limit of `POST /api/catalog/skills/import`.
pub const SKILL_ZIP_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const SKILL_MD_MAX_BYTES: usize = 1024 * 1024;
pub const SKILL_ZIP_MAX_ENTRIES: usize = 1000;
/// People carried by a project summary; `people_count` holds the total.
pub const ENTITY_SUMMARY_PEOPLE: usize = 5;
pub const UNMANAGED_MAX_ITEMS: usize = 200;
pub const UNMANAGED_MAX_NAME: usize = 200;
pub const UNMANAGED_MAX_PATH: usize = 1024;

text_enum!(RestorePreviousState { Active = "active", Paused = "paused" });

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScheduleRestoreInfo {
    pub previous_state: RestorePreviousState,
    pub constraint_lifted: bool,
    /// Runs the cancellation skipped or aborted; they are not resumed.
    pub aborted_runs: Vec<String>,
    pub aborted_runs_resumed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EntityRef {
    pub id: String,
    pub kind: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TitledRef {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub company: Option<TitledRef>,
    /// Linked content by kind, archived excluded.
    pub content_by_kind: Map<String, Value>,
    pub content_total: i64,
    /// People linked to the project or participating in its content.
    pub people: Vec<TitledRef>,
    pub people_count: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FactSummary {
    pub source: Option<EntityRef>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EntitySummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fact: Option<FactSummary>,
}

/// A client's MCP server entry outside the hub. Commands, URLs and variables do not travel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnmanagedServer {
    pub name: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnmanagedSkill {
    pub slug: String,
    pub path: String,
    pub linked: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnmanagedInventoryError {
    pub path: String,
    pub reason: String,
}

/// `unmanaged` field of `POST /api/sync/report`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnmanagedInventory {
    pub checked_at: String,
    pub servers: Vec<UnmanagedServer>,
    pub skills: Vec<UnmanagedSkill>,
    pub errors: Vec<UnmanagedInventoryError>,
    /// Cut at `UNMANAGED_MAX_ITEMS`.
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalUnmanagedServer {
    pub name: String,
    pub path: String,
    pub catalog_server_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalUnmanagedSkill {
    pub slug: String,
    pub path: String,
    pub linked: bool,
    pub catalog_skill_id: Option<String>,
}

/// `unmanaged` of each client in `GET /api/local/overview`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalUnmanaged {
    pub checked_at: String,
    pub servers: Vec<LocalUnmanagedServer>,
    pub skills: Vec<LocalUnmanagedSkill>,
    pub errors: Vec<UnmanagedInventoryError>,
    pub truncated: bool,
}
