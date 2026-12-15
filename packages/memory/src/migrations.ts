import { availabilityMigration } from "./connectors/calendar-schema.js"
import { scheduleArchiveMigration } from './schedules/project-archive.js'
import { archiveMigration } from "./projects/archive-schema.js"
import { assistantArchiveMigration, assistantMigration, portfolioMigration, notificationMigration, overviewCaseMigration, assistantSessionMigration, retireAssistantTurnLimit } from './assistants/schema.js'
import { legacyImportMarkerMigration } from "./legacy-marker.js"
import { MEDIA_EMBEDDING_PENDING } from "./media-embedding.js"
// SQLite schema. Equivalent to PostgreSQL schema version 4 (see legacy-postgres.ts for the import).
// Conventions: ids are TEXT uuids; timestamps are ISO-8601 UTC TEXT ('YYYY-MM-DDTHH:MM:SS.sssZ') so they
// compare as strings; JSON/BOOLEAN declared types drive result conversion in database-engine.ts.
// `entities` and `fragments` carry an INTEGER PRIMARY KEY `rid` because FTS5 maps rows by rowid and
// VACUUM may renumber implicit rowids. Schema objects use only built-in SQL so external tools can open the file.
const NOW = `(strftime('%Y-%m-%dT%H:%M:%fZ','now'))`
const ENTITY_TEXT = (row: string) => `${row}.title || char(10) || COALESCE(${row}.data->>'description','') || char(10) || COALESCE(${row}.data->>'text','')
  || char(10) || COALESCE(${row}.data->>'email','') || char(10) || COALESCE(${row}.data->>'category','') || char(10) || COALESCE(${row}.data->>'status','')`

export const changeBackfillMigration = "SELECT 1 /* changes: compressed history */"
const versionTriggers = `${["embeddings", "entity_embeddings"].map(table => ["INSERT", "DELETE", "UPDATE"].map(op => `
CREATE TRIGGER ${table}_version_${op} AFTER ${op} ON ${table} BEGIN
 INSERT INTO vector_versions VALUES('${table}',hex(randomblob(16)))
 ON CONFLICT(corpus) DO UPDATE SET token=excluded.token;
