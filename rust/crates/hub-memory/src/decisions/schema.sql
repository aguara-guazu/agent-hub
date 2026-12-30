CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS decision_requests (
  request_id TEXT PRIMARY KEY,
  owner_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  artifact_id TEXT NOT NULL,
  revision INTEGER NOT NULL,
  canonical_digest TEXT NOT NULL,
  project_ids TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('open','locked','expired','revoked','superseded','closed')),
  code_salt INTEGER NOT NULL DEFAULT 0,
  code_hmac TEXT NOT NULL,
  failed_attempts INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  UNIQUE(run_id, revision)
);
CREATE UNIQUE INDEX IF NOT EXISTS decision_requests_live_code ON decision_requests(owner_id, code_hmac) WHERE state IN ('open','locked');
CREATE TABLE IF NOT EXISTS channel_bindings (
  id TEXT PRIMARY KEY,
  request_id TEXT NOT NULL REFERENCES decision_requests(request_id),
  owner_id TEXT NOT NULL,
  integration TEXT NOT NULL CHECK(integration IN ('gmail','slack')),
  account TEXT NOT NULL,
  conversation TEXT,
  team TEXT,
  remote_user TEXT,
  provenance TEXT NOT NULL DEFAULT '',
  delivery_ref TEXT,
  state TEXT NOT NULL CHECK(state IN ('reserved','active','quarantined','closed')),
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS decision_items (
  request_id TEXT NOT NULL REFERENCES decision_requests(request_id),
  item_id TEXT NOT NULL,
  ordinal INTEGER NOT NULL,
  kind TEXT NOT NULL,
  project_id TEXT NOT NULL,
  summary TEXT NOT NULL,
  exact_effect TEXT NOT NULL,
  effect_digest TEXT NOT NULL,
  operation_key TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('pending','approved','rejected','expired','revoked','superseded','blocked_uncertain')),
  PRIMARY KEY(request_id, item_id),
  UNIQUE(request_id, ordinal)
);
CREATE TABLE IF NOT EXISTS outbox (
  delivery_id TEXT PRIMARY KEY,
  request_id TEXT NOT NULL REFERENCES decision_requests(request_id),
  binding_id TEXT NOT NULL REFERENCES channel_bindings(id),
  integration TEXT NOT NULL,
  account TEXT NOT NULL,
  correlation TEXT NOT NULL,
  native_id TEXT,
  native_thread TEXT,
  state TEXT NOT NULL CHECK(state IN ('reserved','sending','sent','uncertain','failed')),
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  UNIQUE(integration, account, correlation)
);
CREATE UNIQUE INDEX IF NOT EXISTS outbox_target ON outbox(request_id, integration, account) WHERE state <> 'failed';
CREATE INDEX IF NOT EXISTS outbox_native ON outbox(integration, account, native_id);
CREATE TABLE IF NOT EXISTS inbound (
  integration TEXT NOT NULL, account TEXT NOT NULL, native_message_id TEXT NOT NULL,
  request_id TEXT, outcome TEXT NOT NULL, received_at TEXT NOT NULL,
  PRIMARY KEY(integration, account, native_message_id)
);
CREATE TABLE IF NOT EXISTS follow_ups (
  request_id TEXT NOT NULL, ordinal INTEGER NOT NULL, project_id TEXT NOT NULL, text TEXT NOT NULL,
  integration TEXT NOT NULL, account TEXT NOT NULL, native_message_id TEXT NOT NULL, created_at TEXT NOT NULL,
  PRIMARY KEY(request_id, ordinal)
);
CREATE UNIQUE INDEX IF NOT EXISTS follow_ups_project ON follow_ups(request_id, project_id);
CREATE TABLE IF NOT EXISTS delivery_releases (delivery_id TEXT PRIMARY KEY, released_at TEXT NOT NULL, reason TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS follow_up_claims (request_id TEXT NOT NULL, project_id TEXT NOT NULL, consumer_ref TEXT NOT NULL, claimed_at TEXT NOT NULL, PRIMARY KEY(request_id, project_id));
CREATE TABLE IF NOT EXISTS reply_failures (integration TEXT NOT NULL, account TEXT NOT NULL, at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS reply_failures_account ON reply_failures(integration, account, at);
CREATE TABLE IF NOT EXISTS grants (
  request_id TEXT NOT NULL, item_id TEXT NOT NULL,
  integration TEXT NOT NULL, account TEXT NOT NULL, native_message_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY(request_id, item_id)
);
CREATE TABLE IF NOT EXISTS action_intents (
  intent_id TEXT PRIMARY KEY,
  request_id TEXT NOT NULL, item_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  effect TEXT NOT NULL,
  effect_digest TEXT NOT NULL,
  operation_key TEXT NOT NULL,
  generation INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL CHECK(state IN ('pending','prepared','dispatching','succeeded','rejected_before_dispatch','uncertain')),
  remote_ref TEXT, result_digest TEXT, error_code TEXT,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  UNIQUE(request_id, item_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS action_intents_live_effect ON action_intents(effect_digest) WHERE state IN ('dispatching','uncertain','succeeded');
CREATE UNIQUE INDEX IF NOT EXISTS action_intents_live_operation ON action_intents(operation_key) WHERE state IN ('dispatching','uncertain','succeeded');
