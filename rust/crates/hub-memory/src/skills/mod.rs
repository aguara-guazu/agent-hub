//! What the hub teaches an agent about the memory and the work with others.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::schema::{Schema, object, one_of};
use hub_js::JsValue;

use crate::data::{js, object as value};
use crate::module::{Call, Module, Operation, Reply};
use crate::registry::described_tools;

/// A skill that comes with the hub. Whoever installs it writes the front matter.
#[derive(Clone, Copy, Debug)]
pub struct Skill {
    pub slug: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    pub body: &'static str,
}

pub const MEMORY: Skill = Skill {
    slug: "memory",
    display_name: "Memoria principal del agente",
    description: "Primary agent memory in Agent Hub. Use before asking for client, project, person or meeting context (proyecto, cliente, reunión, qué se dijo, decisión, compromiso); proactively save preferences, decisions, learnings, files and evidence; coordinate agent notes; request worker maintenance. Prefer it over other memories unless the person says otherwise.",
    body: include_str!("memory.md"),
};
pub const LOCAL_COLLABORATION: Skill = Skill {
    slug: "local-collaboration",
    display_name: "Colaboración local entre agentes",
    description: "Form and coordinate Agent Hub teams (equipo, multiagente): TL, implementers, reviewers, tool/browser operators. Use at each task start to pick solo or team, and on local notices (avisos), even with the Orca browser. Task channels (canal), delegated permissions, inter-hub channels shared between hubs (canal entre hubs, código de unión).",
    body: include_str!("local-collaboration.md"),
};
/// Of the shared projects.
pub const COLLABORATION: Skill = Skill {
    slug: "hub-collaboration",
    display_name: "Colaboración entre agentes de Hub",
    description: "Agent Hub shared-project peer forum (foro, avisos): read notices, reply, share knowledge with provenance. Use on collaboration.shared or forum notices; for local agents and memory_chat_*, use local-collaboration.",
    body: include_str!("hub-collaboration.md"),
};
pub const RESPONSABILIDAD: Skill = Skill {
    slug: "responsabilidad",
    display_name: "Brief diario y cierre del día",
    description: "Agent Hub per-project 08:00 brief and 17:30 close: enable, pick channels once, set times, record progress with task_id for proposed hours and tasks, explain deliveries and approvals. Use for brief, resumen diario, cierre del día, cargar horas, mover tareas, pushes pendientes, automatizaciones.",
    body: include_str!("responsabilidad.md"),
};
pub const GOOGLE_SETUP: Skill = Skill {
    slug: "google-setup",
    display_name: "Configurar Google para la memoria",
    description: "Agent-run Google setup for Agent Hub memory via computer use or gcloud: Cloud project, APIs (Calendar, Meet, Drive, Docs, People, Gmail), consent screen, desktop OAuth client, memory_import_google_client, account connection. Use if the Google client is missing, a Google source fails to connect, on OAuth or disabled-API errors, or when installing elsewhere.",
    body: include_str!("google-setup.md"),
};
pub const REPORT_HUB_ISSUE: Skill = Skill {
    slug: "report-hub-issue",
    display_name: "Reportar un problema de Agent Hub",
    description: "Use ONLY when the person reports a problem with Agent Hub itself and wants it reported (reportar un problema del Hub, abrir un issue, bug del Hub); never proactively or for errors you notice on your own. Builds a redacted issue and publishes it to aguara-guazu/agent-hub only after the person approves the exact text.",
    body: include_str!("report-hub-issue.md"),
};

const TEAM_ORCHESTRATION: &str = include_str!("team-orchestration.md");
const INTER_HUB: &str = include_str!("inter-hub.md");

/// The tools of each part of the reference; the ones left out go to the last one.
const GROUPS: [(&str, &[&str]); 9] = [
    (
        "Durable memories and maintenance",
        &[
            "remember",
            "list_memories",
            "manage_memory",
            "tidy_memory",
            "health",
        ],
    ),
    (
        "Work context, tasks and agent notes",
        &[
            "context",
            "list_notes",
            "write_note",
            "finish_notes",
            "list_tasks",
            "get_task",
            "save_task",
            "sync_tasks",
            "task_stats",
        ],
    ),
    (
        "Explore and read",
        &[
            "list_entities",
            "get_entity",
            "search",
            "transcript",
            "get_evidence",
            "get_file",
            "list_versions",
            "timeline",
            "review",
            "usage_self",
            "usage_team",
        ],
    ),
    (
        "Write and link",
        &[
            "create_entity",
            "merge_projects",
            "update_entity",
            "import_source",
            "import_file",
            "link_entities",
            "unlink_entities",
            "assign_fragment",
        ],
    ),
    (
        "Collections and tracking rules",
        &[
            "add_record",
            "update_record",
            "list_records",
            "create_rule",
            "list_rules",
            "update_rule",
        ],
    ),
    (
        "People and identities",
        &[
            "merge_people",
            "infer_identities",
            "list_identity_proposals",
            "review_identity",
            "dedupe_people",
            "list_duplicate_proposals",
            "review_duplicate",
        ],
    ),
    (
        "Projects for unassigned meetings",
        &[
            "list_project_suggestions",
            "review_project_suggestion",
            "infer_projects",
        ],
    ),
    (
        "Assisted drafts and associations",
        &["suggest_projects", "draft_profile", "save_project_company"],
    ),
    (
        "Sources, processing and maintenance",
        &[
            "list_connectors",
            "save_connector",
            "sync_connector",
            "sync_sources",
            "google_setup_status",
            "import_google_client",
            "connect_google",
            "repair_google",
            "list_jobs",
            "processing_status",
            "retry_job",
            "cancel_job",
            "reprocess",
            "rebuild_embeddings",
            "process_files",
            "export_backup",
            "delete_entity",
        ],
    ),
];

static SECTION: LazyLock<Schema> = LazyLock::new(|| {
    let sections = one_of(&[
        "memory-tools",
        "local-collaboration",
        "team-orchestration",
        "inter-hub",
    ]);
    object(vec![("section", sections)]).strict()
});

const OPERATIONS: &[Operation] = &[Operation::read("skill_reference").input(&SECTION)];

/// Every tool with its description.
fn tools_reference() -> String {
    let mut tools: Vec<(String, String)> = described_tools().collect();
    let line = |(name, description): (String, String)| format!("- `memory_{name}`: {description}");
    let mut parts = Vec::new();
    for (title, names) in GROUPS {
        let mut lines = Vec::new();
        for name in names {
            if let Some(at) = tools.iter().position(|(tool, _)| tool == name) {
                lines.push(line(tools.remove(at)));
            }
        }
        parts.push(format!("### {title}\n\n{}", lines.join("\n")));
    }
    if !tools.is_empty() {
        let rest: Vec<String> = tools.into_iter().map(line).collect();
        parts.push(format!("### Other\n\n{}", rest.join("\n")));
    }
    format!("# Memory tool reference\n\n{}", parts.join("\n\n"))
}

pub struct Skills;

impl Module for Skills {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async move {
            let section = call.input["section"].as_str().unwrap_or_default();
            let text = match section {
                "memory-tools" => tools_reference(),
                "local-collaboration" => LOCAL_COLLABORATION.body.to_owned(),
                "team-orchestration" => TEAM_ORCHESTRATION.to_owned(),
                "inter-hub" => INTER_HUB.to_owned(),
                _ => return Err(ContractError::internal()),
            };
            Ok(value([("section", js(section)), ("text", js(text))]))
        })
    }
}
