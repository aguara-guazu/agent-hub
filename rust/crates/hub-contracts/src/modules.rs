//! Module declarations and the single answer to which modules an operation, route or job needs.
//! Mirrors `packages/shared/src/modules`.

use serde::{Deserialize, Serialize};

use crate::error::ContractError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModuleId {
    Connections,
    Agents,
    Memory,
    Mcp,
    Skills,
    Transcriptions,
    Schedules,
    Sharing,
    Assistants,
}

fn by_prefix<S: serde::Serializer>(
    entries: &&[(&str, &[ModuleId])],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_map(entries.iter().copied())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleDefinition {
    pub id: ModuleId,
    pub label: &'static str,
    /// Persisted key of the on/off preference.
    pub setting: &'static str,
    pub routes: &'static [&'static str],
    /// Extra module dependencies of a route prefix, when only that surface crosses modules.
    #[serde(skip_serializing_if = "<[_]>::is_empty", serialize_with = "by_prefix")]
    pub route_requires: &'static [(&'static str, &'static [ModuleId])],
    pub destinations: &'static [&'static str],
    pub operations: &'static [&'static str],
    pub operation_prefixes: &'static [&'static str],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub requires: &'static [ModuleId],
    pub jobs: &'static [&'static str],
}

use ModuleId::{
    Agents, Assistants, Connections, Mcp, Memory, Schedules, Sharing, Skills, Transcriptions,
};

