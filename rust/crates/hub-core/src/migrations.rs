//! Schema of `hub.db`. The ids are the ones 1.0.3 records, so either version opens the same file.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use hub_contracts::core::now_iso;
use hub_store::Result;
use rusqlite::Connection;

struct Migration {
    id: &'static str,
    /// Added when missing, before `sql` runs: table, column and definition.
    columns: &'static [(&'static str, &'static str, &'static str)],
    sql: &'static str,
}

const TEXT: &str = "TEXT NOT NULL DEFAULT ''";

const MIGRATIONS: [Migration; 8] = [
    Migration {
        id: "0001_esquema_inicial",
        columns: &[],
        sql: include_str!("migrations/0001_esquema_inicial.sql"),
    },
    Migration {
        id: "0002_local_client_sync",
        columns: &[],
        sql: "CREATE TABLE IF NOT EXISTS local_client_sync (
            agent_id TEXT PRIMARY KEY REFERENCES agent_instances(id) ON DELETE CASCADE,
            snapshot_hash TEXT NOT NULL DEFAULT '',
            synced_at TEXT NOT NULL
        )",
    },
    Migration {
        id: "0003_mcp_server_auth",
        columns: &[("mcp_servers", "auth", "TEXT NOT NULL DEFAULT 'none'")],
        sql: "",
    },
    Migration {
        id: "0004_app_settings",
        columns: &[],
        sql: "CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
    },
    Migration {
        id: "0005_skill_source",
        columns: &[
            ("skills", "source", "TEXT NOT NULL DEFAULT 'hub'"),
            ("skills", "source_path", TEXT),
            ("skills", "source_ref", TEXT),
            ("skills", "source_machine_id", TEXT),
            ("agent_instances", "account_skills", TEXT),
        ],
        sql: "",
    },
    Migration {
        id: "0006_tool_call_principal",
        columns: &[
            ("tool_call_logs", "call_id", "TEXT"),
            ("tool_call_logs", "principal", "TEXT"),
            ("tool_call_logs", "run_id", "TEXT"),
            ("tool_call_logs", "intent_id", "TEXT"),
        ],
        sql: "CREATE INDEX IF NOT EXISTS ix_call_run ON tool_call_logs (run_id, created_at)",
    },
    Migration {
        id: "0007_agent_unmanaged",
        columns: &[("agent_instances", "unmanaged", TEXT)],
        sql: "",
    },
    Migration {
        id: "0008_catalog_soft_delete",
        columns: &[
            ("mcp_servers", "deleted_at", "TEXT"),
            ("skills", "deleted_at", "TEXT"),
        ],
        sql: "CREATE INDEX IF NOT EXISTS ix_mcp_server_deleted ON mcp_servers (deleted_at)
            WHERE deleted_at IS NOT NULL;
        CREATE INDEX IF NOT EXISTS ix_skill_deleted ON skills (deleted_at)
            WHERE deleted_at IS NOT NULL",
    },
];

fn names(connection: &Connection, query: &str) -> Result<HashSet<String>> {
    let mut statement = connection.prepare(query)?;
    let names = statement.query_map([], |row| row.get(0))?;
    Ok(names.collect::<rusqlite::Result<_>>()?)
}

fn apply(connection: &Connection, migration: &Migration) -> Result<()> {
    for (table, column, definition) in migration.columns {
        let present = names(
            connection,
            &format!("SELECT name FROM pragma_table_info('{table}')"),
        )?;
        if !present.contains(*column) {
            connection.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    connection.execute_batch(migration.sql)?;
    connection.execute(
        "INSERT INTO schema_migrations (id, applied_at) VALUES (?, ?)",
        [migration.id, &now_iso()],
    )?;
    Ok(())
}

/// Brings the schema up to date. A file that already had data is copied first, next to itself; the
/// result is that copy.
pub fn migrate(connection: &Connection, file: &Path) -> Result<Option<PathBuf>> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            id TEXT PRIMARY KEY,
            applied_at TEXT NOT NULL
        )",
    )?;
    let applied = names(connection, "SELECT id FROM schema_migrations")?;
    let pending: Vec<&Migration> = MIGRATIONS
        .iter()
        .filter(|migration| !applied.contains(migration.id))
        .collect();
    if pending.is_empty() {
        return Ok(None);
    }
    let tables = names(
        connection,
        "SELECT name FROM sqlite_master WHERE type = 'table'",
    )?;
    let copy = if tables.contains("alembic_version") || tables.contains("organizations") {
        connection.query_row("PRAGMA wal_checkpoint(FULL)", [], |_| Ok(()))?;
        let mut name = file.as_os_str().to_owned();
        name.push(format!(".{}.bak", now_iso().replace([':', '.'], "-")));
        let copy = PathBuf::from(name);
        fs::copy(file, &copy)?;
        Some(copy)
    } else {
        None
    };
    let transaction = connection.unchecked_transaction()?;
    for migration in pending {
        apply(&transaction, migration)?;
    }
    transaction.commit()?;
    Ok(copy)
}
