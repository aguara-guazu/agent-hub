//! Schema versions and migrations of the memory database.
//!
//! The statements and the fresh schema are exported from the TypeScript sources by
//! `scripts/export-schema.mjs`.

use crate::engine::{DEFAULT_BUSY_TIMEOUT, Engine, Role};
use crate::locks::{LockOptions, acquire_file_locks};
use crate::value::{Cell, Param, Row};
use crate::{Error, Result};
use flate2::Compression;
use flate2::write::ZlibEncoder;
use hub_js::JsValue;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MIGRATIONS_JSON: &str = include_str!("../assets/migrations.json");
const FRESH_SCHEMA_JSON: &str = include_str!("../assets/fresh-schema.json");

/// Placeholder statement replaced by the batched compression of the change history.
const CHANGE_BACKFILL: &str = "SELECT 1 /* changes: compressed history */";
/// Set after a successful migration and consumed by the background integrity check.
pub const QUICK_CHECK_SETTING: &str = "migration_quick_check_pending";
pub const MIGRATION_TIMEOUT: Duration = Duration::from_secs(600);

const VERSIONS_TABLE: &str = "CREATE TABLE IF NOT EXISTS schema_versions (version INTEGER PRIMARY KEY, applied_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')))";
const INSERT_VERSION: &str = "INSERT INTO schema_versions(version) VALUES($1)";