/// In the order of `appModules`; owner lists and `ModuleStates` follow it.
pub const MODULES: [ModuleDefinition; 9] = [
    ModuleDefinition {
        id: Connections,
        label: "Conexiones a servicios",
        setting: "module_connections_enabled",
        routes: &[
            "/api/memory/connectors",
            "/api/memory/google",
            "/api/memory/jira-settings",
            "/api/automations/jira-server",
            "/api/assistants/slack",
        ],
        route_requires: &[],
        destinations: &[],
        operations: &[
            "list_connectors",
            "save_connector",
            "sync_connector",
            "sync_sources",
            "repair_google",
            "google_setup_status",
            "import_google_client",
            "connect_google",
            "sync_tasks",
        ],
        operation_prefixes: &[],
        requires: &[],
        jobs: &["sync", "gmail", "google_document", "google_repair"],
    },
    ModuleDefinition {
        id: Agents,
        label: "Agentes",
        setting: "module_agents_enabled",
        routes: &[
            "/api/memory/usage",
            "/api/memory/teams",
            "/api/memory/chat",
            "/api/machines",
            "/api/collaboration",
            "/api/assistants/work",
            "/api/assistants/teams",
        ],
        route_requires: &[],
        destinations: &["/clients"],
        operations: &["resident_team"],
        operation_prefixes: &["team_", "chat_", "usage_"],
        requires: &[],
        jobs: &[],
    },
    ModuleDefinition {
        id: Memory,
        label: "Proyectos y memoria",
        setting: "module_memory_enabled",
        routes: &[
            "/api/memory/search",
            "/api/memory/files",
            "/api/memory/originals",
            "/api/memory/projects",
            "/api/memory/backups",
            "/api/memory/restore",
            "/api/memory/migration/backups",
            "/api/memory/migration/restore",
            "/api/memory/migration/recover-copy",
            "/api/memory/ai",
            "/api/memory/embeddings",
            "/api/memory/extraction-cli",
            "/api/memory/opencode",
            "/api/memory/defaults",
            "/api/memory/credentials/kiro",
            "/api/memory/credentials/deepseek",
        ],
        route_requires: &[],
        destinations: &["/projects", "/memory"],
        operations: &[
            "suggest_projects",
            "draft_profile",
            "save_project_company",
            "context",
            "list_entities",
            "get_entity",
            "create_entity",
            "merge_projects",
            "update_entity",
            "remember",
            "list_memories",
            "manage_memory",
            "tidy_memory",
            "health",
            "import_file",
            "get_file",
            "import_source",
            "search",
            "get_evidence",
            "list_versions",
            "link_entities",
            "unlink_entities",
            "merge_people",
            "add_record",
            "update_record",
            "list_records",
            "create_rule",
            "list_rules",
            "update_rule",
            "reprocess",
            "rebuild_embeddings",
            "infer_identities",
            "list_identity_proposals",
            "review_identity",
            "dedupe_people",
            "list_duplicate_proposals",
            "review_duplicate",
            "timeline",
            "list_tasks",
            "get_task",
            "save_task",
            "task_stats",
            "list_notes",
            "write_note",
            "finish_notes",
            "list_project_suggestions",
            "review_project_suggestion",
            "infer_projects",
            "review",
            "export_backup",
            "delete_entity",
            "pending_summary",
            "sync_tasks",
            "sync_sources",
            "sync_connector",
            "repair_google",
            "process_files",
            "assign_fragment",
            "project_automation_status",
            "project_automation_activate",
            "push_propose",
            "publish_source",
        ],
        operation_prefixes: &[],
        requires: &[],
        jobs: &[
            "process",
            "index_entities",
            "tidy_memory",
            "dedupe_people",
            "describe_source",
        ],
    },
    ModuleDefinition {
        id: Mcp,
        label: "Servidores MCP",
        setting: "module_mcp_enabled",
        routes: &[
            "/api/catalog/servers",
            "/api/oauth",
            "/api/memory/mcp",
            "/api/assistants/teams",
        ],
        route_requires: &[],
        destinations: &["/servers"],
        operations: &["resident_team"],
        operation_prefixes: &[],
        requires: &[],
        jobs: &[],
    },
    ModuleDefinition {
        id: Skills,
        label: "Skills",
        setting: "module_skills_enabled",
        routes: &["/api/catalog/skills", "/api/sync/external-skills"],
        route_requires: &[],
        destinations: &["/skills"],
        operations: &["skill_reference"],
        operation_prefixes: &[],
        requires: &[],
        jobs: &[],
    },
    ModuleDefinition {
        id: Transcriptions,
        label: "Transcripciones y multimedia",
        setting: "module_transcriptions_enabled",
        routes: &["/api/memory/media", "/api/memory/recordings"],
        route_requires: &[],
        destinations: &[],
        operations: &["process_files", "transcript", "assign_fragment"],
        operation_prefixes: &[],
        requires: &[],
        jobs: &["media", "recording"],
    },
    ModuleDefinition {
        id: Schedules,
        label: "Cronjobs y automatizaciones",
        setting: "automations_enabled",
        routes: &[
            "/api/memory/schedules",
            "/api/memory/schedule-constraints",
            "/api/assistants/automations",
            "/api/memory/projects/:id/automation",
            "/api/memory/projects/:id/repositories",
        ],
        route_requires: &[],
        destinations: &["/automations"],
        operations: &["push_propose"],
        operation_prefixes: &["schedule_", "project_automation_"],
        requires: &[],
        jobs: &[],
    },
    ModuleDefinition {
        id: Sharing,
        label: "Proyectos compartidos",
        setting: "module_sharing_enabled",
        routes: &["/api/memory/sharing", "/api/memory/interhub"],
        // Only the inter-hub chat also uses agents' channels; shared-project administration does not.
        route_requires: &[("/api/memory/interhub", &[Agents])],
        destinations: &[],
        operations: &[
            "publish_source",
            "resolve_shared",
            "send_message",
            "read_messages",
            "ack_message",
            "claim_work",
        ],
        operation_prefixes: &["shared_", "chat_interhub_"],
        requires: &[Memory],
        jobs: &[],
    },
    ModuleDefinition {
        id: Assistants,
        label: "Asistentes",
        setting: "module_assistants_enabled",
        routes: &["/api/assistants"],
        route_requires: &[],
        destinations: &["/assistants"],
        operations: &["resident_team"],
        operation_prefixes: &[],
        requires: &[Memory],
        jobs: &[],
    },
];

pub const CONTRACT_TRACKING_MODULES: [ModuleId; 4] = [Assistants, Memory, Connections, Mcp];

impl ModuleId {
    pub fn parse(value: &str) -> Option<Self> {
        MODULES
            .iter()
            .map(|module| module.id)
            .find(|id| id.as_str() == value)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Connections => "connections",
            Agents => "agents",
            Memory => "memory",
            Mcp => "mcp",
            Skills => "skills",
            Transcriptions => "transcriptions",
            Schedules => "schedules",
            Sharing => "sharing",
            Assistants => "assistants",
        }
    }

    pub fn definition(self) -> &'static ModuleDefinition {
        // `MODULES` is declared in the order of the variants.
        &MODULES[self as usize]
    }
}