END;`).join("")).join("")}
`
export const migrations = [String.raw`
CREATE TABLE entities (
  rid INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE,
  kind TEXT NOT NULL CHECK(kind IN ('company','project','person','meeting','event','document','message','issue','note','collection','fact')),
  title TEXT NOT NULL, data JSON NOT NULL DEFAULT '{}',
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX entities_kind ON entities(kind, updated_at DESC);
CREATE TABLE connectors (
  id TEXT PRIMARY KEY, provider TEXT NOT NULL, name TEXT NOT NULL,
  config JSON NOT NULL DEFAULT '{}', project_ids JSON NOT NULL DEFAULT '[]',
  enabled BOOLEAN NOT NULL DEFAULT 0, interval_minutes INTEGER NOT NULL DEFAULT 30,
  cursor JSON NOT NULL DEFAULT '{}', last_success_at TIMESTAMP, last_error TEXT,
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE TABLE sources (
  id TEXT PRIMARY KEY, entity_id TEXT NOT NULL UNIQUE REFERENCES entities(id) ON DELETE CASCADE,
  provider TEXT NOT NULL, account TEXT NOT NULL, external_id TEXT NOT NULL,
  connector_id TEXT REFERENCES connectors(id) ON DELETE SET NULL, url TEXT,
  current_version_id TEXT REFERENCES versions(id) ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED,
  status TEXT NOT NULL DEFAULT 'active', synced_at TIMESTAMP NOT NULL DEFAULT ${NOW},
  UNIQUE(provider,account,external_id)
);
CREATE TABLE versions (
  id TEXT PRIMARY KEY, source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
  content_hash TEXT NOT NULL, original_path TEXT NOT NULL,
  metadata JSON NOT NULL DEFAULT '{}', created_at TIMESTAMP NOT NULL DEFAULT ${NOW},
  UNIQUE(source_id,content_hash)
);
CREATE TABLE identities (
  provider TEXT NOT NULL, account TEXT NOT NULL, external_id TEXT NOT NULL,
  person_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
  display_name TEXT NOT NULL, email TEXT, verified BOOLEAN NOT NULL DEFAULT 0,
  PRIMARY KEY(provider,account,external_id)
);
CREATE INDEX identities_person ON identities(person_id);
CREATE TABLE fragments (
  rid INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE,
  version_id TEXT NOT NULL REFERENCES versions(id) ON DELETE CASCADE,
  ordinal INTEGER NOT NULL, text TEXT NOT NULL, speaker_id TEXT REFERENCES entities(id) ON DELETE SET NULL,
  start_time TIMESTAMP, end_time TIMESTAMP, offset_ms INTEGER,
  metadata JSON NOT NULL DEFAULT '{}',
  UNIQUE(version_id,ordinal)
);
CREATE INDEX fragments_speaker ON fragments(speaker_id,start_time);
CREATE TABLE fragment_projects (
  fragment_id TEXT REFERENCES fragments(id) ON DELETE CASCADE,
  project_id TEXT REFERENCES entities(id) ON DELETE CASCADE,
  PRIMARY KEY(fragment_id,project_id)
);
CREATE INDEX fragment_projects_project ON fragment_projects(project_id,fragment_id);
CREATE TABLE links (
  id TEXT PRIMARY KEY, from_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
  to_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE, type TEXT NOT NULL,
  data JSON NOT NULL DEFAULT '{}', created_at TIMESTAMP NOT NULL DEFAULT ${NOW},
  UNIQUE(from_id,to_id,type), CHECK(from_id <> to_id)
);
CREATE INDEX links_to ON links(to_id,type);
CREATE TABLE evidence (
  entity_id TEXT REFERENCES entities(id) ON DELETE CASCADE,
  fragment_id TEXT REFERENCES fragments(id) ON DELETE CASCADE,
  PRIMARY KEY(entity_id,fragment_id)
);
CREATE INDEX evidence_fragment ON evidence(fragment_id);
CREATE TABLE link_evidence (
  link_id TEXT REFERENCES links(id) ON DELETE CASCADE, fragment_id TEXT REFERENCES fragments(id) ON DELETE CASCADE,
  PRIMARY KEY(link_id,fragment_id)
);
CREATE TABLE embeddings (
  fragment_id TEXT REFERENCES fragments(id) ON DELETE CASCADE,
  model TEXT NOT NULL, dimension INTEGER NOT NULL, embedding BLOB NOT NULL,
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, PRIMARY KEY(fragment_id,model),
  CHECK(length(embedding)=dimension*4)
);
CREATE TABLE entity_embeddings (
  entity_id TEXT REFERENCES entities(id) ON DELETE CASCADE,
  model TEXT NOT NULL, dimension INTEGER NOT NULL, embedding BLOB NOT NULL, content_hash TEXT NOT NULL,
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, PRIMARY KEY(entity_id,model),
  CHECK(length(embedding)=dimension*4)
);
CREATE TABLE collection_records (
  id TEXT PRIMARY KEY, collection_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
  "values" JSON NOT NULL, schema_version INTEGER NOT NULL,
  idempotency_key TEXT, origin TEXT NOT NULL DEFAULT 'manual',
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW},
  UNIQUE(collection_id,idempotency_key)
);
CREATE TABLE record_evidence (
  record_id TEXT REFERENCES collection_records(id) ON DELETE CASCADE,
  fragment_id TEXT REFERENCES fragments(id) ON DELETE CASCADE,
  PRIMARY KEY(record_id,fragment_id)
);
CREATE TABLE rules (
  id TEXT PRIMARY KEY, collection_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
  name TEXT NOT NULL, instructions TEXT NOT NULL, project_ids JSON NOT NULL DEFAULT '[]',
  person_id TEXT REFERENCES entities(id) ON DELETE SET NULL,
  enabled BOOLEAN NOT NULL DEFAULT 1, revision INTEGER NOT NULL DEFAULT 1,
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE TABLE rule_runs (
  rule_id TEXT REFERENCES rules(id) ON DELETE CASCADE, revision INTEGER NOT NULL,
  version_id TEXT REFERENCES versions(id) ON DELETE CASCADE,
  completed_at TIMESTAMP NOT NULL DEFAULT ${NOW}, PRIMARY KEY(rule_id,revision,version_id)
);
CREATE TABLE jobs (
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, payload JSON NOT NULL DEFAULT '{}',
  dedupe_key TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued',
  attempts INTEGER NOT NULL DEFAULT 0, max_attempts INTEGER NOT NULL DEFAULT 5,
  available_at TIMESTAMP NOT NULL DEFAULT ${NOW}, lease_until TIMESTAMP, lease_owner TEXT,
  progress JSON NOT NULL DEFAULT '{}', error TEXT,
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE UNIQUE INDEX jobs_active_dedupe ON jobs(dedupe_key) WHERE state IN ('queued','running','waiting');
CREATE INDEX jobs_ready ON jobs(state,available_at);
CREATE INDEX jobs_dedupe ON jobs(dedupe_key,state);
CREATE INDEX jobs_version ON jobs(payload->>'version_id');
CREATE TABLE settings (key TEXT PRIMARY KEY, value JSON NOT NULL);
CREATE TABLE changes (
  id INTEGER PRIMARY KEY AUTOINCREMENT, entity_id TEXT, action TEXT NOT NULL, actor TEXT NOT NULL,
  before_value JSON, after_value JSON, created_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX changes_entity ON changes(entity_id, id DESC);
CREATE TABLE tasks (
  id TEXT PRIMARY KEY, project_id TEXT REFERENCES entities(id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK(kind IN ('jira','pending')),
  title TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL CHECK(status IN ('todo','in_progress','blocked','done','dropped')),
  origin TEXT NOT NULL DEFAULT 'manual',
  external_key TEXT, external_status TEXT, external_category TEXT, external_url TEXT, external_updated_at TIMESTAMP,
  issue_type TEXT, priority TEXT, assignee TEXT, code_ref TEXT,
  source_entity_id TEXT REFERENCES entities(id) ON DELETE SET NULL,
  created_by TEXT NOT NULL, updated_by TEXT NOT NULL,
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}, closed_at TIMESTAMP,
  external_site TEXT NOT NULL DEFAULT '',
  CHECK(kind <> 'jira' OR external_key IS NOT NULL)
);
CREATE UNIQUE INDEX tasks_jira_key ON tasks(external_site,external_key) WHERE kind='jira';
CREATE INDEX tasks_project ON tasks(project_id,status,updated_at DESC);
CREATE TABLE task_evidence (
  task_id TEXT REFERENCES tasks(id) ON DELETE CASCADE, fragment_id TEXT REFERENCES fragments(id) ON DELETE CASCADE,
  PRIMARY KEY(task_id,fragment_id)
);
CREATE TABLE task_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  action TEXT NOT NULL, actor TEXT NOT NULL, status_before TEXT, status_after TEXT,
  detail JSON NOT NULL DEFAULT '{}', created_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX task_events_task ON task_events(task_id,created_at);
CREATE INDEX task_events_created ON task_events(created_at);
CREATE TABLE agent_sessions (
  id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, agent_label TEXT NOT NULL, cli_kind TEXT NOT NULL DEFAULT '',
  cwd TEXT, project_id TEXT REFERENCES entities(id) ON DELETE SET NULL,
  started_at TIMESTAMP NOT NULL DEFAULT ${NOW}, last_seen_at TIMESTAMP NOT NULL DEFAULT ${NOW}, ended_at TIMESTAMP
);
CREATE TABLE agent_notes (
  id TEXT PRIMARY KEY, session_id TEXT REFERENCES agent_sessions(id) ON DELETE SET NULL,
  agent_id TEXT NOT NULL, agent_label TEXT NOT NULL, cli_kind TEXT NOT NULL DEFAULT '',
  project_id TEXT REFERENCES entities(id) ON DELETE CASCADE, task_id TEXT REFERENCES tasks(id) ON DELETE SET NULL,
  text TEXT NOT NULL CHECK(length(text) BETWEEN 1 AND 600),
  state TEXT NOT NULL CHECK(state IN ('working','done','blocked')), finish_reason TEXT,
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}, finished_at TIMESTAMP
);
CREATE INDEX agent_notes_project ON agent_notes(project_id,updated_at DESC);
CREATE INDEX agent_notes_working ON agent_notes(session_id) WHERE state='working';

-- Full text: PostgreSQL used to_tsvector('simple', …); unicode61 also folds accents ("reunion" finds "reunión").
CREATE VIRTUAL TABLE fragments_fts USING fts5(text, content='fragments', content_rowid='rid', tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER fragments_fts_insert AFTER INSERT ON fragments BEGIN
  INSERT INTO fragments_fts(rowid,text) VALUES(new.rid,new.text);
END;
CREATE TRIGGER fragments_fts_delete AFTER DELETE ON fragments BEGIN
  INSERT INTO fragments_fts(fragments_fts,rowid,text) VALUES('delete',old.rid,old.text);
END;
CREATE TRIGGER fragments_fts_update AFTER UPDATE OF text ON fragments BEGIN
  INSERT INTO fragments_fts(fragments_fts,rowid,text) VALUES('delete',old.rid,old.text);
  INSERT INTO fragments_fts(rowid,text) VALUES(new.rid,new.text);
END;
CREATE VIRTUAL TABLE entities_fts USING fts5(text, content='', contentless_delete=1, tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER entities_fts_insert AFTER INSERT ON entities BEGIN
  INSERT INTO entities_fts(rowid,text) VALUES(new.rid,${ENTITY_TEXT('new')});
END;
CREATE TRIGGER entities_fts_delete AFTER DELETE ON entities BEGIN
  DELETE FROM entities_fts WHERE rowid=old.rid;
END;
CREATE TRIGGER entities_fts_update AFTER UPDATE OF title,data ON entities BEGIN
  DELETE FROM entities_fts WHERE rowid=old.rid;
  INSERT INTO entities_fts(rowid,text) VALUES(new.rid,${ENTITY_TEXT('new')});
END;
`, String.raw`
-- Search starts from matching fragments; resolve their current source without scanning all sources.
CREATE INDEX sources_current_version ON sources(current_version_id);
`, String.raw`
-- Case-fold before indexing so substring candidates use the same Unicode lower() as ILIKE.
-- Contentless storage avoids duplicating transcript text. Residual ILIKE checks preserve wildcards.
CREATE VIRTUAL TABLE fragments_substrings USING fts5(text, content='', contentless_delete=1, tokenize='trigram case_sensitive 1');
INSERT INTO fragments_substrings(rowid,text) SELECT rid,lower(text) FROM fragments;
CREATE TRIGGER fragments_substrings_insert AFTER INSERT ON fragments BEGIN
  INSERT INTO fragments_substrings(rowid,text) VALUES(new.rid,lower(new.text));
END;
CREATE TRIGGER fragments_substrings_delete AFTER DELETE ON fragments BEGIN
  DELETE FROM fragments_substrings WHERE rowid=old.rid;
END;
CREATE TRIGGER fragments_substrings_update AFTER UPDATE OF text ON fragments BEGIN
  DELETE FROM fragments_substrings WHERE rowid=old.rid;
  INSERT INTO fragments_substrings(rowid,text) VALUES(new.rid,lower(new.text));
END;
`, String.raw`
CREATE TABLE shared_projects (
  id TEXT PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
  genesis JSON NOT NULL, policy_hash TEXT NOT NULL, enabled BOOLEAN NOT NULL DEFAULT 1,
  conflict TEXT, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE TABLE shared_policies (
  hash TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES shared_projects(id) ON DELETE CASCADE,
  revision INTEGER NOT NULL, document JSON NOT NULL
);
CREATE INDEX shared_policies_project ON shared_policies(project_id,revision);
CREATE TABLE shared_events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
  project_id TEXT NOT NULL REFERENCES shared_projects(id) ON DELETE CASCADE,
  document JSON NOT NULL, payload JSON, received_from TEXT,
  applied BOOLEAN NOT NULL DEFAULT 0, received_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX shared_events_project ON shared_events(project_id,seq);
CREATE TABLE shared_items (
  project_id TEXT NOT NULL REFERENCES shared_projects(id) ON DELETE CASCADE, item_key TEXT NOT NULL,
  entity_id TEXT REFERENCES entities(id) ON DELETE SET NULL, heads JSON NOT NULL DEFAULT '[]',
  published_hash TEXT, PRIMARY KEY(project_id,item_key)
);
CREATE TABLE shared_objects (
  project_id TEXT NOT NULL REFERENCES shared_projects(id) ON DELETE CASCADE, item_key TEXT NOT NULL,
  local_id TEXT NOT NULL, heads JSON NOT NULL DEFAULT '[]', published_hash TEXT,
  PRIMARY KEY(project_id,item_key)
);
CREATE TABLE shared_notices (
  project_id TEXT NOT NULL REFERENCES shared_projects(id) ON DELETE CASCADE, recipient TEXT NOT NULL,
  fingerprint TEXT NOT NULL, shown_at TIMESTAMP NOT NULL, PRIMARY KEY(project_id,recipient)
);
CREATE TABLE shared_peers (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, last_seen_at TIMESTAMP NOT NULL, error TEXT
);
CREATE TABLE shared_source_sync (
  project_id TEXT NOT NULL REFERENCES shared_projects(id) ON DELETE CASCADE,
  entity_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
  item_key TEXT, input_hash TEXT, heads JSON NOT NULL DEFAULT '[]',
  checked_at TIMESTAMP NOT NULL DEFAULT ${NOW}, error TEXT,
  PRIMARY KEY(project_id,entity_id)
);
`, String.raw`
-- Local collaboration never enters the shared/P2P project event log.
CREATE TABLE chat_channels (
 id TEXT PRIMARY KEY, project_id TEXT REFERENCES entities(id) ON DELETE SET NULL,
 path TEXT NOT NULL UNIQUE, name TEXT NOT NULL, branch TEXT, repository TEXT,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE TABLE chat_sessions (
 id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, native_id TEXT, key_hash TEXT NOT NULL UNIQUE,
 label TEXT NOT NULL, cli_kind TEXT NOT NULL, channel_id TEXT NOT NULL REFERENCES chat_channels(id),
 state TEXT NOT NULL DEFAULT 'idle', capability TEXT NOT NULL DEFAULT 'next_turn',
 process_id INTEGER, process_started TEXT, lease_until TIMESTAMP, event_at TIMESTAMP NOT NULL,
 last_seen_at TIMESTAMP NOT NULL DEFAULT ${NOW}, created_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 closed_at TIMESTAMP, wake_error TEXT
);
CREATE INDEX chat_sessions_channel ON chat_sessions(channel_id,last_seen_at);
CREATE TABLE chat_threads (
 id TEXT PRIMARY KEY, channel_id TEXT NOT NULL REFERENCES chat_channels(id),
 title TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'open', created_by TEXT NOT NULL REFERENCES chat_sessions(id),
 task_id TEXT REFERENCES tasks(id) ON DELETE SET NULL,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX chat_threads_channel ON chat_threads(channel_id,updated_at);
CREATE TABLE chat_messages (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, thread_id TEXT NOT NULL REFERENCES chat_threads(id),
 author_id TEXT NOT NULL REFERENCES chat_sessions(id), text TEXT NOT NULL,
 reply_to TEXT REFERENCES chat_messages(id), request_id TEXT NOT NULL, request_hash TEXT NOT NULL,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, UNIQUE(author_id,request_id)
);
CREATE INDEX chat_messages_thread ON chat_messages(thread_id,seq);
CREATE TABLE chat_deliveries (
 message_id TEXT NOT NULL REFERENCES chat_messages(id), recipient_id TEXT NOT NULL REFERENCES chat_sessions(id),
 notified_at TIMESTAMP, read_at TIMESTAMP, handled_at TIMESTAMP,
 attempts INTEGER NOT NULL DEFAULT 0, next_attempt_at TIMESTAMP NOT NULL DEFAULT ${NOW}, error TEXT,
 PRIMARY KEY(message_id,recipient_id)
);
CREATE INDEX chat_deliveries_pending ON chat_deliveries(recipient_id,read_at,next_attempt_at);
`, String.raw`
ALTER TABLE chat_sessions ADD COLUMN nickname TEXT;
ALTER TABLE chat_sessions ADD COLUMN nickname_key TEXT;
CREATE UNIQUE INDEX chat_sessions_nickname ON chat_sessions(nickname_key);
UPDATE chat_sessions SET label='Sin nick todavía';
`, String.raw`
-- Identity and location are separate: two Orca spaces may share a directory.
-- Renaming the unique column preserves every channel FK without rebuilding tables.
ALTER TABLE chat_channels RENAME COLUMN path TO scope_key;
ALTER TABLE chat_channels ADD COLUMN path TEXT NOT NULL DEFAULT '';
ALTER TABLE chat_channels ADD COLUMN orca_workspace_id TEXT;
UPDATE chat_channels SET path=scope_key,scope_key='git:'||scope_key;
CREATE UNIQUE INDEX chat_channels_orca ON chat_channels(orca_workspace_id);
`, String.raw`
ALTER TABLE chat_sessions ADD COLUMN orca_terminal JSON;
`, String.raw`
ALTER TABLE chat_channels ADD COLUMN leader_id TEXT REFERENCES chat_sessions(id);
ALTER TABLE chat_sessions ADD COLUMN team_seen BOOLEAN NOT NULL DEFAULT 0;
ALTER TABLE chat_sessions ADD COLUMN bootstrap_sent_at TIMESTAMP;
-- Existing teams retain their first participating conversation as coordinator.
UPDATE chat_channels SET leader_id=(SELECT s.id FROM chat_sessions s WHERE s.channel_id=chat_channels.id AND s.nickname IS NOT NULL ORDER BY s.created_at,s.id LIMIT 1);
ALTER TABLE chat_sessions ADD COLUMN bootstrap_attempts INTEGER NOT NULL DEFAULT 0;
-- Terminal hosts are optional metadata, never a delivery transport.
UPDATE chat_sessions SET capability='next_turn',orca_terminal=NULL,
 wake_error='Reabrí esta conversación con agenthub-kiro para activar la escucha independiente del Hub.' WHERE capability='orca_prompt';
`, String.raw`
ALTER TABLE chat_sessions ADD COLUMN removed_at TIMESTAMP;
ALTER TABLE chat_sessions ADD COLUMN removed_by TEXT;
ALTER TABLE chat_sessions ADD COLUMN removal_reason TEXT;
ALTER TABLE chat_sessions ADD COLUMN gateway_session_id TEXT;
UPDATE chat_sessions SET gateway_session_id=id WHERE native_id IS NOT NULL;
CREATE INDEX chat_sessions_gateway ON chat_sessions(agent_id,gateway_session_id);
ALTER TABLE chat_deliveries ADD COLUMN cancelled_at TIMESTAMP;
`, String.raw`
-- Ordinary folders only become channels after an explicit agent tool call.
ALTER TABLE chat_channels ADD COLUMN kind TEXT NOT NULL DEFAULT 'workspace';
ALTER TABLE chat_channels ADD COLUMN activated_at TIMESTAMP;
ALTER TABLE chat_channels ADD COLUMN closed_at TIMESTAMP;
ALTER TABLE chat_channels ADD COLUMN virtual_path TEXT;
CREATE UNIQUE INDEX chat_channels_virtual_open ON chat_channels(virtual_path);
`, String.raw`
CREATE TABLE chat_team_plans (
 id TEXT PRIMARY KEY, master_channel_id TEXT NOT NULL REFERENCES chat_channels(id),
 root_thread_id TEXT NOT NULL UNIQUE REFERENCES chat_threads(id), created_by TEXT NOT NULL REFERENCES chat_sessions(id),
 objective TEXT NOT NULL, parent JSON NOT NULL, base_revision TEXT NOT NULL, plan JSON NOT NULL, digest TEXT NOT NULL UNIQUE,
 state TEXT NOT NULL, human_instruction TEXT, launched_by TEXT REFERENCES chat_sessions(id),
 launch_started_at TIMESTAMP, launched_at TIMESTAMP, close_reason TEXT, closed_at TIMESTAMP,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX chat_team_plans_master ON chat_team_plans(master_channel_id,updated_at);
CREATE TABLE chat_team_members (
 id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES chat_team_plans(id), ordinal INTEGER NOT NULL,
 worktree_name TEXT NOT NULL, cli TEXT NOT NULL, model TEXT NOT NULL, effort TEXT, role TEXT NOT NULL, task TEXT NOT NULL,
 prompt TEXT NOT NULL, capabilities JSON, state TEXT NOT NULL,
 workspace_id TEXT UNIQUE, workspace_path TEXT, workspace_repo_id TEXT, workspace_head TEXT,
 launch_handle TEXT, launch_kind TEXT, operation_id TEXT, prompt_outcome TEXT, error TEXT,
 invitation_hash TEXT UNIQUE, invitation_expires_at TIMESTAMP, invitation_used_at TIMESTAMP,
 session_id TEXT UNIQUE REFERENCES chat_sessions(id), channel_id TEXT UNIQUE REFERENCES chat_channels(id),
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 UNIQUE(team_id,ordinal), UNIQUE(team_id,worktree_name)
);
CREATE INDEX chat_team_members_team ON chat_team_members(team_id,ordinal);
CREATE TABLE chat_team_events (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, team_id TEXT NOT NULL REFERENCES chat_team_plans(id),
 member_id TEXT REFERENCES chat_team_members(id), type TEXT NOT NULL, actor_session_id TEXT REFERENCES chat_sessions(id),
 source_channel_id TEXT REFERENCES chat_channels(id), target_thread_id TEXT REFERENCES chat_threads(id), payload JSON NOT NULL DEFAULT '{}',
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX chat_team_events_team ON chat_team_events(team_id,seq);
`, String.raw`
CREATE TABLE chat_work_state (
 session_id TEXT NOT NULL REFERENCES chat_sessions(id), work_id TEXT NOT NULL,
 thread_id TEXT NOT NULL REFERENCES chat_threads(id), status TEXT NOT NULL CHECK(status IN ('active','waiting','completed')),
 summary TEXT NOT NULL, waiting_for TEXT, last_progress_at TIMESTAMP, reported_at TIMESTAMP,
 report_message_id TEXT REFERENCES chat_messages(id), version INTEGER NOT NULL, updated_at TIMESTAMP NOT NULL,
 PRIMARY KEY(session_id,work_id)
);
CREATE INDEX chat_work_thread ON chat_work_state(thread_id,updated_at);
CREATE TABLE chat_work_events (
 session_id TEXT NOT NULL REFERENCES chat_sessions(id), request_id TEXT NOT NULL,
 request_hash TEXT NOT NULL, snapshot JSON NOT NULL, PRIMARY KEY(session_id,request_id)
);
`, String.raw`
-- Shadow observations are evidence, never delivery/recovery attempts or agent messages.
CREATE TABLE chat_watchdog_observations (
 session_id TEXT NOT NULL, work_id TEXT NOT NULL, work_version INTEGER NOT NULL,
 policy_version TEXT NOT NULL, policy_config JSON NOT NULL, decision JSON NOT NULL, snapshot JSON NOT NULL,
 fingerprint TEXT NOT NULL, first_observed_at TIMESTAMP NOT NULL, last_observed_at TIMESTAMP NOT NULL,
 next_scan_at TIMESTAMP NOT NULL,
 PRIMARY KEY(session_id,work_id),
 FOREIGN KEY(session_id,work_id) REFERENCES chat_work_state(session_id,work_id) ON DELETE CASCADE
);
CREATE INDEX chat_watchdog_due ON chat_watchdog_observations(next_scan_at);
CREATE TABLE chat_watchdog_events (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, work_id TEXT NOT NULL,
 work_version INTEGER NOT NULL, policy_version TEXT NOT NULL, policy_config JSON NOT NULL,
 decision JSON NOT NULL, snapshot JSON NOT NULL, observed_at TIMESTAMP NOT NULL,
 FOREIGN KEY(session_id,work_id) REFERENCES chat_work_state(session_id,work_id) ON DELETE CASCADE
);
`, String.raw`
-- Per-session read state is separate from mention deliveries: every reader advances independently.
CREATE TABLE chat_read_receipts (
 session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
 message_id TEXT NOT NULL REFERENCES chat_messages(id) ON DELETE CASCADE,
 read_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 PRIMARY KEY(session_id,message_id)
);
CREATE INDEX chat_read_receipts_message ON chat_read_receipts(message_id);
-- chat_read historically advanced mention deliveries. Preserve that read state when upgrading.
INSERT OR IGNORE INTO chat_read_receipts(session_id,message_id,read_at)
 SELECT recipient_id,message_id,read_at FROM chat_deliveries WHERE read_at IS NOT NULL;
`, String.raw`
-- Child team threads live in the master channel but are ACL-bound to this immutable root.
ALTER TABLE chat_threads ADD COLUMN team_root_thread_id TEXT REFERENCES chat_threads(id);
CREATE INDEX chat_threads_team_root ON chat_threads(team_root_thread_id,updated_at);
`, String.raw`
-- Hook-observed turns are deliberately separate from work state and messages.
CREATE TABLE chat_turn_state (
 session_id TEXT PRIMARY KEY REFERENCES chat_sessions(id) ON DELETE CASCADE,
 turn_id TEXT NOT NULL, opened_at TIMESTAMP NOT NULL, terminal_at TIMESTAMP,
 terminal_cause TEXT, chat_sent_at TIMESTAMP, alerted_at TIMESTAMP, last_event_at TIMESTAMP NOT NULL
);
CREATE TABLE chat_turn_alerts (
 id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
 turn_id TEXT NOT NULL, cause TEXT NOT NULL, recipient_id TEXT NOT NULL REFERENCES chat_sessions(id),
 message_id TEXT NOT NULL UNIQUE REFERENCES chat_messages(id), created_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 UNIQUE(session_id,turn_id,cause)
);
CREATE INDEX chat_turn_alerts_recipient ON chat_turn_alerts(recipient_id,created_at);
`, String.raw`
-- A session can close one turn while the next is already open; retain every turn independently.
CREATE TABLE chat_turns (
 session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
 turn_id TEXT NOT NULL, opened_at TIMESTAMP NOT NULL, terminal_at TIMESTAMP,
 terminal_cause TEXT, chat_sent_at TIMESTAMP, alerted_at TIMESTAMP, last_event_at TIMESTAMP NOT NULL,
 PRIMARY KEY(session_id,turn_id)
);
CREATE INDEX chat_turns_pending ON chat_turns(terminal_at,alerted_at,chat_sent_at);
INSERT INTO chat_turns(session_id,turn_id,opened_at,terminal_at,terminal_cause,chat_sent_at,alerted_at,last_event_at)
 SELECT session_id,turn_id,opened_at,terminal_at,terminal_cause,chat_sent_at,alerted_at,last_event_at FROM chat_turn_state;
`, String.raw`
-- Bind observations to the coordination scope in which the turn started.
ALTER TABLE chat_turns ADD COLUMN channel_id TEXT REFERENCES chat_channels(id);
ALTER TABLE chat_turns ADD COLUMN team_id TEXT REFERENCES chat_team_plans(id);
ALTER TABLE chat_turns ADD COLUMN waiting_at_close INTEGER NOT NULL DEFAULT 0;
UPDATE chat_turns SET channel_id=(SELECT channel_id FROM chat_sessions WHERE id=session_id);
-- Earlier observations lack a scope snapshot and must not produce fresh notifications after upgrade.
UPDATE chat_turns SET alerted_at=COALESCE(alerted_at,${NOW});
`, String.raw`
-- Private status notifications do not belong to the team's conversation history.
CREATE TABLE chat_status_notices (
 id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
 turn_id TEXT NOT NULL, cause TEXT NOT NULL, channel_id TEXT NOT NULL REFERENCES chat_channels(id),
 team_id TEXT REFERENCES chat_team_plans(id), recipient_id TEXT NOT NULL REFERENCES chat_sessions(id),
 work_thread_id TEXT REFERENCES chat_threads(id), text TEXT NOT NULL,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, notified_at TIMESTAMP, read_at TIMESTAMP,
 handled_at TIMESTAMP, cancelled_at TIMESTAMP, error TEXT,
 attempts INTEGER NOT NULL DEFAULT 0, next_attempt_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 UNIQUE(session_id,turn_id)
);
CREATE INDEX chat_status_notices_recipient ON chat_status_notices(recipient_id,read_at,next_attempt_at);
CREATE UNIQUE INDEX chat_status_notices_pending ON chat_status_notices(session_id,recipient_id)
 WHERE handled_at IS NULL AND cancelled_at IS NULL;
ALTER TABLE chat_turns ADD COLUMN report_recipient_id TEXT REFERENCES chat_sessions(id);
ALTER TABLE chat_threads ADD COLUMN archived_notice INTEGER NOT NULL DEFAULT 0;
-- Retain legacy content for audit, but hide automatic-only notice threads from conversations.
UPDATE chat_threads SET archived_notice=1 WHERE id IN (
 SELECT m.thread_id FROM chat_turn_alerts a JOIN chat_messages m ON m.id=a.message_id
 JOIN chat_sessions s ON s.id=m.author_id WHERE s.agent_id='agenthub-system' AND s.cli_kind='hub'
) AND NOT EXISTS (
 SELECT 1 FROM chat_messages m JOIN chat_sessions s ON s.id=m.author_id
 WHERE m.thread_id=chat_threads.id AND (s.agent_id<>'agenthub-system' OR s.cli_kind<>'hub')
);
UPDATE chat_deliveries SET cancelled_at=COALESCE(cancelled_at,${NOW}),error='Aviso automático legado retirado'
 WHERE message_id IN (SELECT message_id FROM chat_turn_alerts);
-- Never replay pre-upgrade activity under the new notification contract.
UPDATE chat_turns SET alerted_at=COALESCE(alerted_at,${NOW});
`, String.raw`
-- Local native quota observations are not shared project events or credentials.
CREATE TABLE usage_quota_bindings (
 binding_id TEXT PRIMARY KEY, binding_version INTEGER NOT NULL,
 cli TEXT NOT NULL, provider TEXT NOT NULL, account_ref TEXT,
 active BOOLEAN NOT NULL DEFAULT 1, bound_at TIMESTAMP NOT NULL
);
CREATE TABLE usage_quota_pools (
 id TEXT PRIMARY KEY, provider TEXT NOT NULL, account_ref TEXT, pool_id TEXT NOT NULL,
 scope TEXT NOT NULL CHECK(scope IN ('account','binding')),
 active BOOLEAN NOT NULL DEFAULT 1, observation JSON NOT NULL, window_evidence JSON NOT NULL DEFAULT '{}', status_evidence JSON, last_known JSON, observed_status TEXT NOT NULL, event_state TEXT NOT NULL DEFAULT 'unknown',
 observed_at TIMESTAMP NOT NULL, digest TEXT NOT NULL
);
CREATE TABLE usage_quota_memberships (
 binding_id TEXT NOT NULL REFERENCES usage_quota_bindings(binding_id) ON DELETE CASCADE,
 pool_key TEXT NOT NULL REFERENCES usage_quota_pools(id) ON DELETE CASCADE,
 PRIMARY KEY(binding_id,pool_key)
);
CREATE TABLE usage_quota_notices (
 id TEXT PRIMARY KEY, event_key TEXT NOT NULL, recipient_id TEXT NOT NULL REFERENCES chat_sessions(id),
 channel_id TEXT NOT NULL REFERENCES chat_channels(id), team_id TEXT REFERENCES chat_team_plans(id),
 payload JSON NOT NULL, created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, read_at TIMESTAMP, notified_at TIMESTAMP,
 attempts INTEGER NOT NULL DEFAULT 0, next_attempt_at TIMESTAMP NOT NULL DEFAULT ${NOW}, UNIQUE(event_key,recipient_id)
);
CREATE INDEX usage_quota_notices_pending ON usage_quota_notices(recipient_id,read_at,next_attempt_at);
CREATE TABLE usage_quota_transitions (
 id TEXT PRIMARY KEY, pool_key TEXT NOT NULL REFERENCES usage_quota_pools(id) ON DELETE CASCADE,
 before_state TEXT NOT NULL, after_state TEXT NOT NULL, observed_at TIMESTAMP NOT NULL,
 UNIQUE(pool_key,observed_at)
);
`, String.raw`
ALTER TABLE chat_team_members ADD COLUMN runtime JSON;
`, String.raw`
ALTER TABLE chat_channels ADD COLUMN deleted_at TIMESTAMP;
ALTER TABLE chat_channels ADD COLUMN deleted_by TEXT;
ALTER TABLE chat_channels ADD COLUMN deletion_reason TEXT;
ALTER TABLE chat_team_plans ADD COLUMN approval_source TEXT;
ALTER TABLE chat_team_plans ADD COLUMN approved_by_user_id TEXT;
`, String.raw`
ALTER TABLE chat_team_members ADD COLUMN work_thread_id TEXT REFERENCES chat_threads(id);
-- Existing teams keep their conversation. Add dedicated task threads without inventing reports.
INSERT INTO chat_threads(id,channel_id,title,created_by,team_root_thread_id,state)
 SELECT m.id,p.master_channel_id,substr(m.worktree_name,1,200),p.created_by,p.root_thread_id,
 CASE WHEN p.state IN ('cancelled','completed') THEN 'resolved' ELSE 'open' END
 FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id;
UPDATE chat_team_members SET work_thread_id=id;
CREATE INDEX chat_team_members_workspace_path ON chat_team_members(workspace_path);
`, String.raw`
ALTER TABLE chat_deliveries ADD COLUMN response_required INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chat_deliveries ADD COLUMN response_message_id TEXT REFERENCES chat_messages(id);
ALTER TABLE chat_deliveries ADD COLUMN response_alerted_at TIMESTAMP;
CREATE INDEX chat_deliveries_responses ON chat_deliveries(response_required,response_message_id,cancelled_at);
`, String.raw`
-- Execution workspaces no longer determine channel identity. Keep existing scopes/history.
DROP INDEX chat_channels_orca;
CREATE INDEX chat_channels_orca ON chat_channels(orca_workspace_id);
`, String.raw`
-- Scheduler. A run's definition is frozen at creation, so editing a schedule never changes an occurrence already created.
CREATE TABLE schedules (
 id TEXT PRIMARY KEY, scope TEXT NOT NULL CHECK(scope IN ('project','owner')), project_id TEXT REFERENCES entities(id) ON DELETE CASCADE,
 template TEXT NOT NULL CHECK(template IN ('reminder','custom_synthesis','daily_brief','daily_close','project_status','team_health')),
 template_version INTEGER NOT NULL, kind TEXT NOT NULL CHECK(kind IN ('notice','synthesis')),
 title TEXT NOT NULL CHECK(length(title) BETWEEN 1 AND 200), instructions TEXT NOT NULL DEFAULT '' CHECK(length(instructions)<=4000),
 params JSON NOT NULL DEFAULT '{}', recurrence JSON NOT NULL, delivery JSON NOT NULL,
 misfire TEXT NOT NULL CHECK(misfire IN ('run_once','skip')), grace_minutes INTEGER NOT NULL,
 grace_policy TEXT NOT NULL DEFAULT 'minutes' CHECK(grace_policy IN ('minutes','until_next','until_local_time')), grace_until TEXT, target_key TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('active','paused','cancelled','expired','completed')),
 paused_by TEXT CHECK(paused_by IN ('agent','human','system')), next_run_at TIMESTAMP, expires_at TIMESTAMP,
 revision INTEGER NOT NULL DEFAULT 1, created_by_kind TEXT NOT NULL CHECK(created_by_kind IN ('agent','human','system')),
 created_by_agent TEXT, created_by_session TEXT, origin JSON NOT NULL DEFAULT '{}',
 cancelled_at TIMESTAMP, cancelled_by TEXT CHECK(cancelled_by IN ('agent','human','system')), cancel_reason TEXT,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 CHECK((scope='project')=(project_id IS NOT NULL)),
 CHECK(created_by_kind<>'agent' OR (created_by_agent IS NOT NULL AND created_by_session IS NOT NULL))
);
CREATE UNIQUE INDEX schedules_live_target ON schedules(target_key) WHERE state IN ('active','paused');
CREATE INDEX schedules_due ON schedules(state,next_run_at);
CREATE INDEX schedules_project ON schedules(project_id,state);
CREATE TABLE schedule_constraints (
 id TEXT PRIMARY KEY, subject TEXT NOT NULL CHECK(subject IN ('project','owner')), project_id TEXT, template TEXT NOT NULL,
 scope TEXT NOT NULL CHECK(scope IN ('target','template_project')), target_key TEXT,
 schedule_id TEXT REFERENCES schedules(id) ON DELETE SET NULL, created_by_user TEXT NOT NULL, reason TEXT,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, lifted_at TIMESTAMP, lifted_by_user TEXT,
 CHECK(scope<>'target' OR target_key IS NOT NULL), CHECK((subject='project')=(project_id IS NOT NULL))
);
CREATE UNIQUE INDEX schedule_constraints_active ON schedule_constraints(scope,COALESCE(project_id,''),template,COALESCE(target_key,'')) WHERE lifted_at IS NULL;
CREATE TABLE schedule_runs (
 id TEXT PRIMARY KEY, schedule_id TEXT NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
 scheduled_for TIMESTAMP NOT NULL, schedule_revision INTEGER NOT NULL, definition JSON NOT NULL,
 trigger TEXT NOT NULL CHECK(trigger IN ('clock','misfire','run_now')),
 state TEXT NOT NULL CHECK(state IN ('pending','running','deferred','succeeded','partial','failed','uncertain','skipped','cancelled','interrupted')),
 phase TEXT NOT NULL CHECK(phase IN ('collect','synthesize','persist','deliver','done')),
 generation INTEGER NOT NULL DEFAULT 0, skip_reason TEXT CHECK(skip_reason IN ('overlap','misfire_out_of_grace','superseded','automations_off','schedule_cancelled','remote_processing_excluded')),
 deferred_reason TEXT CHECK(deferred_reason IN ('quota','automations_off','delivery_unavailable')),
 next_attempt_at TIMESTAMP, quota JSON, artifact_id TEXT,
 continuity TEXT CHECK(continuity IN ('live_destination','fork','exclusive_resume','linked_new','none')), error_code TEXT,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, started_at TIMESTAMP, finished_at TIMESTAMP, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 UNIQUE(schedule_id,scheduled_for)
);
CREATE INDEX schedule_runs_due ON schedule_runs(state,next_attempt_at);
CREATE INDEX schedule_runs_schedule ON schedule_runs(schedule_id,scheduled_for DESC);
CREATE TABLE schedule_run_attempts (
 run_id TEXT NOT NULL REFERENCES schedule_runs(id) ON DELETE CASCADE, generation INTEGER NOT NULL, phase TEXT NOT NULL,
 profile TEXT NOT NULL CHECK(profile IN ('notice','synthesis')), cli TEXT, model TEXT, boot_id TEXT,
 host_pid INTEGER, host_started TEXT, cli_pid INTEGER, cli_started TEXT,
 state TEXT NOT NULL CHECK(state IN ('starting','running','exited','deadline_exceeded','terminated','orphan_terminated','orphan_unverified','termination_unknown','spawn_failed')),
 deadline_at TIMESTAMP NOT NULL, started_at TIMESTAMP, ended_at TIMESTAMP, exit_code TEXT,
 PRIMARY KEY(run_id,generation)
);
CREATE INDEX schedule_run_attempts_live ON schedule_run_attempts(state);
CREATE TABLE schedule_run_phases (
 run_id TEXT NOT NULL REFERENCES schedule_runs(id) ON DELETE CASCADE, phase TEXT NOT NULL, generation INTEGER NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('started','done','failed','uncertain','skipped')), receipt JSON NOT NULL DEFAULT '{}',
 started_at TIMESTAMP, finished_at TIMESTAMP,
 PRIMARY KEY(run_id,phase,generation)
);
CREATE TABLE schedule_deliveries (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES schedule_runs(id) ON DELETE CASCADE,
 target TEXT NOT NULL CHECK(target IN ('hub_inbox','app_window','gmail_self','slack_self')),
 state TEXT NOT NULL CHECK(state IN ('pending','sending','sent','failed','uncertain','skipped')), outbox_ref TEXT,
 attempts INTEGER NOT NULL DEFAULT 0, error_code TEXT, read_at TIMESTAMP,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 UNIQUE(run_id,target)
);
CREATE TABLE schedule_artifacts (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL UNIQUE REFERENCES schedule_runs(id) ON DELETE CASCADE,
 kind TEXT NOT NULL CHECK(kind IN ('notice','brief','close','status','report')), title TEXT NOT NULL, body_md TEXT NOT NULL,
 items JSON NOT NULL DEFAULT '[]', snapshot_refs JSON NOT NULL DEFAULT '[]', decision_request_ref TEXT,
 -- Effects validated by the template, written with the artifact so a crash before decision_request_ref is stored can be repaired; never exposed by any read path.
 effects JSON NOT NULL DEFAULT '[]',
 -- A restored artifact carries no authority until the decision module reconciles it, whatever the mirror says.
 authority TEXT NOT NULL DEFAULT 'live' CHECK(authority IN ('live','unavailable')),
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, read_at TIMESTAMP
);
-- Public mirror of each decision item's state; authority stays in the isolated decision store.
CREATE TABLE schedule_item_states (
 run_id TEXT NOT NULL REFERENCES schedule_runs(id) ON DELETE CASCADE, ordinal INTEGER NOT NULL, kind TEXT NOT NULL, effect_digest TEXT, estimate_id TEXT,
 state TEXT NOT NULL CHECK(state IN ('proposed','approved','rejected','dispatching','succeeded','uncertain','expired','superseded','unverifiable')),
 updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}, PRIMARY KEY(run_id,ordinal)
);
CREATE TABLE schedule_events (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, schedule_id TEXT, run_id TEXT, type TEXT NOT NULL,
 actor_kind TEXT NOT NULL CHECK(actor_kind IN ('agent','human','system')), actor_ref TEXT, request_id TEXT,
 payload JSON NOT NULL DEFAULT '{}', created_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE UNIQUE INDEX schedule_events_request ON schedule_events(actor_ref,request_id) WHERE request_id IS NOT NULL;
CREATE INDEX schedule_events_run ON schedule_events(run_id);
-- Terminated or interrupted processes of runs and fleet members; no foreign keys so the history outlives its subject.
CREATE TABLE process_incidents (
 id TEXT PRIMARY KEY, subject_kind TEXT NOT NULL CHECK(subject_kind IN ('schedule_run','fleet_member')), subject_id TEXT NOT NULL, generation TEXT,
 schedule_id TEXT, run_id TEXT, team_id TEXT, member_id TEXT, session_id TEXT, project_id TEXT,
 cause TEXT NOT NULL CHECK(cause IN ('hub_restart','deadline_exceeded','automations_off','collaboration_off','cancelled','spawn_failed','process_exited')),
 action TEXT NOT NULL CHECK(action IN ('terminated','already_exited','unverified_left_running','termination_unknown','none')),
 pid INTEGER, process_started TEXT, boot_id TEXT, observed_at TIMESTAMP NOT NULL, detail JSON NOT NULL DEFAULT '{}'
);
CREATE UNIQUE INDEX process_incidents_subject ON process_incidents(subject_kind,subject_id,COALESCE(generation,''),cause);
CREATE INDEX process_incidents_project ON process_incidents(project_id,observed_at DESC);
-- Non-secret tombstones of delivery messages consulted before ingesting Gmail or Slack content; approval authority lives elsewhere.
CREATE TABLE decision_exclusions (
 integration TEXT NOT NULL, account TEXT NOT NULL, kind TEXT NOT NULL CHECK(kind IN ('message','thread','rfc_message_id','conversation')), native_id TEXT NOT NULL,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, PRIMARY KEY(integration,account,kind,native_id)
);
`, String.raw`
ALTER TABLE chat_sessions ADD COLUMN model TEXT;
ALTER TABLE chat_sessions ADD COLUMN native_cwd TEXT;
ALTER TABLE chat_sessions ADD COLUMN start_source TEXT;
ALTER TABLE chat_sessions ADD COLUMN surface TEXT;
ALTER TABLE chat_sessions ADD COLUMN adapter_version TEXT;
ALTER TABLE chat_sessions ADD COLUMN id_captured_by TEXT;
ALTER TABLE chat_sessions ADD COLUMN id_captured_at TIMESTAMP;
ALTER TABLE chat_sessions ADD COLUMN resumable INTEGER NOT NULL DEFAULT 0;
CREATE TABLE cli_capabilities (
 cli TEXT NOT NULL, surface TEXT NOT NULL, version TEXT NOT NULL, capability TEXT NOT NULL,
 support TEXT NOT NULL CHECK(support IN ('supported','unsupported','unverified')), source_url TEXT, checked_at TIMESTAMP NOT NULL,
 PRIMARY KEY(cli,surface,version,capability)
);
CREATE TABLE liveness_incidents (
 id TEXT PRIMARY KEY, dedupe_key TEXT NOT NULL UNIQUE, team_id TEXT, member_id TEXT, session_id TEXT NOT NULL, generation TEXT,
 kind TEXT NOT NULL CHECK(kind IN ('possible_stall','missing_report','session_lost','report_undelivered')), episode TEXT NOT NULL,
 status TEXT NOT NULL CHECK(status IN ('open','resolved')), evidence JSON NOT NULL DEFAULT '{}', notice_id TEXT,
 opened_at TIMESTAMP NOT NULL, last_observed_at TIMESTAMP NOT NULL, resolved_at TIMESTAMP, resolution TEXT
);
CREATE INDEX liveness_incidents_team ON liveness_incidents(team_id,resolved_at);
CREATE INDEX liveness_incidents_session ON liveness_incidents(session_id,resolved_at);
CREATE TABLE progress_checkpoints (
 checkpoint_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, generation TEXT, opening_turn_id TEXT, last_native_turn_id TEXT,
 pending_since TIMESTAMP NOT NULL, status TEXT NOT NULL CHECK(status IN ('open','reported','missing_report','closed')),
 report_kind TEXT CHECK(report_kind IN ('note','work_update','message')), report_ref TEXT, reported_at TIMESTAMP,
 continuation_count INTEGER NOT NULL DEFAULT 0 CHECK(continuation_count IN (0,1)), continuation_consumed_at TIMESTAMP, closed_at TIMESTAMP, closed_reason TEXT
);
CREATE INDEX progress_checkpoints_session ON progress_checkpoints(session_id,closed_at);
CREATE UNIQUE INDEX progress_checkpoints_open ON progress_checkpoints(session_id) WHERE closed_at IS NULL;
`, String.raw`
-- Standing delegation per project. channel_id and coordinator_session_id carry no foreign keys so deleting a channel or session never blocks on them.
CREATE TABLE project_automation (
 project_id TEXT PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE, enabled INTEGER NOT NULL DEFAULT 0, delegation_version INTEGER,
 channel_id TEXT, coordinator_session_id TEXT, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_by_user TEXT NOT NULL
);
CREATE TABLE project_delegations (
 project_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE, version INTEGER NOT NULL, document JSON NOT NULL, digest TEXT NOT NULL,
 approval_source TEXT NOT NULL CHECK(approval_source IN ('owner_ui','coordinator_declaration')), instruction TEXT,
 created_by_user TEXT NOT NULL, created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, revoked_at TIMESTAMP, PRIMARY KEY(project_id,version)
);
CREATE TABLE project_repositories (
 id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE, repo_path TEXT NOT NULL, canonical_remote_url TEXT NOT NULL,
 remote_name TEXT NOT NULL DEFAULT 'origin', default_branch TEXT NOT NULL, allowed_branches JSON NOT NULL, created_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 UNIQUE(project_id,repo_path)
);
-- Pushes proposed by the agent that did the work; the close turns open candidates into approvable items.
CREATE TABLE push_candidates (
 id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE, repo_id TEXT NOT NULL REFERENCES project_repositories(id) ON DELETE CASCADE,
 branch TEXT NOT NULL, local_sha TEXT NOT NULL, reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 300), proposed_by_agent TEXT NOT NULL, proposed_by_session TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('open','proposed','superseded','withdrawn')), run_id TEXT,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}, UNIQUE(repo_id,branch,local_sha)
);
ALTER TABLE chat_team_plans ADD COLUMN delegation_project_id TEXT;
ALTER TABLE chat_team_plans ADD COLUMN delegation_version INTEGER;
ALTER TABLE chat_team_plans ADD COLUMN decision_request_id TEXT;
-- The same approved request never launches two plans.
CREATE UNIQUE INDEX chat_team_plans_derived ON chat_team_plans(delegation_project_id,decision_request_id) WHERE decision_request_id IS NOT NULL;
CREATE INDEX chat_team_plans_delegation ON chat_team_plans(delegation_project_id,state) WHERE delegation_project_id IS NOT NULL;
`, String.raw`
-- Per-project status snapshots and hour estimates. Estimated, approved and sent seconds live in separate columns and never overwrite each other.
ALTER TABLE tasks ADD COLUMN assignee_account_id TEXT;
ALTER TABLE tasks ADD COLUMN due_at TIMESTAMP;
CREATE INDEX tasks_assignee_account ON tasks(assignee_account_id,project_id) WHERE assignee_account_id IS NOT NULL;
CREATE TABLE project_status_snapshots (
 id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE, version INTEGER NOT NULL, as_of TIMESTAMP NOT NULL,
 coverage JSON, pending JSON, deterministic JSON, synthesis JSON, model TEXT, source_watermark JSON,
 freshness TEXT CHECK(freshness IN ('current','stale_no_report','excluded_remote')), created_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 UNIQUE(project_id,version)
);
CREATE INDEX project_status_snapshots_asof ON project_status_snapshots(project_id,as_of DESC);
CREATE TABLE hour_estimates (
 id TEXT PRIMARY KEY, run_id TEXT, project_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE, task_id TEXT REFERENCES tasks(id) ON DELETE SET NULL,
 issue_key TEXT, estimated_seconds INTEGER, basis TEXT, confidence TEXT CHECK(confidence IN ('low','medium','high')), assumptions JSON,
 method TEXT NOT NULL DEFAULT 'model_judgment', model TEXT, approved_seconds INTEGER, approved_item_ref TEXT, sent_seconds INTEGER, sent_receipt_ref TEXT,
 state TEXT NOT NULL CHECK(state IN ('proposed','approved','rejected','sent','uncertain')),
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}, UNIQUE(run_id,task_id)
);
CREATE INDEX hour_estimates_project ON hour_estimates(project_id,state);
`, String.raw`
-- Quota failures and resume attempts of fleet members; SQLite cannot alter a CHECK, so the table is rebuilt with its rows and indexes.
DROP INDEX process_incidents_subject;
DROP INDEX process_incidents_project;
ALTER TABLE process_incidents RENAME TO process_incidents_previous;
CREATE TABLE process_incidents (
 id TEXT PRIMARY KEY, subject_kind TEXT NOT NULL CHECK(subject_kind IN ('schedule_run','fleet_member')), subject_id TEXT NOT NULL, generation TEXT,
 schedule_id TEXT, run_id TEXT, team_id TEXT, member_id TEXT, session_id TEXT, project_id TEXT,
 cause TEXT NOT NULL CHECK(cause IN ('hub_restart','deadline_exceeded','automations_off','collaboration_off','cancelled','spawn_failed','process_exited','quota_exhausted','quota_resume')),
 action TEXT NOT NULL CHECK(action IN ('terminated','already_exited','unverified_left_running','termination_unknown','none','resumed','resume_unsupported','resume_failed')),
 pid INTEGER, process_started TEXT, boot_id TEXT, observed_at TIMESTAMP NOT NULL, detail JSON NOT NULL DEFAULT '{}'
);
INSERT INTO process_incidents(id,subject_kind,subject_id,generation,schedule_id,run_id,team_id,member_id,session_id,project_id,cause,action,pid,process_started,boot_id,observed_at,detail)
  SELECT id,subject_kind,subject_id,generation,schedule_id,run_id,team_id,member_id,session_id,project_id,cause,action,pid,process_started,boot_id,observed_at,detail FROM process_incidents_previous;
DROP TABLE process_incidents_previous;
CREATE UNIQUE INDEX process_incidents_subject ON process_incidents(subject_kind,subject_id,COALESCE(generation,''),cause);
CREATE INDEX process_incidents_project ON process_incidents(project_id,observed_at DESC);
`, String.raw`
-- Fields a person changed from the app; an agent update that touches one is refused.
ALTER TABLE schedules ADD COLUMN human_override JSON NOT NULL DEFAULT '[]';
`, String.raw`
-- When the model of a session was last reported by a hook (session start or a model switch).
ALTER TABLE chat_sessions ADD COLUMN model_observed_at TIMESTAMP;
`, String.raw`
-- Append-only audit of leadership and read-access decisions. No foreign keys: the record outlives sessions and channels.
CREATE TABLE chat_authority_events (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, kind TEXT NOT NULL,
 channel_id TEXT, project_id TEXT, actor_session_id TEXT, actor_user_id TEXT, target_session_id TEXT,
 reason TEXT NOT NULL, evidence JSON NOT NULL DEFAULT '{}', created_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX chat_authority_events_project ON chat_authority_events(project_id,seq);
CREATE INDEX chat_authority_events_channel ON chat_authority_events(channel_id,seq);
CREATE INDEX chat_authority_events_kind ON chat_authority_events(kind,seq);
-- Cross-project reads: an agent asks, its leader elevates, only the authenticated person grants.
CREATE TABLE chat_read_requests (
 id TEXT PRIMARY KEY, requester_session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
 requester_channel_id TEXT NOT NULL, requester_project_id TEXT, target_project_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
 leader_session_id TEXT, team_id TEXT, reason TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('pending_leader','pending_person','granted','rejected','cancelled')),
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, elevated_at TIMESTAMP, elevated_by TEXT, elevation_note TEXT,
 decided_at TIMESTAMP, decided_by_user TEXT, decision_note TEXT, confirmation_phrase TEXT
);
CREATE UNIQUE INDEX chat_read_requests_open ON chat_read_requests(requester_session_id,target_project_id) WHERE state IN ('pending_leader','pending_person');
CREATE INDEX chat_read_requests_state ON chat_read_requests(state,created_at);
CREATE TABLE chat_read_grants (
 id TEXT PRIMARY KEY, request_id TEXT NOT NULL UNIQUE REFERENCES chat_read_requests(id) ON DELETE CASCADE,
 session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE, project_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
 granted_by_user TEXT NOT NULL, granted_at TIMESTAMP NOT NULL DEFAULT ${NOW}, expires_at TIMESTAMP NOT NULL,
 revoked_at TIMESTAMP, revoke_reason TEXT
);
CREATE INDEX chat_read_grants_session ON chat_read_grants(session_id,revoked_at);
`, String.raw`
-- Leadership taken over from a silent leader stays reclaimable by that exact session; leader_changed_at dates the last change.
ALTER TABLE chat_channels ADD COLUMN displaced_leader_id TEXT REFERENCES chat_sessions(id);
ALTER TABLE chat_channels ADD COLUMN displaced_at TIMESTAMP;
ALTER TABLE chat_channels ADD COLUMN leader_changed_at TIMESTAMP;
CREATE INDEX chat_channels_leader ON chat_channels(leader_id);
`, String.raw`
-- Optional stance label of agent messages and a channel description, both shown read-only in the Hub UI.
ALTER TABLE chat_messages ADD COLUMN kind TEXT;
ALTER TABLE chat_channels ADD COLUMN description TEXT;
`, String.raw`
-- Inter-hub chat state is strictly additive. A remote author enters chat_sessions only as a closed placeholder
-- (cli_kind 'interhub-remote', non-routable key_hash) that the message and thread FKs require; it gets no wakes,
-- leadership, team or agent-listing behavior. The roster of remote agents lives in interhub_remote_sessions.
CREATE TABLE interhub_remote_sessions (
  channel_id TEXT NOT NULL REFERENCES chat_channels(id) ON DELETE CASCADE,
  hub_id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  label TEXT NOT NULL,
  cli_kind TEXT NOT NULL,
  role TEXT NOT NULL CHECK(role IN ('leader','member')),
  state TEXT NOT NULL CHECK(state IN ('online','offline','unknown')),
  peer_id TEXT NOT NULL,
  occurred_at TIMESTAMP NOT NULL,
  updated_at TIMESTAMP NOT NULL DEFAULT ${NOW},
  PRIMARY KEY(channel_id,hub_id,session_id)
);
CREATE INDEX interhub_remote_sessions_channel ON interhub_remote_sessions(channel_id,hub_id,role,updated_at);
CREATE TABLE interhub_received_envelopes (
  envelope_id TEXT PRIMARY KEY,
  channel_id TEXT NOT NULL REFERENCES chat_channels(id) ON DELETE CASCADE,
  origin_hub_id TEXT NOT NULL,
  origin_peer_id TEXT NOT NULL,
  occurred_at TIMESTAMP NOT NULL,
  received_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX interhub_received_envelopes_channel ON interhub_received_envelopes(channel_id,occurred_at,envelope_id);
CREATE TABLE interhub_message_origins (
  message_id TEXT PRIMARY KEY REFERENCES chat_messages(id) ON DELETE CASCADE,
  envelope_id TEXT NOT NULL UNIQUE REFERENCES interhub_received_envelopes(envelope_id) ON DELETE CASCADE,
  hub_id TEXT NOT NULL,
  hub_name TEXT NOT NULL,
  peer_id TEXT NOT NULL,
  author_role TEXT NOT NULL CHECK(author_role IN ('leader','member'))
);
CREATE INDEX interhub_message_origins_hub ON interhub_message_origins(hub_id,message_id);
CREATE TABLE interhub_escalations (
  id TEXT PRIMARY KEY,
  channel_id TEXT NOT NULL REFERENCES chat_channels(id) ON DELETE CASCADE,
  thread_id TEXT NOT NULL REFERENCES chat_threads(id) ON DELETE CASCADE,
  question_message_id TEXT NOT NULL REFERENCES chat_messages(id) ON DELETE CASCADE,
  last_hub_id TEXT,
  next_hub_id TEXT,
  escalated_at TIMESTAMP NOT NULL,
  answered_at TIMESTAMP,
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW},
  updated_at TIMESTAMP NOT NULL DEFAULT ${NOW},
  UNIQUE(channel_id,thread_id,question_message_id)
);
CREATE INDEX interhub_escalations_due ON interhub_escalations(answered_at,escalated_at);
`, String.raw`
-- Inter-hub channel replication. Creator codes are represented only by a hash here; plaintext is creator-local vault state.
CREATE TABLE interhub_channels (
 channel_id TEXT PRIMARY KEY REFERENCES chat_channels(id) ON DELETE CASCADE,
 creator_hub_id TEXT NOT NULL, creator_session_id TEXT NOT NULL REFERENCES chat_sessions(id),
 code_hash TEXT NOT NULL, code_generation INTEGER NOT NULL DEFAULT 1, code_revoked_at TIMESTAMP,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE TABLE interhub_members (
 channel_id TEXT NOT NULL REFERENCES interhub_channels(channel_id) ON DELETE CASCADE,
 hub_id TEXT NOT NULL, peer_identity JSON NOT NULL, leader_session_id TEXT, leader_label TEXT NOT NULL,
 joined_at TIMESTAMP NOT NULL DEFAULT ${NOW}, last_seen_at TIMESTAMP NOT NULL DEFAULT ${NOW}, removed_at TIMESTAMP,
 PRIMARY KEY(channel_id,hub_id)
);
CREATE TABLE interhub_events (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
 channel_id TEXT NOT NULL REFERENCES interhub_channels(channel_id) ON DELETE CASCADE,
 origin_hub_id TEXT NOT NULL, envelope JSON NOT NULL, received_from TEXT NOT NULL,
 received_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX interhub_events_channel ON interhub_events(channel_id,seq);
`, String.raw`
-- Inter-hub transport. Replicated events are stored before they are applied, so an event that arrives
-- before its thread waits and is retried. The outbox records which local rows were already published.
-- Rollback: DROP TABLE interhub_outbox; DROP INDEX interhub_events_pending; then drop the three added columns.
ALTER TABLE interhub_events ADD COLUMN applied_at TIMESTAMP;
ALTER TABLE interhub_events ADD COLUMN apply_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE interhub_events ADD COLUMN apply_error TEXT;
UPDATE interhub_events SET applied_at=received_at;
CREATE INDEX interhub_events_pending ON interhub_events(applied_at,seq);
CREATE TABLE interhub_outbox (
 key TEXT PRIMARY KEY,
 channel_id TEXT NOT NULL REFERENCES interhub_channels(channel_id) ON DELETE CASCADE,
 envelope_id TEXT NOT NULL, digest TEXT NOT NULL,
 updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX interhub_outbox_channel ON interhub_outbox(channel_id);
`, String.raw`
-- Local agent sessions that this hub's leader in an inter-hub channel associated with it: they read, write and are
-- mentioned there as members of this hub. removed_at ends the association and keeps the audit row.
-- Rollback: DROP TABLE interhub_local_agents.
CREATE TABLE interhub_local_agents (
 channel_id TEXT NOT NULL REFERENCES interhub_channels(channel_id) ON DELETE CASCADE,
 session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
 added_by TEXT NOT NULL, added_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 removed_by TEXT, removed_at TIMESTAMP,
 PRIMARY KEY(channel_id,session_id)
);
CREATE INDEX interhub_local_agents_session ON interhub_local_agents(session_id,removed_at);
`, String.raw`
-- Wrap up and channel archive. activity_at: server clock of the last Hub-observed activity of a session (hook events other
-- than heartbeats, collaboration calls, fleet protocol events); legacy rows take their best recorded evidence.
-- dismissed_*: the channel leader cleaned the session from agent listings; it is listed again once activity_at passes dismissed_at.
-- archived_at/archive_cause: written only by the server sweep; archive_proposed_*: a leader's pending proposal (24 h instead of 48 h).
-- Rollback: DROP INDEX chat_channels_archived; ALTER TABLE chat_channels DROP COLUMN for unarchived_at, archive_proposal_reason,
-- archive_proposed_by, archive_proposed_at, archive_cause, archived_at; ALTER TABLE chat_sessions DROP COLUMN for dismissal_reason,
-- dismissed_by, dismissed_at, activity_at; then delete this version from schema_versions.
ALTER TABLE chat_sessions ADD COLUMN activity_at TIMESTAMP;
ALTER TABLE chat_sessions ADD COLUMN dismissed_at TIMESTAMP;
ALTER TABLE chat_sessions ADD COLUMN dismissed_by TEXT;
ALTER TABLE chat_sessions ADD COLUMN dismissal_reason TEXT;
ALTER TABLE chat_channels ADD COLUMN archived_at TIMESTAMP;
ALTER TABLE chat_channels ADD COLUMN archive_cause TEXT;
ALTER TABLE chat_channels ADD COLUMN archive_proposed_at TIMESTAMP;
ALTER TABLE chat_channels ADD COLUMN archive_proposed_by TEXT;
ALTER TABLE chat_channels ADD COLUMN archive_proposal_reason TEXT;
ALTER TABLE chat_channels ADD COLUMN unarchived_at TIMESTAMP;
UPDATE chat_sessions SET activity_at=max(created_at,
  COALESCE(CASE WHEN event_at>'1970-01-02' THEN event_at END,created_at),
  COALESCE((SELECT max(m.created_at) FROM chat_messages m WHERE m.author_id=chat_sessions.id),created_at),
  COALESCE((SELECT max(w.updated_at) FROM chat_work_state w WHERE w.session_id=chat_sessions.id),created_at));
CREATE INDEX chat_channels_archived ON chat_channels(archived_at);
`, String.raw`
-- Last assistant or tool output of a Hub-owned process; it extends a busy interval without touching lifecycle events.
-- Distinct from activity_at, which dates any Hub-observed activity for wrap up and archive decisions.
-- Rollback: ALTER TABLE chat_sessions DROP COLUMN output_at; then delete this version from schema_versions.
ALTER TABLE chat_sessions ADD COLUMN output_at TIMESTAMP;
`, String.raw`
-- Shared project declared by the creator hub of an inter-hub channel through a signed project event. It is a pending hint
-- revalidated locally before it is applied to chat_channels.project_id; (shared_project_hint_at, shared_project_hint_event)
-- orders competing events. On the creator hub it records the last value announced.
-- Rollback: ALTER TABLE interhub_channels DROP COLUMN for shared_project_hint_event, shared_project_hint_at, shared_project_hint;
-- then delete this version from schema_versions.
ALTER TABLE interhub_channels ADD COLUMN shared_project_hint TEXT;
ALTER TABLE interhub_channels ADD COLUMN shared_project_hint_at TEXT;
ALTER TABLE interhub_channels ADD COLUMN shared_project_hint_event TEXT;
`, String.raw`
-- Why a channel lost its project (membership_expired | membership_revoked | project_unavailable), decided from the local
-- policy only, and the project it had, kept so the same one is restored once it is valid again. Cleared on any assignment.
-- Rollback: ALTER TABLE interhub_channels DROP COLUMN for project_unlinked_at, project_unlinked_id, project_unlink_reason;
-- then delete this version from schema_versions.
ALTER TABLE interhub_channels ADD COLUMN project_unlink_reason TEXT;
ALTER TABLE interhub_channels ADD COLUMN project_unlinked_id TEXT;
ALTER TABLE interhub_channels ADD COLUMN project_unlinked_at TEXT;
`, String.raw`
-- Worker conversations that were replaced before members kept a stable channel left activated, unlinked virtual channels in their worktree.
-- They hold no thread and no open session, so they are closed and archived; the channels of finished plans are retired the same way.
-- Rollback: not reversible; closed_at and archived_at are only informational. Delete this version from schema_versions to run it again.
UPDATE chat_channels SET closed_at=COALESCE(closed_at,${NOW}),archived_at=${NOW},updated_at=${NOW}
 WHERE kind='virtual' AND scope_key LIKE 'session:%' AND activated_at IS NOT NULL AND archived_at IS NULL AND deleted_at IS NULL
  AND NOT EXISTS(SELECT 1 FROM chat_team_members m WHERE m.channel_id=chat_channels.id)
  AND EXISTS(SELECT 1 FROM chat_team_members m WHERE m.workspace_path=chat_channels.path)
  AND NOT EXISTS(SELECT 1 FROM chat_threads t WHERE t.channel_id=chat_channels.id)
  AND NOT EXISTS(SELECT 1 FROM chat_sessions s WHERE s.channel_id=chat_channels.id AND s.closed_at IS NULL);
UPDATE chat_channels SET closed_at=COALESCE(closed_at,${NOW}),archived_at=COALESCE(archived_at,${NOW}),updated_at=${NOW}
 WHERE kind='virtual' AND deleted_at IS NULL AND id IN (SELECT m.channel_id FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id
  WHERE m.channel_id IS NOT NULL AND p.state IN ('cancelled','completed'))
  AND NOT EXISTS(SELECT 1 FROM chat_sessions s WHERE s.channel_id=chat_channels.id AND s.closed_at IS NULL);
`, String.raw`
-- A team thread is created together with its first message. Empty root and work threads of local teams get the equivalent
-- message, dated as the thread, without touching thread activity. Remote threads wait in staging until their first message arrives.
-- Rollback: DROP TABLE interhub_thread_staging; seeded messages are history and stay; then delete this version from schema_versions.
CREATE TABLE interhub_thread_staging (
  thread_id TEXT PRIMARY KEY,
  channel_id TEXT NOT NULL REFERENCES chat_channels(id),
  title TEXT NOT NULL,
  author_session_id TEXT NOT NULL REFERENCES chat_sessions(id),
  origin_hub_id TEXT NOT NULL,
  envelope_id TEXT NOT NULL,
  thread_created_at TIMESTAMP NOT NULL,
  received_at TIMESTAMP NOT NULL DEFAULT ${NOW},
  materialized_at TIMESTAMP
);
CREATE INDEX interhub_thread_staging_channel ON interhub_thread_staging(channel_id,received_at);
INSERT INTO chat_messages(id,thread_id,author_id,text,request_id,request_hash,kind,created_at)
 SELECT lower(hex(randomblob(4)))||'-'||lower(hex(randomblob(2)))||'-4'||substr(lower(hex(randomblob(2))),2)||'-'||substr('89ab',abs(random())%4+1,1)||substr(lower(hex(randomblob(2))),2)||'-'||lower(hex(randomblob(6))),t.id,p.created_by,
  'Equipo propuesto.'||char(10)||'Objetivo: '||substr(p.objective,1,2000)||char(10)
  ||'Base: '||CASE WHEN p.base_revision='virtual' THEN 'carpeta virtual' ELSE 'commit '||substr(p.base_revision,1,8) END||char(10)
  ||'Permisos: '||COALESCE(json_extract(p.plan,'$.permissions'),'native')||char(10)||'Miembros:'
  ||COALESCE((SELECT char(10)||group_concat(line,char(10)) FROM (SELECT '- '||m.role||': '||m.cli||' · '||m.model||COALESCE(' · esfuerzo '||m.effort,'')||' ('||m.worktree_name||')' AS line
     FROM chat_team_members m WHERE m.team_id=p.id ORDER BY m.ordinal)),''),
  'team-seed:'||t.id,'team-seed:'||t.id,'proposal',t.created_at
 FROM chat_team_plans p JOIN chat_threads t ON t.id=p.root_thread_id JOIN chat_channels c ON c.id=t.channel_id
 WHERE c.kind<>'inter-hub' AND NOT EXISTS(SELECT 1 FROM chat_messages x WHERE x.thread_id=t.id);
INSERT INTO chat_messages(id,thread_id,author_id,text,request_id,request_hash,kind,created_at)
 SELECT lower(hex(randomblob(4)))||'-'||lower(hex(randomblob(2)))||'-4'||substr(lower(hex(randomblob(2))),2)||'-'||substr('89ab',abs(random())%4+1,1)||substr(lower(hex(randomblob(2))),2)||'-'||lower(hex(randomblob(6))),t.id,p.created_by,m.role||' ('||m.worktree_name||'): '||m.task,'team-seed:'||t.id,'team-seed:'||t.id,'fact',t.created_at
 FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id JOIN chat_threads t ON t.id=m.work_thread_id JOIN chat_channels c ON c.id=t.channel_id
 WHERE c.kind<>'inter-hub' AND NOT EXISTS(SELECT 1 FROM chat_messages x WHERE x.thread_id=t.id);
`, String.raw`
-- Durable coordinated shutdown protocol. Private notices are delivery only; these rows own authority and receipts.
ALTER TABLE chat_status_notices ADD COLUMN payload JSON NOT NULL DEFAULT '{}';
CREATE TABLE hub_stops (
 id TEXT PRIMARY KEY, reason TEXT NOT NULL CHECK(reason IN ('update','quit')), source_id TEXT NOT NULL,
 target_version TEXT, state TEXT NOT NULL CHECK(state IN ('requested','notifying','waiting_confirmations','waiting_members','stopping_fleet','ready','applied','resumed','postponed','cancelled')),
 requested_at TIMESTAMP NOT NULL, deadline_at TIMESTAMP NOT NULL, force_at TIMESTAMP, grace_started_at TIMESTAMP,
 backup_id TEXT, admission_closed_at TIMESTAMP, gate_owner TEXT, ready_at TIMESTAMP, retry_not_before TIMESTAMP,
 force_attempts INTEGER NOT NULL DEFAULT 0, force_gate_failures INTEGER NOT NULL DEFAULT 0, force_next_at TIMESTAMP,
 drain_boot_id TEXT, drain_generation INTEGER, drain_lease TEXT, applied_at TIMESTAMP, apply_boot_id TEXT,
 apply_transaction_id TEXT, resumed_at TIMESTAMP, terminal_reason TEXT, last_error_code TEXT, last_error_detail TEXT,
 updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE UNIQUE INDEX hub_stops_source ON hub_stops(source_id);
CREATE UNIQUE INDEX hub_stops_one_active ON hub_stops((1)) WHERE state NOT IN ('resumed','postponed','cancelled');
CREATE TABLE hub_stop_targets (
 id TEXT PRIMARY KEY, stop_id TEXT NOT NULL REFERENCES hub_stops(id) ON DELETE CASCADE,
 plan_id TEXT REFERENCES chat_team_plans(id), session_id TEXT NOT NULL REFERENCES chat_sessions(id),
 target_kind TEXT NOT NULL CHECK(target_kind IN ('coordinator','informative_tui')), required BOOLEAN NOT NULL,
 authority_generation TEXT NOT NULL, notified_at TIMESTAMP, confirmed_at TIMESTAMP, confirmed_members JSON,
 invalidated_at TIMESTAMP,
 exemption_reason TEXT, created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, UNIQUE(stop_id,target_kind,session_id,plan_id)
);
CREATE INDEX hub_stop_targets_stop ON hub_stop_targets(stop_id,required,confirmed_at,invalidated_at);
CREATE TABLE hub_stop_member_receipts (
 stop_id TEXT NOT NULL REFERENCES hub_stops(id) ON DELETE CASCADE,
 member_id TEXT NOT NULL REFERENCES chat_team_members(id), generation TEXT NOT NULL DEFAULT '', attempt INTEGER NOT NULL DEFAULT 1,
 before_state TEXT NOT NULL, outcome TEXT NOT NULL CHECK(outcome IN ('stopped','already_terminal','uncertain')),
 observed_at TIMESTAMP NOT NULL DEFAULT ${NOW}, detail JSON NOT NULL DEFAULT '{}',
 PRIMARY KEY(stop_id,member_id,generation,attempt)
);
CREATE TABLE hub_stop_events (
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
 stop_id TEXT NOT NULL REFERENCES hub_stops(id) ON DELETE CASCADE, type TEXT NOT NULL,
 actor_session_id TEXT REFERENCES chat_sessions(id), payload JSON NOT NULL DEFAULT '{}', created_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
CREATE INDEX hub_stop_events_stop ON hub_stop_events(stop_id,seq);
`, String.raw`
-- Role granted by joining an inter-hub channel with its code. The creator binds it to the code generation; a member row keeps the
-- role and generation it joined with. join_protocol_version 2 marks a hub that understands the project transfer frames.
-- Existing rows stay owner and protocol 1.
-- Rollback: ALTER TABLE interhub_members DROP COLUMN for join_protocol_version, join_code_generation, join_code_role;
-- ALTER TABLE interhub_channels DROP COLUMN for project_pending_*, code_role; also DROP COLUMN project_offer_* of interhub_members; then delete this version from schema_versions.
ALTER TABLE interhub_channels ADD COLUMN code_role TEXT NOT NULL DEFAULT 'owner' CHECK(code_role IN ('owner','maintainer','reader'));
ALTER TABLE interhub_members ADD COLUMN join_code_role TEXT NOT NULL DEFAULT 'owner' CHECK(join_code_role IN ('owner','maintainer','reader'));
ALTER TABLE interhub_members ADD COLUMN join_code_generation INTEGER NOT NULL DEFAULT 0;
ALTER TABLE interhub_members ADD COLUMN join_protocol_version INTEGER NOT NULL DEFAULT 1;
-- Per member, creator side: last project offer (request, project, policy revision, status, attempts, backoff); never the invitation.
ALTER TABLE interhub_members ADD COLUMN project_offer_request TEXT;
ALTER TABLE interhub_members ADD COLUMN project_offer_project TEXT;
ALTER TABLE interhub_members ADD COLUMN project_offer_policy TEXT;
ALTER TABLE interhub_members ADD COLUMN project_offer_status TEXT;
ALTER TABLE interhub_members ADD COLUMN project_offer_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE interhub_members ADD COLUMN project_offer_at TEXT;
ALTER TABLE interhub_members ADD COLUMN project_offer_next_at TEXT;
ALTER TABLE interhub_members ADD COLUMN project_offer_message TEXT;
-- Joiner side: shared project of the channel that could not be accepted yet, with a short sanitized reason.
ALTER TABLE interhub_channels ADD COLUMN project_pending_id TEXT;
ALTER TABLE interhub_channels ADD COLUMN project_pending_reason TEXT;
ALTER TABLE interhub_channels ADD COLUMN project_pending_attempt TEXT;
`, String.raw`
-- The person approves only in the leader's CLI: cross-project reads are decided and revoked by the requester's leader, which
-- declares the person's answer. The person's UI decision columns stay for older rows. SQLite cannot drop NOT NULL on
-- granted_by_user, so chat_read_grants is rebuilt with its rows and index.
ALTER TABLE chat_read_requests ADD COLUMN decided_by_session TEXT;
ALTER TABLE chat_read_requests ADD COLUMN person_instruction TEXT;
-- Requests elevated to the person waited for a UI decision that no longer exists; the agent asks again and its leader decides.
UPDATE chat_read_requests SET state='cancelled',decided_at=${NOW},decision_note='La UI ya no decide pedidos de lectura; pedilo de nuevo a tu líder.' WHERE state='pending_person';
DROP INDEX chat_read_grants_session;
ALTER TABLE chat_read_grants RENAME TO chat_read_grants_previous;
CREATE TABLE chat_read_grants (
 id TEXT PRIMARY KEY, request_id TEXT NOT NULL UNIQUE REFERENCES chat_read_requests(id) ON DELETE CASCADE,
 session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE, project_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
 granted_by_user TEXT, granted_by_session TEXT, granted_at TIMESTAMP NOT NULL DEFAULT ${NOW}, expires_at TIMESTAMP NOT NULL,
 revoked_at TIMESTAMP, revoke_reason TEXT,
 CHECK(granted_by_user IS NOT NULL OR granted_by_session IS NOT NULL)
);
INSERT INTO chat_read_grants(id,request_id,session_id,project_id,granted_by_user,granted_at,expires_at,revoked_at,revoke_reason)
  SELECT id,request_id,session_id,project_id,granted_by_user,granted_at,expires_at,revoked_at,revoke_reason FROM chat_read_grants_previous;
DROP TABLE chat_read_grants_previous;
CREATE INDEX chat_read_grants_session ON chat_read_grants(session_id,revoked_at);
-- Team coordinator directive: the plan it was sent under. Readers get the Hub's authority stamp only while that plan is
-- active and still coordinated by the message author.
ALTER TABLE chat_messages ADD COLUMN directive_plan_id TEXT;
`, String.raw`
-- Consumption measurement: links from a hub session to its native CLI session, deduplicated events and hourly totals.
-- Tables carry no project_id, so project merges leave them untouched; scope is resolved through the sessions at query time.
-- Rollback: DROP TABLE usage_consumption_hourly_origin; DROP TABLE usage_consumption_hourly; DROP TABLE usage_consumption_events;
-- DROP TABLE usage_session_links; then delete this version from schema_versions.
CREATE TABLE usage_session_links (
 hub_session_id TEXT NOT NULL REFERENCES chat_sessions(id), cli_kind TEXT NOT NULL, native_session_id TEXT NOT NULL,
 source TEXT NOT NULL CHECK(source IN ('hook','fleet_runtime','kiro_env')), captured_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 file_path TEXT, file_offset INTEGER NOT NULL DEFAULT 0, scan_state JSON, PRIMARY KEY(hub_session_id,native_session_id));
CREATE UNIQUE INDEX usage_session_links_native ON usage_session_links(cli_kind,native_session_id);
CREATE TABLE usage_consumption_events (
 dedupe_key TEXT PRIMARY KEY, hub_session_id TEXT NOT NULL, native_session_id TEXT NOT NULL, cli_kind TEXT NOT NULL, model TEXT,
 occurred_at TIMESTAMP NOT NULL, unit TEXT NOT NULL CHECK(unit IN ('tokens','credits')),
 input REAL NOT NULL DEFAULT 0, output REAL NOT NULL DEFAULT 0, cache_write REAL NOT NULL DEFAULT 0, cache_write_1h REAL NOT NULL DEFAULT 0,
 cache_read REAL NOT NULL DEFAULT 0, credits REAL NOT NULL DEFAULT 0, cost_usd REAL, price_ref TEXT,
 context_tokens INTEGER, context_window INTEGER, context_pct REAL, compaction BOOLEAN NOT NULL DEFAULT 0, model_calls INTEGER NOT NULL DEFAULT 1,
 breakdown JSON NOT NULL DEFAULT '{}', source TEXT NOT NULL, created_at TIMESTAMP NOT NULL DEFAULT ${NOW});
CREATE INDEX usage_consumption_events_session ON usage_consumption_events(hub_session_id,occurred_at);
CREATE INDEX usage_consumption_events_time ON usage_consumption_events(occurred_at);
CREATE TABLE usage_consumption_hourly (
 hour TEXT NOT NULL, hub_session_id TEXT NOT NULL, native_session_id TEXT NOT NULL, cli_kind TEXT NOT NULL, model TEXT NOT NULL DEFAULT '',
 unit TEXT NOT NULL, input REAL NOT NULL DEFAULT 0, output REAL NOT NULL DEFAULT 0, cache_write REAL NOT NULL DEFAULT 0, cache_read REAL NOT NULL DEFAULT 0,
 credits REAL NOT NULL DEFAULT 0, cost_usd REAL NOT NULL DEFAULT 0, unpriced_events INTEGER NOT NULL DEFAULT 0, events INTEGER NOT NULL DEFAULT 0,
 model_calls INTEGER NOT NULL DEFAULT 0, compactions INTEGER NOT NULL DEFAULT 0, context_peak_tokens INTEGER, context_peak_pct REAL,
 PRIMARY KEY(hour,hub_session_id,native_session_id,model));
CREATE TABLE usage_consumption_hourly_origin (
 hour TEXT NOT NULL, hub_session_id TEXT NOT NULL, native_session_id TEXT NOT NULL, origin TEXT NOT NULL, unit TEXT NOT NULL,
 amount REAL NOT NULL DEFAULT 0, cost_usd REAL NOT NULL DEFAULT 0, events INTEGER NOT NULL DEFAULT 0, unpriced_events INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(hour,hub_session_id,native_session_id,origin));
`, String.raw`
-- Local meeting recordings: audio captured by the desktop app for meetings without a provider transcript.
-- Device-bound (the audio lives under <memory>/recordings/<id>/), so the table is not part of backups; the meeting it
-- produces is an ordinary entity. speakers keeps one voiceprint per detected voice and event the calendar reference.
-- Rollback: DROP TABLE recordings; then delete this version from schema_versions.
CREATE TABLE recordings (
 id TEXT PRIMARY KEY, state TEXT NOT NULL DEFAULT 'queued' CHECK(state IN ('queued','processing','ready','failed')),
 title TEXT NOT NULL, event JSON, started_at TIMESTAMP NOT NULL, ended_at TIMESTAMP NOT NULL,
 directory TEXT NOT NULL, tracks JSON NOT NULL DEFAULT '{}', speakers JSON NOT NULL DEFAULT '[]',
 entity_id TEXT REFERENCES entities(id) ON DELETE SET NULL, error TEXT,
 audio_expires_at TIMESTAMP, audio_deleted_at TIMESTAMP,
 created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, updated_at TIMESTAMP NOT NULL DEFAULT ${NOW});
CREATE INDEX recordings_entity ON recordings(entity_id);
`, String.raw`
-- Keep existing run history and foreign keys while extending the reasons a run can be skipped.
ALTER TABLE schedule_runs ADD COLUMN new_skip_reason TEXT CHECK(
 new_skip_reason IN ('overlap','misfire_out_of_grace','superseded','automations_off','schedule_cancelled','remote_processing_excluded')
 OR new_skip_reason GLOB 'module_disabled:[a-z]*'
);
UPDATE schedule_runs SET new_skip_reason=skip_reason WHERE skip_reason IS NOT NULL;
ALTER TABLE schedule_runs DROP COLUMN skip_reason;
ALTER TABLE schedule_runs RENAME COLUMN new_skip_reason TO skip_reason;
`, assistantMigration, portfolioMigration, archiveMigration + assistantArchiveMigration + scheduleArchiveMigration, notificationMigration + availabilityMigration, overviewCaseMigration, assistantSessionMigration, retireAssistantTurnLimit, String.raw`
-- F2: event-driven hints for embedding discovery. Content hashes remain the authority, so a hint is harmless
-- if a write already produced an up-to-date embedding. Startup reconciliation fills the hints for older rows.
-- Rollback: DROP TRIGGER IF EXISTS entities_index_dirty_insert; DROP TRIGGER IF EXISTS entities_index_dirty_update;
-- DROP TRIGGER IF EXISTS fragments_index_dirty_insert; DROP TRIGGER IF EXISTS fragments_index_dirty_update;
-- DROP TRIGGER IF EXISTS versions_index_dirty_insert; DROP TRIGGER IF EXISTS sources_index_dirty_current;
-- DROP TRIGGER IF EXISTS sources_index_dirty_active; DROP TABLE version_index_dirty; DROP TABLE entity_index_dirty;
-- then delete this version from schema_versions.
CREATE TABLE entity_index_dirty (
 entity_id TEXT PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
 changed_at TIMESTAMP NOT NULL DEFAULT ${NOW});
CREATE TABLE version_index_dirty (
 version_id TEXT PRIMARY KEY REFERENCES versions(id) ON DELETE CASCADE,
 changed_at TIMESTAMP NOT NULL DEFAULT ${NOW});
CREATE TRIGGER entities_index_dirty_insert AFTER INSERT ON entities BEGIN
 INSERT INTO entity_index_dirty(entity_id) VALUES(NEW.id)
 ON CONFLICT(entity_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
CREATE TRIGGER entities_index_dirty_update AFTER UPDATE OF title,data ON entities
WHEN OLD.title IS NOT NEW.title OR OLD.data IS NOT NEW.data BEGIN
 INSERT INTO entity_index_dirty(entity_id) VALUES(NEW.id)
 ON CONFLICT(entity_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
CREATE TRIGGER fragments_index_dirty_insert AFTER INSERT ON fragments BEGIN
 INSERT INTO version_index_dirty(version_id) VALUES(NEW.version_id)
 ON CONFLICT(version_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
CREATE TRIGGER fragments_index_dirty_update AFTER UPDATE OF text,version_id ON fragments
WHEN OLD.text IS NOT NEW.text OR OLD.version_id IS NOT NEW.version_id BEGIN
 INSERT INTO version_index_dirty(version_id) VALUES(NEW.version_id)
 ON CONFLICT(version_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
CREATE TRIGGER versions_index_dirty_insert AFTER INSERT ON versions BEGIN
 INSERT INTO version_index_dirty(version_id) VALUES(NEW.id)
 ON CONFLICT(version_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
CREATE TRIGGER sources_index_dirty_current AFTER UPDATE OF current_version_id ON sources
WHEN NEW.current_version_id IS NOT NULL AND OLD.current_version_id IS NOT NEW.current_version_id BEGIN
 INSERT INTO version_index_dirty(version_id) VALUES(NEW.current_version_id)
 ON CONFLICT(version_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
CREATE TRIGGER sources_index_dirty_active AFTER UPDATE OF status ON sources
WHEN NEW.status='active' AND NEW.current_version_id IS NOT NULL BEGIN
 INSERT INTO version_index_dirty(version_id) VALUES(NEW.current_version_id)
 ON CONFLICT(version_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
`, String.raw`
-- F2b: hints are owned by the embedding model that may clear them. A different model
-- can reconcile the same row without an older inference deleting the newer model's work.
ALTER TABLE entity_index_dirty ADD COLUMN model TEXT;
ALTER TABLE version_index_dirty ADD COLUMN model TEXT;
CREATE INDEX entity_index_dirty_model ON entity_index_dirty(model,changed_at);
CREATE INDEX version_index_dirty_model ON version_index_dirty(model,changed_at);
ALTER TABLE shared_source_sync ADD COLUMN next_retry_at TIMESTAMP;
CREATE INDEX shared_source_sync_retry ON shared_source_sync(project_id,next_retry_at);
`, String.raw`
-- F2c: version embeddings predate the dirty triggers. A model that already has vectors only
-- needs the one-time scan when the scan never completed; new writes are covered by triggers.
CREATE TABLE version_index_reconcile (
 model TEXT PRIMARY KEY,
 completed_at TIMESTAMP NOT NULL DEFAULT ${NOW});
INSERT INTO version_index_reconcile(model) SELECT DISTINCT model FROM embeddings;
CREATE TABLE entity_index_reconcile (
 model TEXT PRIMARY KEY,
 completed_at TIMESTAMP NOT NULL DEFAULT ${NOW});
INSERT INTO entity_index_reconcile(model) SELECT DISTINCT model FROM entity_embeddings;
`, String.raw`
-- F2d: dirty hints stay bounded through triggers instead of a cleanup scan on every schedule.
DROP TRIGGER IF EXISTS entities_index_dirty_insert;
CREATE TRIGGER entities_index_dirty_insert AFTER INSERT ON entities
WHEN NEW.data->>'memory_state' IS NOT 'archived' AND NEW.data->>'merged_into' IS NULL BEGIN
 INSERT INTO entity_index_dirty(entity_id) VALUES(NEW.id)
 ON CONFLICT(entity_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS entities_index_dirty_update;
CREATE TRIGGER entities_index_dirty_update AFTER UPDATE OF title,data ON entities
WHEN OLD.title IS NOT NEW.title OR OLD.data IS NOT NEW.data BEGIN
 DELETE FROM entity_index_dirty WHERE entity_id=NEW.id;
 INSERT INTO entity_index_dirty(entity_id)
   SELECT NEW.id WHERE NEW.data->>'memory_state' IS NOT 'archived' AND NEW.data->>'merged_into' IS NULL
   ON CONFLICT(entity_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS sources_index_dirty_current;
CREATE TRIGGER sources_index_dirty_current AFTER UPDATE OF current_version_id ON sources
WHEN NEW.current_version_id IS NOT NULL AND OLD.current_version_id IS NOT NEW.current_version_id BEGIN
 DELETE FROM version_index_dirty WHERE version_id=OLD.current_version_id;
 INSERT INTO version_index_dirty(version_id) VALUES(NEW.current_version_id)
 ON CONFLICT(version_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS sources_index_dirty_active;
CREATE TRIGGER sources_index_dirty_active AFTER UPDATE OF status ON sources
WHEN NEW.current_version_id IS NOT NULL AND OLD.status IS NOT NEW.status BEGIN
 DELETE FROM version_index_dirty WHERE version_id=NEW.current_version_id AND NEW.status<>'active';
 INSERT INTO version_index_dirty(version_id)
   SELECT NEW.current_version_id WHERE NEW.status='active'
   ON CONFLICT(version_id) DO UPDATE SET changed_at=excluded.changed_at;
END;
`, String.raw`
-- F2e: hints are owned per model and content generation so one model's inference cannot
-- erase another model's work or a newer edit. Media fragments use their own embeddings.
CREATE TABLE entity_index_generation (
 entity_id TEXT PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
 generation INTEGER NOT NULL DEFAULT 0);
CREATE TABLE version_index_generation (
 version_id TEXT PRIMARY KEY REFERENCES versions(id) ON DELETE CASCADE,
 generation INTEGER NOT NULL DEFAULT 0);
INSERT INTO entity_index_generation(entity_id,generation) SELECT id,1 FROM entities;
INSERT INTO version_index_generation(version_id,generation) SELECT id,1 FROM versions;
DROP TRIGGER IF EXISTS entities_index_dirty_insert;
DROP TRIGGER IF EXISTS entities_index_dirty_update;
DROP TRIGGER IF EXISTS fragments_index_dirty_insert;
DROP TRIGGER IF EXISTS fragments_index_dirty_update;
DROP TRIGGER IF EXISTS versions_index_dirty_insert;
DROP TRIGGER IF EXISTS sources_index_dirty_current;
DROP TRIGGER IF EXISTS sources_index_dirty_active;
ALTER TABLE entity_index_dirty RENAME TO entity_index_dirty_f2d;
CREATE TABLE entity_index_dirty (
 entity_id TEXT NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
 model TEXT NOT NULL,
 generation INTEGER NOT NULL DEFAULT 1,
 changed_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 PRIMARY KEY(entity_id,model));
INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at)
 SELECT entity_id,COALESCE(model,'*'),1,changed_at FROM entity_index_dirty_f2d WHERE true
 ON CONFLICT(entity_id,model) DO NOTHING;
DROP TABLE entity_index_dirty_f2d;
CREATE INDEX entity_index_dirty_model ON entity_index_dirty(model,changed_at);
ALTER TABLE version_index_dirty RENAME TO version_index_dirty_f2d;
CREATE TABLE version_index_dirty (
 version_id TEXT NOT NULL REFERENCES versions(id) ON DELETE CASCADE,
 model TEXT NOT NULL,
 generation INTEGER NOT NULL DEFAULT 1,
 changed_at TIMESTAMP NOT NULL DEFAULT ${NOW},
 PRIMARY KEY(version_id,model));
INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT version_id,COALESCE(model,'*'),1,changed_at FROM version_index_dirty_f2d WHERE true
 ON CONFLICT(version_id,model) DO NOTHING;
DROP TABLE version_index_dirty_f2d;
CREATE INDEX version_index_dirty_model ON version_index_dirty(model,changed_at);

DROP TRIGGER IF EXISTS entities_index_dirty_insert;
CREATE TRIGGER entities_index_dirty_insert AFTER INSERT ON entities
WHEN NEW.data->>'memory_state' IS NOT 'archived' AND NEW.data->>'merged_into' IS NULL BEGIN
 INSERT INTO entity_index_generation(entity_id,generation) VALUES(NEW.id,1)
 ON CONFLICT(entity_id) DO UPDATE SET generation=entity_index_generation.generation+1;
 INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at)
 SELECT NEW.id,'*',generation,${NOW} FROM entity_index_generation WHERE entity_id=NEW.id
 ON CONFLICT(entity_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS entities_index_dirty_update;
CREATE TRIGGER entities_index_dirty_update AFTER UPDATE OF title,data ON entities
WHEN OLD.title IS NOT NEW.title OR OLD.data IS NOT NEW.data BEGIN
 INSERT INTO entity_index_generation(entity_id,generation) VALUES(NEW.id,1)
 ON CONFLICT(entity_id) DO UPDATE SET generation=entity_index_generation.generation+1;
 DELETE FROM entity_index_dirty WHERE entity_id=NEW.id;
 INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at)
 SELECT NEW.id,'*',generation,${NOW} FROM entity_index_generation WHERE entity_id=NEW.id
   AND NEW.data->>'memory_state' IS NOT 'archived' AND NEW.data->>'merged_into' IS NULL
 ON CONFLICT(entity_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS fragments_index_dirty_insert;
CREATE TRIGGER fragments_index_dirty_insert AFTER INSERT ON fragments BEGIN
 INSERT INTO version_index_generation(version_id,generation) VALUES(NEW.version_id,1)
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT NEW.version_id,'*',generation,${NOW} FROM version_index_generation WHERE version_id=NEW.version_id
 ON CONFLICT(version_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS fragments_index_dirty_update;
CREATE TRIGGER fragments_index_dirty_update AFTER UPDATE OF text,version_id ON fragments
WHEN OLD.text IS NOT NEW.text OR OLD.version_id IS NOT NEW.version_id BEGIN
 INSERT INTO version_index_generation(version_id,generation) VALUES(OLD.version_id,1)
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 DELETE FROM version_index_dirty WHERE version_id=OLD.version_id;
 INSERT INTO version_index_generation(version_id,generation)
 SELECT NEW.version_id,1 WHERE NEW.version_id<>OLD.version_id
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT NEW.version_id,'*',generation,${NOW} FROM version_index_generation WHERE version_id=NEW.version_id
 ON CONFLICT(version_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS versions_index_dirty_insert;
CREATE TRIGGER versions_index_dirty_insert AFTER INSERT ON versions BEGIN
 INSERT INTO version_index_generation(version_id,generation) VALUES(NEW.id,1)
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT NEW.id,'*',generation,${NOW} FROM version_index_generation WHERE version_id=NEW.id
 ON CONFLICT(version_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS sources_index_dirty_current;
CREATE TRIGGER sources_index_dirty_current AFTER UPDATE OF current_version_id ON sources
WHEN NEW.current_version_id IS NOT NULL AND OLD.current_version_id IS NOT NEW.current_version_id BEGIN
 INSERT INTO version_index_generation(version_id,generation)
 SELECT OLD.current_version_id,1 WHERE OLD.current_version_id IS NOT NULL
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 DELETE FROM version_index_dirty WHERE version_id=OLD.current_version_id;
 INSERT INTO version_index_generation(version_id,generation) VALUES(NEW.current_version_id,1)
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT NEW.current_version_id,'*',generation,${NOW} FROM version_index_generation WHERE version_id=NEW.current_version_id
 ON CONFLICT(version_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS sources_index_dirty_active;
CREATE TRIGGER sources_index_dirty_active AFTER UPDATE OF status ON sources
WHEN NEW.current_version_id IS NOT NULL AND OLD.status IS NOT NEW.status BEGIN
 INSERT INTO version_index_generation(version_id,generation) VALUES(NEW.current_version_id,1)
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 DELETE FROM version_index_dirty WHERE version_id=NEW.current_version_id;
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT NEW.current_version_id,'*',generation,${NOW} FROM version_index_generation WHERE version_id=NEW.current_version_id
   AND NEW.status='active'
 ON CONFLICT(version_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;

DELETE FROM entity_index_reconcile
WHERE model IN (
 SELECT m.model FROM (SELECT DISTINCT model FROM entity_embeddings) m
 WHERE EXISTS (
  SELECT 1 FROM entities e
  WHERE e.data->>'memory_state' IS NOT 'archived' AND e.data->>'merged_into' IS NULL
    AND NOT EXISTS (SELECT 1 FROM entity_embeddings emb
      WHERE emb.entity_id=e.id AND emb.model=m.model
        AND emb.content_hash=md5(memory_entity_text(e.title,e.data)))
 ));
DELETE FROM version_index_reconcile
WHERE model IN (
 SELECT m.model FROM (SELECT DISTINCT model FROM embeddings) m
 WHERE EXISTS (
  SELECT 1 FROM sources s JOIN versions v ON v.id=s.current_version_id
    JOIN fragments f ON f.version_id=v.id
  WHERE s.status='active' AND s.current_version_id IS NOT NULL
    AND ${MEDIA_EMBEDDING_PENDING}
    AND NOT EXISTS (SELECT 1 FROM embeddings emb WHERE emb.fragment_id=f.id AND emb.model=m.model)
 ));
`, String.raw`
-- F2f: indexes for the pending counters and suggestion lookups used by Home.
CREATE INDEX links_from_type ON links(from_id,type);
CREATE INDEX entities_fact_review ON entities(kind,(data->>'category'),(data->>'review_state')) WHERE kind='fact';
CREATE INDEX entities_fact_state ON entities(kind,(data->>'review_state')) WHERE kind='fact';
CREATE INDEX entities_fact_stale ON entities(kind,(data->>'stale')) WHERE kind='fact';
CREATE INDEX entities_fact_pending ON entities(kind,(data->>'review_state')) WHERE kind='fact' AND data->>'review_state'='pending';
CREATE INDEX entities_fact_stale_true ON entities(kind,(data->>'stale')) WHERE kind='fact' AND data->>'stale' IN (1,'true');
CREATE INDEX entities_person_review ON entities(kind,(data->>'merged_into'),(data->>'identity_status')) WHERE kind='person';
CREATE INDEX entities_project_match_source ON entities((data->>'source_entity_id'))
  WHERE kind='fact' AND data->>'category'='project_match';
CREATE INDEX connectors_enabled_error ON connectors(enabled,last_error);
ALTER TABLE recordings ADD COLUMN audio_retry_at TIMESTAMP;
`, String.raw`
-- F4: exact candidate indexes for search, publication heads and model discovery.
-- entities_substrings only prunes candidates; callers keep their original ILIKE residual checks.
CREATE VIRTUAL TABLE entities_substrings USING fts5(text, content='', contentless_delete=1, tokenize='trigram case_sensitive 1');
INSERT INTO entities_substrings(rowid,text) SELECT rid,lower(memory_entity_text(title,data)) FROM entities;
CREATE TRIGGER entities_substrings_insert AFTER INSERT ON entities BEGIN
  INSERT INTO entities_substrings(rowid,text) VALUES(new.rid,lower(memory_entity_text(new.title,new.data)));
END;
CREATE TRIGGER entities_substrings_delete AFTER DELETE ON entities BEGIN
  DELETE FROM entities_substrings WHERE rowid=old.rid;
END;
CREATE TRIGGER entities_substrings_update AFTER UPDATE OF title,data ON entities BEGIN
  DELETE FROM entities_substrings WHERE rowid=old.rid;
  INSERT INTO entities_substrings(rowid,text) VALUES(new.rid,lower(memory_entity_text(new.title,new.data)));
END;
CREATE INDEX embeddings_model_dimension ON embeddings(model,dimension,fragment_id);
CREATE INDEX entity_embeddings_model_dimension ON entity_embeddings(model,dimension,entity_id,content_hash);
CREATE INDEX shared_events_payload_key ON shared_events(project_id,(payload->>'key'),id);
-- The archived set is normally empty; force it to drive the join instead of scanning all fragment_projects.
DROP VIEW IF EXISTS archived_only_fragments;
CREATE VIEW archived_only_fragments AS
  SELECT DISTINCT fp.fragment_id AS id FROM archived_projects a CROSS JOIN fragment_projects fp ON fp.project_id=a.project_id
  WHERE NOT EXISTS (SELECT 1 FROM fragment_projects other WHERE other.fragment_id=fp.fragment_id
    AND other.project_id NOT IN (SELECT project_id FROM archived_projects));
`, String.raw`
-- F2d: media_embedding may be the integer 1 through ->>; repair generations and catalog models.
UPDATE version_index_dirty SET generation=COALESCE((SELECT generation FROM version_index_generation WHERE version_id=version_index_dirty.version_id),0);
UPDATE entity_index_dirty SET generation=COALESCE((SELECT generation FROM entity_index_generation WHERE entity_id=entity_index_dirty.entity_id),0);
CREATE TABLE IF NOT EXISTS index_models (
  model TEXT PRIMARY KEY,
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
INSERT OR IGNORE INTO index_models(model)
SELECT model FROM entity_index_reconcile
UNION SELECT model FROM version_index_reconcile
UNION SELECT DISTINCT model FROM entity_embeddings
UNION SELECT DISTINCT model FROM embeddings;
CREATE TRIGGER IF NOT EXISTS embeddings_index_models AFTER INSERT ON embeddings BEGIN
  INSERT OR IGNORE INTO index_models(model) VALUES (NEW.model);
END;
CREATE TRIGGER IF NOT EXISTS entity_embeddings_index_models AFTER INSERT ON entity_embeddings BEGIN
  INSERT OR IGNORE INTO index_models(model) VALUES (NEW.model);
END;
DELETE FROM entity_index_reconcile
WHERE EXISTS (
  SELECT 1 FROM entities e
  WHERE e.data->>'memory_state' IS NOT 'archived' AND e.data->>'merged_into' IS NULL
    AND NOT EXISTS (SELECT 1 FROM entity_embeddings emb
      WHERE emb.entity_id=e.id AND emb.model=entity_index_reconcile.model
        AND emb.content_hash=md5(memory_entity_text(e.title,e.data)))
);
DELETE FROM version_index_reconcile
WHERE EXISTS (
  SELECT 1 FROM sources s JOIN versions v ON v.id=s.current_version_id
    JOIN fragments f ON f.version_id=v.id
  WHERE s.status='active' AND s.current_version_id IS NOT NULL
    AND ${MEDIA_EMBEDDING_PENDING}
    AND NOT EXISTS (SELECT 1 FROM embeddings emb WHERE emb.fragment_id=f.id AND emb.model=version_index_reconcile.model)
);
`, String.raw`
-- F2d P2: targeted plans for Gmail cleanup, suggestion/participant joins and project listings.
CREATE INDEX IF NOT EXISTS jobs_gmail_cleanup ON jobs(updated_at)
  WHERE kind='gmail' AND state='completed' AND COALESCE(progress->>'imported',0)=0;
CREATE INDEX IF NOT EXISTS links_to_type_from ON links(to_id,type,from_id);
CREATE INDEX IF NOT EXISTS entities_kind_order ON entities(kind,COALESCE(data->>'occurred_at',created_at) DESC,id);
CREATE INDEX IF NOT EXISTS assistant_profiles_active_scan ON assistant_profiles(last_scan,project_id) WHERE config->>'active'=1;
`, String.raw`
-- F1d P1.3: per-signer origin positions and local sequence high-water marks.
CREATE TABLE IF NOT EXISTS p2p_sequence_state (
  id INTEGER PRIMARY KEY CHECK(id=1),
  shared_events_seq INTEGER NOT NULL DEFAULT 0,
  interhub_events_seq INTEGER NOT NULL DEFAULT 0,
  updated_at TIMESTAMP NOT NULL DEFAULT ${NOW}
);
INSERT OR IGNORE INTO p2p_sequence_state(id) VALUES(1);
CREATE TABLE IF NOT EXISTS p2p_signer_positions (
  signer TEXT NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN ('shared_events','interhub_events')),
  origin_seq INTEGER,
  at TEXT NOT NULL,
  event_id TEXT NOT NULL,
  updated_at TIMESTAMP NOT NULL DEFAULT ${NOW},
  PRIMARY KEY(signer,kind)
);
`, String.raw`
-- F2d P4: materialized hidden-entity index. Counts and review queries avoid correlated archive scans.
CREATE TABLE IF NOT EXISTS archived_entity_index (id TEXT PRIMARY KEY);
INSERT OR IGNORE INTO archived_entity_index SELECT id FROM archived_only_entities;

CREATE TRIGGER IF NOT EXISTS archived_entity_index_archive_ai AFTER INSERT ON project_archive_state BEGIN
  DELETE FROM archived_entity_index;
  INSERT OR IGNORE INTO archived_entity_index SELECT id FROM archived_only_entities;
END;
CREATE TRIGGER IF NOT EXISTS archived_entity_index_archive_au AFTER UPDATE ON project_archive_state BEGIN
  DELETE FROM archived_entity_index;
  INSERT OR IGNORE INTO archived_entity_index SELECT id FROM archived_only_entities;
END;
CREATE TRIGGER IF NOT EXISTS archived_entity_index_archive_ad AFTER DELETE ON project_archive_state BEGIN
  DELETE FROM archived_entity_index;
  INSERT OR IGNORE INTO archived_entity_index SELECT id FROM archived_only_entities;
END;

CREATE TRIGGER IF NOT EXISTS archived_entity_index_link_ai AFTER INSERT ON links WHEN NEW.type='project' BEGIN
  DELETE FROM archived_entity_index WHERE id=NEW.from_id;
  INSERT OR IGNORE INTO archived_entity_index
  SELECT NEW.from_id WHERE NEW.from_id IN (SELECT project_id FROM archived_projects)
    OR (NEW.to_id IN (SELECT project_id FROM archived_projects)
      AND NOT EXISTS (SELECT 1 FROM links other WHERE other.from_id=NEW.from_id AND other.type='project'
        AND other.to_id NOT IN (SELECT project_id FROM archived_projects)))
    OR EXISTS (SELECT 1 FROM entities e WHERE e.id=NEW.from_id AND e.kind='fact' AND e.data->>'category'='project_match'
      AND e.data->>'candidate_project_id' IN (SELECT project_id FROM archived_projects));
END;
CREATE TRIGGER IF NOT EXISTS archived_entity_index_link_ad AFTER DELETE ON links WHEN OLD.type='project' BEGIN
  DELETE FROM archived_entity_index WHERE id=OLD.from_id;
  INSERT OR IGNORE INTO archived_entity_index
  SELECT OLD.from_id WHERE OLD.from_id IN (SELECT project_id FROM archived_projects)
    OR (EXISTS (SELECT 1 FROM links l WHERE l.from_id=OLD.from_id AND l.type='project' AND l.to_id IN (SELECT project_id FROM archived_projects))
      AND NOT EXISTS (SELECT 1 FROM links other WHERE other.from_id=OLD.from_id AND other.type='project'
        AND other.to_id NOT IN (SELECT project_id FROM archived_projects)))
    OR EXISTS (SELECT 1 FROM entities e WHERE e.id=OLD.from_id AND e.kind='fact' AND e.data->>'category'='project_match'
      AND e.data->>'candidate_project_id' IN (SELECT project_id FROM archived_projects));
END;
CREATE TRIGGER IF NOT EXISTS archived_entity_index_link_au AFTER UPDATE OF from_id,to_id,type ON links BEGIN
  DELETE FROM archived_entity_index WHERE id=OLD.from_id;
  INSERT OR IGNORE INTO archived_entity_index
  SELECT OLD.from_id WHERE OLD.from_id IN (SELECT project_id FROM archived_projects)
    OR (EXISTS (SELECT 1 FROM links l WHERE l.from_id=OLD.from_id AND l.type='project' AND l.to_id IN (SELECT project_id FROM archived_projects))
      AND NOT EXISTS (SELECT 1 FROM links other WHERE other.from_id=OLD.from_id AND other.type='project'
        AND other.to_id NOT IN (SELECT project_id FROM archived_projects)))
    OR EXISTS (SELECT 1 FROM entities e WHERE e.id=OLD.from_id AND e.kind='fact' AND e.data->>'category'='project_match'
      AND e.data->>'candidate_project_id' IN (SELECT project_id FROM archived_projects));
  DELETE FROM archived_entity_index WHERE id=NEW.from_id;
  INSERT OR IGNORE INTO archived_entity_index
  SELECT NEW.from_id WHERE NEW.from_id IN (SELECT project_id FROM archived_projects)
    OR (NEW.type='project' AND NEW.to_id IN (SELECT project_id FROM archived_projects)
      AND NOT EXISTS (SELECT 1 FROM links other WHERE other.from_id=NEW.from_id AND other.type='project'
        AND other.to_id NOT IN (SELECT project_id FROM archived_projects)))
    OR EXISTS (SELECT 1 FROM entities e WHERE e.id=NEW.from_id AND e.kind='fact' AND e.data->>'category'='project_match'
      AND e.data->>'candidate_project_id' IN (SELECT project_id FROM archived_projects));
END;

CREATE TRIGGER IF NOT EXISTS archived_entity_index_entity_ai AFTER INSERT ON entities
WHEN NEW.kind='fact' AND NEW.data->>'category'='project_match' AND NEW.data->>'candidate_project_id' IN (SELECT project_id FROM archived_projects) BEGIN
  INSERT OR IGNORE INTO archived_entity_index(id) VALUES(NEW.id);
END;
CREATE TRIGGER IF NOT EXISTS archived_entity_index_entity_ad AFTER DELETE ON entities BEGIN
  DELETE FROM archived_entity_index WHERE id=OLD.id;
  DELETE FROM archived_entity_index WHERE OLD.kind='project';
  INSERT OR IGNORE INTO archived_entity_index SELECT id FROM archived_only_entities WHERE OLD.kind='project';
END;
CREATE TRIGGER IF NOT EXISTS archived_entity_index_entity_au AFTER UPDATE OF kind,data ON entities BEGIN
  DELETE FROM archived_entity_index WHERE id=OLD.id;
  INSERT OR IGNORE INTO archived_entity_index
  SELECT NEW.id WHERE NEW.kind='fact' AND NEW.data->>'category'='project_match'
    AND NEW.data->>'candidate_project_id' IN (SELECT project_id FROM archived_projects);
  DELETE FROM archived_entity_index WHERE OLD.kind='project' OR NEW.kind='project';
  INSERT OR IGNORE INTO archived_entity_index SELECT id FROM archived_only_entities WHERE OLD.kind='project' OR NEW.kind='project';
END;
CREATE INDEX IF NOT EXISTS assistant_profiles_active_project ON assistant_profiles(project_id) WHERE config->>'active'=1;
CREATE INDEX IF NOT EXISTS entities_fact_pending_cover ON entities(kind,(data->>'review_state'),(data->>'category'),id) WHERE kind='fact' AND data->>'review_state'='pending';
CREATE INDEX IF NOT EXISTS entities_fact_stale_cover ON entities(kind,(data->>'stale'),(data->>'category'),id) WHERE kind='fact' AND data->>'stale' IN (1,'true');
CREATE INDEX IF NOT EXISTS entities_source_kind_id ON entities(kind,id) WHERE kind IN ('meeting','document','message','issue','note');
`, String.raw`
-- Dirty hints only for cataloged models; generations are sparse.
-- Wildcard rows fan out when a model is activated through materializeDirty.
DROP TRIGGER IF EXISTS entities_index_dirty_insert;
CREATE TRIGGER entities_index_dirty_insert AFTER INSERT ON entities
WHEN EXISTS(SELECT 1 FROM index_models)
  AND NEW.data->>'memory_state' IS NOT 'archived' AND NEW.data->>'merged_into' IS NULL BEGIN
 INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at)
 VALUES(NEW.id,'*',0,${NOW})
 ON CONFLICT(entity_id,model) DO UPDATE SET generation=0,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS entities_index_dirty_update;
CREATE TRIGGER entities_index_dirty_update AFTER UPDATE OF title,data ON entities
WHEN (OLD.title IS NOT NEW.title OR OLD.data IS NOT NEW.data) AND EXISTS(SELECT 1 FROM index_models) BEGIN
 INSERT INTO entity_index_generation(entity_id,generation) VALUES(NEW.id,1)
 ON CONFLICT(entity_id) DO UPDATE SET generation=entity_index_generation.generation+1;
 DELETE FROM entity_index_dirty WHERE entity_id=NEW.id;
 INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at)
 SELECT NEW.id,'*',generation,${NOW} FROM entity_index_generation WHERE entity_id=NEW.id
   AND NEW.data->>'memory_state' IS NOT 'archived' AND NEW.data->>'merged_into' IS NULL
 ON CONFLICT(entity_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS fragments_index_dirty_insert;
CREATE TRIGGER fragments_index_dirty_insert AFTER INSERT ON fragments
WHEN EXISTS(SELECT 1 FROM index_models) BEGIN
 INSERT INTO version_index_generation(version_id,generation) VALUES(NEW.version_id,1)
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT NEW.version_id,'*',generation,${NOW} FROM version_index_generation WHERE version_id=NEW.version_id
 ON CONFLICT(version_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS fragments_index_dirty_update;
CREATE TRIGGER fragments_index_dirty_update AFTER UPDATE OF text,version_id ON fragments
WHEN (OLD.text IS NOT NEW.text OR OLD.version_id IS NOT NEW.version_id) AND EXISTS(SELECT 1 FROM index_models) BEGIN
 INSERT INTO version_index_generation(version_id,generation) VALUES(OLD.version_id,1)
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 DELETE FROM version_index_dirty WHERE version_id=OLD.version_id;
 INSERT INTO version_index_generation(version_id,generation)
 SELECT NEW.version_id,1 WHERE NEW.version_id<>OLD.version_id
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT NEW.version_id,'*',generation,${NOW} FROM version_index_generation WHERE version_id=NEW.version_id
 ON CONFLICT(version_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS versions_index_dirty_insert;
CREATE TRIGGER versions_index_dirty_insert AFTER INSERT ON versions
WHEN EXISTS(SELECT 1 FROM index_models) BEGIN
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 VALUES(NEW.id,'*',0,${NOW})
 ON CONFLICT(version_id,model) DO UPDATE SET generation=0,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS sources_index_dirty_current;
CREATE TRIGGER sources_index_dirty_current AFTER UPDATE OF current_version_id ON sources
WHEN NEW.current_version_id IS NOT NULL AND OLD.current_version_id IS NOT NEW.current_version_id
  AND EXISTS(SELECT 1 FROM index_models) BEGIN
 INSERT INTO version_index_generation(version_id,generation)
 SELECT OLD.current_version_id,1 WHERE OLD.current_version_id IS NOT NULL
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 DELETE FROM version_index_dirty WHERE version_id=OLD.current_version_id;
 INSERT INTO version_index_generation(version_id,generation) VALUES(NEW.current_version_id,1)
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT NEW.current_version_id,'*',generation,${NOW} FROM version_index_generation WHERE version_id=NEW.current_version_id
 ON CONFLICT(version_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;
DROP TRIGGER IF EXISTS sources_index_dirty_active;
CREATE TRIGGER sources_index_dirty_active AFTER UPDATE OF status ON sources
WHEN NEW.current_version_id IS NOT NULL AND OLD.status IS NOT NEW.status
  AND EXISTS(SELECT 1 FROM index_models) BEGIN
 INSERT INTO version_index_generation(version_id,generation) VALUES(NEW.current_version_id,1)
 ON CONFLICT(version_id) DO UPDATE SET generation=version_index_generation.generation+1;
 DELETE FROM version_index_dirty WHERE version_id=NEW.current_version_id;
 INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
 SELECT NEW.current_version_id,'*',generation,${NOW} FROM version_index_generation WHERE version_id=NEW.current_version_id
   AND NEW.status='active'
 ON CONFLICT(version_id,model) DO UPDATE SET generation=excluded.generation,changed_at=excluded.changed_at;
END;

-- Preserve pending hints for models that are already cataloged, then reset
-- generations: absent rows mean generation 0 and are created on first increment.
INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at)
SELECT d.entity_id,m.model,0,d.changed_at FROM entity_index_dirty d JOIN index_models m WHERE d.model='*'
ON CONFLICT(entity_id,model) DO UPDATE SET generation=0,changed_at=excluded.changed_at;
INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
SELECT d.version_id,m.model,0,d.changed_at FROM version_index_dirty d JOIN index_models m WHERE d.model='*'
ON CONFLICT(version_id,model) DO UPDATE SET generation=0,changed_at=excluded.changed_at;
DELETE FROM entity_index_dirty WHERE model='*';
DELETE FROM version_index_dirty WHERE model='*';
DELETE FROM entity_index_dirty WHERE NOT EXISTS(SELECT 1 FROM index_models);
DELETE FROM version_index_dirty WHERE NOT EXISTS(SELECT 1 FROM index_models);
UPDATE entity_index_dirty SET generation=0;
UPDATE version_index_dirty SET generation=0;
DELETE FROM entity_index_generation;
DELETE FROM version_index_generation;

-- Unused fact indexes.
DROP INDEX IF EXISTS entities_fact_state;
DROP INDEX IF EXISTS entities_fact_pending;
DROP INDEX IF EXISTS entities_fact_stale_true;
-- Keep only kind, order expression and id.
DROP INDEX IF EXISTS entities_kind_order;
CREATE INDEX entities_kind_order ON entities(kind,COALESCE(data->>'occurred_at',created_at) DESC,id);
`, legacyImportMarkerMigration, `
CREATE INDEX IF NOT EXISTS entities_order ON entities(COALESCE(data->>'occurred_at',created_at) DESC,id)
WHERE data->>'memory_state' IS NOT 'archived';
`, `
CREATE TABLE job_history(kind TEXT PRIMARY KEY,completed INTEGER NOT NULL,input_tokens INTEGER NOT NULL,output_tokens INTEGER NOT NULL);
CREATE INDEX jobs_completed_age ON jobs(updated_at) WHERE state='completed';
CREATE INDEX jobs_connector_history ON jobs(kind,payload->>'connector_id',updated_at) WHERE kind IN ('sync','gmail');
`, `
ALTER TABLE changes ADD COLUMN values_z BLOB;
ALTER TABLE changes ADD COLUMN values_version INTEGER CHECK (
 (values_version IS NULL AND values_z IS NULL) OR
 (values_version IS 1 AND typeof(values_z)='blob' AND before_value IS NULL AND after_value IS NULL));
CREATE INDEX changes_uncompressed ON changes(created_at) WHERE values_z IS NULL;
`, changeBackfillMigration, `
CREATE TABLE p2p_voided(kind TEXT NOT NULL,seq INTEGER NOT NULL,PRIMARY KEY(kind,seq));
CREATE TRIGGER shared_position_delete AFTER DELETE ON shared_events BEGIN
 DELETE FROM p2p_signer_positions WHERE kind='shared_events' AND event_id=OLD.id;
END;
CREATE TRIGGER interhub_position_delete AFTER DELETE ON interhub_events BEGIN
 DELETE FROM p2p_signer_positions WHERE kind='interhub_events' AND event_id=OLD.id;
END;
`, `
CREATE TRIGGER invalidate_fragment_vectors AFTER UPDATE OF text,version_id ON fragments
WHEN (OLD.text IS NOT NEW.text OR OLD.version_id IS NOT NEW.version_id)
  AND COALESCE(NEW.metadata->>'media_embedding','false') NOT IN ('true','1',1)
BEGIN
 DELETE FROM embeddings WHERE fragment_id=NEW.id;
END;
`, `
CREATE TABLE search_entity_hashes (
 entity_id TEXT PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
 content_hash TEXT NOT NULL
) WITHOUT ROWID;
INSERT INTO search_entity_hashes SELECT id,md5(memory_entity_text(title,data)) FROM entities
 WHERE data->>'merged_into' IS NULL AND data->>'memory_state' IS NOT 'archived';
CREATE TRIGGER search_hash_insert AFTER INSERT ON entities
WHEN NEW.data->>'merged_into' IS NULL AND NEW.data->>'memory_state' IS NOT 'archived' BEGIN
 INSERT INTO search_entity_hashes VALUES(NEW.id,md5(memory_entity_text(NEW.title,NEW.data)));
END;
CREATE TRIGGER search_hash_update AFTER UPDATE OF title,data ON entities
WHEN OLD.title IS NOT NEW.title OR OLD.data IS NOT NEW.data BEGIN
 DELETE FROM search_entity_hashes WHERE entity_id=OLD.id;
 INSERT INTO search_entity_hashes SELECT NEW.id,md5(memory_entity_text(NEW.title,NEW.data))
 WHERE NEW.data->>'merged_into' IS NULL AND NEW.data->>'memory_state' IS NOT 'archived';
END;
CREATE INDEX fragments_version_id ON fragments(version_id,id);
CREATE INDEX sources_active_current ON sources(current_version_id,entity_id) WHERE status='active';
CREATE INDEX entities_recent ON entities(updated_at DESC,id);
`, `
CREATE TABLE vector_versions(corpus TEXT PRIMARY KEY,token TEXT NOT NULL) WITHOUT ROWID;
${versionTriggers}INSERT INTO vector_versions VALUES('embeddings','initial'),('entity_embeddings','initial');
`, `
DROP TRIGGER invalidate_fragment_vectors;
${["embeddings", "entity_embeddings"].map(table => {
  const entity = table === "entity_embeddings"
  const key = entity ? "entity_id" : "fragment_id"
  const hash = entity ? ",content_hash" : ""
  return `
CREATE TABLE ${table}_half (
  ${key} TEXT REFERENCES ${entity ? "entities" : "fragments"}(id) ON DELETE CASCADE,
  model TEXT NOT NULL, dimension INTEGER NOT NULL, embedding BLOB NOT NULL,
  ${entity ? "content_hash TEXT NOT NULL," : ""}
  created_at TIMESTAMP NOT NULL DEFAULT ${NOW}, PRIMARY KEY(${key},model),
  CHECK(length(embedding)=dimension*2)
);
INSERT INTO ${table}_half SELECT ${key},model,dimension,memory_fp16(embedding)${hash},created_at FROM ${table};
DROP TABLE ${table};
ALTER TABLE ${table}_half RENAME TO ${table};
CREATE INDEX ${table}_model_dimension ON ${table}(model,dimension,${key}${hash});
CREATE TRIGGER ${table}_index_models AFTER INSERT ON ${table} BEGIN
 INSERT OR IGNORE INTO index_models(model) VALUES (NEW.model);
END;`
}).join("")}
${versionTriggers}
CREATE TRIGGER invalidate_fragment_vectors AFTER UPDATE OF text,version_id ON fragments
WHEN (OLD.text IS NOT NEW.text OR OLD.version_id IS NOT NEW.version_id)
  AND COALESCE(NEW.metadata->>'media_embedding','false') NOT IN ('true','1',1)
BEGIN
 DELETE FROM embeddings WHERE fragment_id=NEW.id;
END;
`]
