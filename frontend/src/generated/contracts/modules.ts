// Generated from the Rust crate hub-contracts. Do not edit.

export type ModuleId = "connections" | "agents" | "memory" | "mcp" | "skills" | "transcriptions" | "schedules" | "sharing" | "assistants"

export type ModuleStates = Record<ModuleId, boolean>

export const appModules = [
  {
    "id": "connections",
    "label": "Conexiones a servicios",
    "setting": "module_connections_enabled",
    "routes": [
      "/api/memory/connectors",
      "/api/memory/google",
      "/api/memory/jira-settings",
      "/api/automations/jira-server",
      "/api/assistants/slack"
    ],
    "destinations": [],
    "operations": [
      "list_connectors",
      "save_connector",
      "sync_connector",
      "sync_sources",
      "repair_google",
      "google_setup_status",
      "import_google_client",
      "connect_google",
      "sync_tasks"
    ],
    "operationPrefixes": [],
    "jobs": [
      "sync",
      "gmail",
      "google_document",
      "google_repair"
    ]
  },
  {
    "id": "agents",
    "label": "Agentes",
    "setting": "module_agents_enabled",
    "routes": [
      "/api/memory/usage",
      "/api/memory/teams",
      "/api/memory/chat",
      "/api/machines",
      "/api/collaboration",
      "/api/assistants/work",
      "/api/assistants/teams"
    ],
    "destinations": [
      "/clients"
    ],
    "operations": [
      "resident_team"
    ],
    "operationPrefixes": [
      "team_",
      "chat_",
      "usage_"
    ],
    "jobs": []
  },
  {
    "id": "memory",
    "label": "Proyectos y memoria",
    "setting": "module_memory_enabled",
    "routes": [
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
      "/api/memory/credentials/deepseek"
    ],
    "destinations": [
      "/projects",
      "/memory"
    ],
    "operations": [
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
      "publish_source"
    ],
    "operationPrefixes": [],
    "jobs": [
      "process",
      "index_entities",
      "tidy_memory",
      "dedupe_people",
      "describe_source"
    ]
  },
  {
    "id": "mcp",
    "label": "Servidores MCP",
    "setting": "module_mcp_enabled",
    "routes": [
      "/api/catalog/servers",
      "/api/oauth",
      "/api/memory/mcp",
      "/api/assistants/teams"
    ],
    "destinations": [
      "/servers"
    ],
    "operations": [
      "resident_team"
    ],
    "operationPrefixes": [],
    "jobs": []
  },
  {
    "id": "skills",
    "label": "Skills",
    "setting": "module_skills_enabled",
    "routes": [
      "/api/catalog/skills",
      "/api/sync/external-skills"
    ],
    "destinations": [
      "/skills"
    ],
    "operations": [
      "skill_reference"
    ],
    "operationPrefixes": [],
    "jobs": []
  },
  {
    "id": "transcriptions",
    "label": "Transcripciones y multimedia",
    "setting": "module_transcriptions_enabled",
    "routes": [
      "/api/memory/media",
      "/api/memory/recordings"
    ],
    "destinations": [],
    "operations": [
      "process_files",
      "transcript",
      "assign_fragment"
    ],
    "operationPrefixes": [],
    "jobs": [
      "media",
      "recording"
    ]
  },
  {
    "id": "schedules",
    "label": "Cronjobs y automatizaciones",
    "setting": "automations_enabled",
    "routes": [
      "/api/memory/schedules",
      "/api/memory/schedule-constraints",
      "/api/assistants/automations",
      "/api/memory/projects/:id/automation",
      "/api/memory/projects/:id/repositories"
    ],
    "destinations": [
      "/automations"
    ],
    "operations": [
      "push_propose"
    ],
    "operationPrefixes": [
      "schedule_",
      "project_automation_"
    ],
    "jobs": []
  },
  {
    "id": "sharing",
    "label": "Proyectos compartidos",
    "setting": "module_sharing_enabled",
    "routes": [
      "/api/memory/sharing",
      "/api/memory/interhub"
    ],
    "routeRequires": {
      "/api/memory/interhub": [
        "agents"
      ]
    },
    "destinations": [],
    "operations": [
      "publish_source",
      "resolve_shared",
      "send_message",
      "read_messages",
      "ack_message",
      "claim_work"
    ],
    "operationPrefixes": [
      "shared_",
      "chat_interhub_"
    ],
    "requires": [
      "memory"
    ],
    "jobs": []
  },
  {
    "id": "assistants",
    "label": "Asistentes",
    "setting": "module_assistants_enabled",
    "routes": [
      "/api/assistants"
    ],
    "destinations": [
      "/assistants"
    ],
    "operations": [
      "resident_team"
    ],
    "operationPrefixes": [],
    "requires": [
      "memory"
    ],
    "jobs": []
  }
] as const

export const contractTrackingModules = ["assistants","memory","connections","mcp"] as const