fn strings(value: &JsValue) -> Option<Vec<String>> {
    match value {
        JsValue::Array(items) => items
            .iter()
            .map(|item| match item {
                JsValue::String(text) => text.to_utf8(),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// Empty only if the embedded asset is damaged, which every entry point refuses.
static MIGRATIONS: LazyLock<Vec<String>> = LazyLock::new(|| {
    hub_js::parse(MIGRATIONS_JSON)
        .ok()
        .as_ref()
        .and_then(strings)
        .unwrap_or_default()
});

fn migrations() -> Result<&'static [String]> {
    if MIGRATIONS.is_empty() {
        return Err(Error::rejected("memory_migration_failed"));
    }
    Ok(&MIGRATIONS)
}

pub fn migration_count() -> usize {
    MIGRATIONS.len()
}

/// The fresh schema, only if it was generated from the embedded statements.
fn fresh_schema() -> Option<String> {
    let artifact = hub_js::parse(FRESH_SCHEMA_JSON).ok()?;
    let text = |key: &str| match artifact.get(key) {
        Some(JsValue::String(text)) => text.to_utf8(),
        _ => None,
    };
    let hash = hex::encode(Sha256::digest(MIGRATIONS_JSON.as_bytes()));
    (text("hash")? == hash).then(|| text("sql")).flatten()
}

fn sibling(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// On Windows the separators, the drive and the verbatim prefix travel escaped, so `SQLite`
/// receives the path unchanged.
pub(crate) fn immutable_uri(file: &Path) -> String {
    let mut uri = String::from("file:");
    for byte in file.to_string_lossy().bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' | b'~' => {
                uri.push(char::from(byte));
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri.push_str("?immutable=1");
    uri
}

/// Reads `schema_versions` without writing, so that a rejected database stays byte-identical.
pub fn read_versions(file: &Path) -> Result<Vec<i64>> {
    match fs::metadata(file) {
        Ok(info) if info.len() == 0 => return Ok(Vec::new()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    // Without a live WAL, immutable mode avoids creating -wal and -shm beside the database.
    let live = fs::metadata(sibling(file, "-wal")).is_ok_and(|wal| wal.len() > 0);
    let connection = if live {
        Connection::open_with_flags(file, flags)?
    } else {
        Connection::open_with_flags(immutable_uri(file), flags | OpenFlags::SQLITE_OPEN_URI)?
    };
    connection.busy_timeout(Duration::from_millis(250))?;
    let table = connection
        .query_row(
            "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='schema_versions'",
            [],
            |_| Ok(()),
        )
        .optional()?;
    if table.is_none() {
        return Ok(Vec::new());
    }
    let mut statement =
        connection.prepare("SELECT version FROM schema_versions ORDER BY version")?;
    let versions = statement
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(versions)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionState {
    Current,
    Pending,
}

/// Accepts only the exact prefix `1..=k` of the known migrations.
pub fn validate_versions(versions: &[i64]) -> Result<VersionState> {
    let known = migrations()?.len() as i64;
    if versions.iter().any(|version| *version > known) {
        return Err(Error::rejected("memory_schema_newer"));
    }
    let mut sorted = versions.to_vec();
    sorted.sort_unstable();
    if !sorted.iter().copied().eq(1..=sorted.len() as i64) {
        return Err(Error::rejected("memory_migration_failed"));
    }
    Ok(if sorted.len() as i64 == known {
        VersionState::Current
    } else {
        VersionState::Pending
    })
}

const BACKFILL_READ: &str =
    "SELECT id,CAST(before_value AS BLOB) AS b,CAST(after_value AS BLOB) AS a
  FROM changes WHERE values_z IS NULL AND created_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 days')
  ORDER BY created_at LIMIT 256";
const BACKFILL_SAVE: &str = "UPDATE changes SET before_value=NULL,after_value=NULL,values_z=$1,values_version=1 WHERE id=$2 AND values_z IS NULL";

/// zlib frame of two length-prefixed values; `0xffffffff` marks a null one.
fn pack_change(row: &Row) -> Result<Vec<Param>> {
    let (before, after) = (row.blob("b"), row.blob("a"));
    let mut frame = Vec::new();
    for value in [before, after] {
        let length = match value {
            Some(bytes) => {
                u32::try_from(bytes.len()).map_err(|_| Error::rejected("change_length"))?
            }
            None => u32::MAX,
        };
        frame.extend(length.to_be_bytes());
    }
    frame.extend(before.unwrap_or_default());
    frame.extend(after.unwrap_or_default());
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
    encoder.write_all(&frame)?;
    let id = match row.get("id") {
        Some(Cell::Text(text)) => Param::Text(text.clone()),
        Some(Cell::Number(x)) => Param::Number(*x),
        _ => Param::Null,
    };
    Ok(vec![Param::Blob(encoder.finish()?), id])
}

/// Compresses one batch of old change values; the result is the number of rows read.
/// The caller provides the transaction.
pub fn compact_change_batch(engine: &Engine) -> Result<usize> {
    let rows = engine.query(BACKFILL_READ, &[])?;
    let packed = rows.iter().map(pack_change).collect::<Result<Vec<_>>>()?;
    engine.many(BACKFILL_SAVE, &packed)
}

/// Runs the missing migrations inside the caller's transaction. `checkpoint` runs before each
/// statement and aborts the migration by failing.
pub fn apply(
    engine: &Engine,
    applied: &[i64],
    checkpoint: &mut dyn FnMut() -> Result<()>,
) -> Result<usize> {
    let done: HashSet<i64> = applied.iter().copied().collect();
    let mut count = 0;
    for (index, sql) in migrations()?.iter().enumerate() {
        let version = index as i64 + 1;
        if done.contains(&version) {
            continue;
        }
        checkpoint()?;
        if sql == CHANGE_BACKFILL {
            // The schema is durable before the first batch; this version stays pending until
            // every batch has committed.
            loop {
                checkpoint()?;
                engine.exec("COMMIT; BEGIN IMMEDIATE")?;
                if compact_change_batch(engine)? == 0 {
                    break;
                }
            }
        }
        engine.exec(sql)?;
        engine.query(INSERT_VERSION, &[Param::Number(version as f64)])?;
        count += 1;
    }
    Ok(count)
}

#[derive(Debug, Clone, Copy)]
pub struct MigrationOptions {
    /// Records that the background integrity check is due.
    pub quick_check: bool,
    pub timeout: Duration,
}

impl Default for MigrationOptions {
    fn default() -> Self {
        Self {
            quick_check: false,
            timeout: MIGRATION_TIMEOUT,
        }
    }
}

fn record_quick_check(engine: &Engine) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .and_then(hub_js::iso_string)
        .ok_or_else(|| Error::rejected("Invalid time value"))?;
    let value = JsValue::Object(vec![(
        "migrated_at".into(),
        JsValue::String(now.as_str().into()),
    )]);
    engine.query(
        "INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        &[QUICK_CHECK_SETTING.into(), Param::Json(value)],
    )?;
    Ok(())
}

/// Brings an open writer to the current schema. The caller owns no transaction.
pub fn migrate_engine(engine: &Engine, options: MigrationOptions) -> Result<usize> {
    let deadline = Instant::now() + options.timeout;
    let mut checkpoint = || {
        if Instant::now() > deadline {
            return Err(Error::rejected("memory_migration_failed"));
        }
        Ok(())
    };
    // The checkpoints run between statements; this also stops the one in progress.
    let interrupt = engine.connection().get_interrupt_handle();
    let (finished, expired) = channel::<()>();
    let timeout = options.timeout;
    let watchdog = thread::Builder::new()
        .name("hub-store-migration-watchdog".to_owned())
        .spawn(move || {
            if expired.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout) {
                interrupt.interrupt();
            }
        })?;
    engine.exec("BEGIN IMMEDIATE")?;
    let mut run = || -> Result<usize> {
        engine.exec(VERSIONS_TABLE)?;
        let versions: Vec<i64> = engine
            .query("SELECT version FROM schema_versions", &[])?
            .iter()
            .filter_map(|row| row.number("version"))
            .map(|x| x as i64)
            .collect();
        if validate_versions(&versions)? == VersionState::Current {
            return Ok(0);
        }
        // `schema_versions` itself is the only object an empty database has at this point.
        let empty = versions.is_empty()
            && engine
                .query(
                    "SELECT 1 FROM sqlite_schema WHERE name<>'schema_versions' LIMIT 1",
                    &[],
                )?
                .is_empty();
        let applied = match empty.then(fresh_schema).flatten() {
            Some(schema) => {
                engine.exec(&schema)?;
                let count = migrations()?.len();
                let rows: Vec<Vec<Param>> = (1..=count)
                    .map(|version| vec![Param::Number(version as f64)])
                    .collect();
                engine.many(INSERT_VERSION, &rows)?
            }
            None => apply(engine, &versions, &mut checkpoint)?,
        };
        if applied > 0 && options.quick_check {
            record_quick_check(engine)?;
        }
        checkpoint()?;
        Ok(applied)
    };
    let outcome = run().and_then(|applied| engine.exec("COMMIT").map(|()| applied));
    drop(finished);
    // The thread only waits and interrupts: nothing to recover from it.
    let _ = watchdog.join();
    match outcome {
        Ok(applied) => Ok(applied),
        Err(error) => {
            // The original failure is reported; a finished transaction rejects the rollback.
            let _ = engine.exec("ROLLBACK");
            Err(error)
        }
    }
}

/// What a failed migration reports outside the crate; the raw failure goes to the log.
pub(crate) fn migration_error(error: Error) -> Error {
    let code = error.to_string();
    if matches!(
        code.as_str(),
        "memory_migration_failed" | "memory_schema_newer" | "database_hardlink_unsupported"
    ) {
        return error;
    }
    crate::log::report("migration", &error);
    Error::rejected("memory_migration_failed")
}

/// Migrates a database file under its exclusive data lock. A newer or inconsistent schema is
/// refused without being modified.
pub fn migrate_file(file: &Path, options: MigrationOptions) -> Result<usize> {
    migrate_locked(file, options).map_err(migration_error)
}

fn migrate_locked(file: &Path, options: MigrationOptions) -> Result<usize> {
    if validate_versions(&read_versions(file)?)? == VersionState::Current {
        return Ok(0);
    }
    let held = acquire_file_locks(
        &[file.to_path_buf()],
        LockOptions::with_timeout(options.timeout),
    )?;
    // Another process may have completed the schema while the lock was awaited.
    let applied = if validate_versions(&read_versions(file)?)? == VersionState::Current {
        0
    } else {
        let engine = Engine::open(file, Role::Writer, DEFAULT_BUSY_TIMEOUT)?;
        engine.exec("PRAGMA temp_store=FILE; PRAGMA mmap_size=0")?;
        migrate_engine(&engine, options)?
    };
    held.release()?;
    Ok(applied)
}
