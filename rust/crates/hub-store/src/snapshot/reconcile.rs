//! A restored memory keeps no authority over processes, deliveries or schedules of its past.

use super::sequences::checkpoint;
use crate::Result;
use rusqlite::{Connection, TransactionBehavior};
use std::path::Path;

/// Statements run only for the tables the restored schema has. A parameter receives the export time.
const RULES: [(&str, &str); 15] = [
    (
        "chat_sessions",
        "UPDATE chat_sessions SET key_hash='restored-'||id,lease_until=NULL,process_id=NULL,
         process_started=NULL,gateway_session_id=NULL,native_id=NULL,state='offline',
         closed_at=COALESCE(closed_at,?),capability='next_turn'",
    ),
    (
        "chat_deliveries",
        "UPDATE chat_deliveries SET attempts=5,next_attempt_at='9999-12-31T23:59:59.999Z',
         error='restored_delivery_uncertain' WHERE handled_at IS NULL AND cancelled_at IS NULL",
    ),
    (
        "chat_team_members",
        "UPDATE chat_team_members SET runtime=NULL,invitation_hash=NULL,invitation_expires_at=NULL,
         state=CASE WHEN state IN ('prepared','workspace_intent','workspace_created',
         'launch_intent','accepted','unknown') THEN 'paused' ELSE state END",
    ),
    (
        "chat_team_plans",
        "UPDATE chat_team_plans SET state='paused' WHERE state NOT IN ('completed','cancelled')",
    ),
    (
        "hub_stops",
        "UPDATE hub_stops SET state='cancelled',
         terminal_reason='restored_without_process_authority',gate_owner=NULL,
         last_error_code='restored_without_process_authority',updated_at=?
         WHERE state NOT IN ('resumed','postponed','cancelled')",
    ),
    (
        "schedules",
        "UPDATE schedules SET state='paused',paused_by='system',next_run_at=NULL
         WHERE state='active'",
    ),
    (
        "schedule_runs",
        "UPDATE schedule_runs SET state='interrupted',error_code='hub_restart',next_attempt_at=NULL
         WHERE state IN ('pending','running','deferred')",
    ),
    (
        "schedule_run_attempts",
        "UPDATE schedule_run_attempts SET host_pid=NULL,host_started=NULL,cli_pid=NULL,
         cli_started=NULL,boot_id=NULL,
         state=CASE WHEN state IN ('starting','running') THEN 'orphan_unverified' ELSE state END",
    ),
    (
        "schedule_deliveries",
        "UPDATE schedule_deliveries SET
         state=CASE WHEN state='sending' THEN 'uncertain' ELSE 'skipped' END,
         error_code=COALESCE(error_code,'hub_restart') WHERE state IN ('sending','pending')",
    ),
    (
        "schedule_artifacts",
        "UPDATE schedule_artifacts SET effects='[]',authority='unavailable'",
    ),
    (
        "schedule_item_states",
        "UPDATE schedule_item_states SET
         state=CASE WHEN state='dispatching' THEN 'uncertain' ELSE 'unverifiable' END
         WHERE state IN ('proposed','approved','dispatching')",
    ),
    (
        "project_automation",
        "UPDATE project_automation SET enabled=0,coordinator_session_id=NULL",
    ),
    ("connectors", "UPDATE connectors SET enabled=0"),
    (
        "liveness_incidents",
        "UPDATE liveness_incidents SET status='resolved',resolution='restored'
         WHERE status='open'",
    ),
    (
        "settings",
        "DELETE FROM settings WHERE key IN ('update_hint','update_admission')",
    ),
];

/// `reconcileRestoredMemory` on a private copy of the memory database.
pub(super) fn reconcile_restored_memory(path: &Path, exported_at: &str) -> Result<()> {
    let mut database = Connection::open(path)?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (table, sql) in &RULES {
        let found = transaction
            .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1")?
            .exists([table])?;
        if !found {
            continue;
        }
        let mut statement = transaction.prepare(sql)?;
        if statement.parameter_count() == 0 {
            statement.execute([])?;
        } else {
            statement.execute([exported_at])?;
        }
    }
    transaction.commit()?;
    checkpoint(&database)
}