/// On/off of every module, serialized in `appModules` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleStates {
    pub connections: bool,
    pub agents: bool,
    pub memory: bool,
    pub mcp: bool,
    pub skills: bool,
    pub transcriptions: bool,
    pub schedules: bool,
    pub sharing: bool,
    pub assistants: bool,
}

pub fn module_states(enabled: impl Fn(ModuleId) -> bool) -> ModuleStates {
    ModuleStates {
        connections: enabled(Connections),
        agents: enabled(Agents),
        memory: enabled(Memory),
        mcp: enabled(Mcp),
        skills: enabled(Skills),
        transcriptions: enabled(Transcriptions),
        schedules: enabled(Schedules),
        sharing: enabled(Sharing),
        assistants: enabled(Assistants),
    }
}

fn requirements(owners: impl IntoIterator<Item = ModuleId>) -> Vec<ModuleId> {
    let mut all = Vec::new();
    for owner in owners {
        for id in std::iter::once(owner).chain(owner.definition().requires.iter().copied()) {
            if !all.contains(&id) {
                all.push(id);
            }
        }
    }
    all
}

fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `path` is the registered route pattern, with its `:param` segments.
pub fn route_modules(path: &str) -> Vec<ModuleId> {
    let mut owners: Vec<ModuleId> = MODULES
        .iter()
        .filter(|module| module.routes.iter().any(|prefix| under(path, prefix)))
        .map(|module| module.id)
        .collect();
    // A route may cross into another module without making its whole owner depend on it.
    for module in &MODULES {
        if !owners.contains(&module.id) {
            continue;
        }
        for (prefix, required) in module.route_requires {
            if under(path, prefix) {
                for id in *required {
                    if !owners.contains(id) {
                        owners.push(*id);
                    }
                }
            }
        }
    }
    requirements(owners)
}

pub fn destination_module(path: &str) -> Option<ModuleId> {
    MODULES
        .iter()
        .find(|module| module.destinations.iter().any(|prefix| under(path, prefix)))
        .map(|module| module.id)
}

pub fn operation_modules(name: &str) -> Vec<ModuleId> {
    requirements(
        MODULES
            .iter()
            .filter(|module| {
                module.operations.contains(&name)
                    || module
                        .operation_prefixes
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
            })
            .map(|module| module.id),
    )
}

pub fn job_owner(kind: &str) -> Option<ModuleId> {
    MODULES
        .iter()
        .find(|module| module.jobs.contains(&kind))
        .map(|module| module.id)
}

/// Imports and inference write into project memory, so a queued job waits while either module is off.
pub fn job_modules(kind: &str) -> Vec<ModuleId> {
    match job_owner(kind) {
        Some(owner) if owner != Memory => vec![owner, Memory],
        _ => vec![Memory],
    }
}

/// Routes that stay reachable with their module off: the desktop reads the preference and stores a finished
/// capture, and the MCP endpoint authenticates its own credential before refusing.
pub fn route_is_exempt(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        (
            "GET",
            "/api/memory/recordings/settings" | "/api/memory/recordings/upcoming"
        ) | ("POST", "/api/memory/recordings")
            | (_, "/api/memory/mcp")
    )
}

#[derive(Debug, PartialEq, Eq)]
pub struct Disabled {
    pub module: ModuleId,
    pub error: ContractError,
}

/// The first module of `required` that is off.
pub fn ensure_enabled(
    required: &[ModuleId],
    enabled: impl Fn(ModuleId) -> bool,
) -> Result<(), Disabled> {
    match required.iter().copied().find(|id| !enabled(*id)) {
        None => Ok(()),
        Some(module) => Err(Disabled {
            module,
            error: ContractError::coded(
                409,
                format!(
                    "El módulo «{}» está desactivado en Ajustes",
                    module.definition().label
                ),
                "module_disabled",
            ),
        }),
    }
}

/// Operation guard of the memory service. A task saved with its Jira counterpart also needs connections.
pub fn ensure_operation(
    name: &str,
    has_jira: bool,
    enabled: impl Fn(ModuleId) -> bool,
) -> Result<(), Disabled> {
    let mut required = operation_modules(name);
    if name == "save_task" && has_jira {
        required.push(Connections);
    }
    ensure_enabled(&required, enabled)
}
