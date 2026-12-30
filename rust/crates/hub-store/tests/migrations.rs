//! Fresh and chained schemas, upgrades with history compression and refusal of unknown versions.

#![allow(clippy::unwrap_used, clippy::panic)]

use hub_store::migrations::{
    MigrationOptions, QUICK_CHECK_SETTING, VersionState, apply, migrate_file, migration_count,
    read_versions, validate_versions,
};
use hub_store::{DEFAULT_BUSY_TIMEOUT, Engine, Role};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// `sqlite_master` digest of the 81 migrations as built by 1.0.1.
const SCHEMA_DIGEST: &str = "01668de2";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("hub-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(std::fs::canonicalize(path).unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(file: &Path) -> Engine {
    Engine::open(file, Role::Writer, DEFAULT_BUSY_TIMEOUT).unwrap()
}

fn digest(engine: &Engine) -> (usize, String) {
    let rows = engine
        .query(
            "SELECT type||'|'||name||'|'||tbl_name||'|'||coalesce(sql,'') AS line FROM sqlite_master ORDER BY type,name",
            &[],
        )
        .unwrap();
    let lines: Vec<&str> = rows.iter().map(|row| row.text("line").unwrap()).collect();
    let hash = hex::encode(Sha256::digest(lines.join("\n").as_bytes()));
    (lines.len(), hash[..8].to_owned())
}

/// A database stopped before the migration at `count + 1`.
fn partial(file: &Path, count: usize) -> Engine {
    let engine = open(file);
    engine
        .exec("CREATE TABLE schema_versions (version INTEGER PRIMARY KEY, applied_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')))")
        .unwrap();
    let skipped: Vec<i64> = (count as i64 + 1..=migration_count() as i64).collect();
    engine.exec("BEGIN IMMEDIATE").unwrap();
    apply(&engine, &skipped, &mut || Ok(())).unwrap();
    engine.exec("COMMIT").unwrap();
    engine
}

#[test]
fn fresh_and_chained_schemas_match() {
    let scratch = Scratch::new();
    let fresh = scratch.0.join("fresh.sqlite");
    let applied = migrate_file(&fresh, MigrationOptions::default()).unwrap();
    assert_eq!(applied, migration_count());
    let chained = scratch.0.join("chained.sqlite");
    let engine = partial(&chained, migration_count());
    assert_eq!(digest(&engine), (464, SCHEMA_DIGEST.to_owned()));
    assert_eq!(digest(&open(&fresh)), (464, SCHEMA_DIGEST.to_owned()));
    let versions = read_versions(&fresh).unwrap();
    assert_eq!(validate_versions(&versions).unwrap(), VersionState::Current);
    assert_eq!(
        migrate_file(&fresh, MigrationOptions::default()).unwrap(),
        0
    );
}

#[test]
fn upgrade_compresses_old_changes() {
    let scratch = Scratch::new();
    let file = scratch.0.join("memory-v1.sqlite");
    let probe = open(&scratch.0.join("probe.sqlite"));
    probe.exec("CREATE TABLE marker(x)").unwrap();
    // The version that follows the one adding `values_z` is the batched backfill.
    let text: Vec<String> =
        serde_json::from_str(include_str!("../assets/migrations.json")).unwrap();
    let backfill = text
        .iter()
        .position(|sql| sql == "SELECT 1 /* changes: compressed history */")
        .unwrap();
    let engine = partial(&file, backfill);
    let columns = engine
        .query("SELECT name,\"notnull\" AS required,dflt_value AS fallback,type FROM pragma_table_info('changes')", &[])
        .unwrap();
    let mut names = Vec::new();
    let mut values = Vec::new();
    for column in &columns {
        let name = column.text("name").unwrap();
        let value = match name {
            "id" => "1",
            "before_value" => "'{\"a\":1}'",
            "after_value" => "NULL",
            "created_at" => "'2000-01-01T00:00:00.000Z'",
            _ if column.number("required") == Some(1.0) && column.text("fallback").is_none() => {
                "'x'"
            }
            _ => continue,
        };
        names.push(name.to_owned());
        values.push(value);
    }
    engine
        .exec("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON")
        .unwrap();
    engine
        .exec(&format!(
            "INSERT INTO changes({}) VALUES({})",
            names.join(","),
            values.join(",")
        ))
        .unwrap();
    drop(engine);
    let options = MigrationOptions {
        quick_check: true,
        ..MigrationOptions::default()
    };
    assert_eq!(
        migrate_file(&file, options).unwrap(),
        migration_count() - backfill
    );
    let engine = open(&file);
    let rows = engine
        .query(
            "SELECT before_value AS b,values_version AS v,values_z AS z FROM changes",
            &[],
        )
        .unwrap();
    assert_eq!(rows[0].get("b"), Some(&hub_store::Cell::Null));
    assert_eq!(rows[0].number("v"), Some(1.0));
    let mut frame = Vec::new();
    let mut decoder = flate2::read::ZlibDecoder::new(rows[0].blob("z").unwrap());
    std::io::Read::read_to_end(&mut decoder, &mut frame).unwrap();
    assert_eq!(
        frame,
        [&[0, 0, 0, 7, 255, 255, 255, 255][..], br#"{"a":1}"#].concat()
    );
    let setting = engine
        .query(
            "SELECT value FROM settings WHERE key=$1",
            &[QUICK_CHECK_SETTING.into()],
        )
        .unwrap();
    assert!(
        setting[0]
            .json("value")
            .unwrap()
            .unwrap()
            .get("migrated_at")
            .is_some()
    );
}

#[test]
fn unknown_versions_leave_the_file_untouched() {
    let scratch = Scratch::new();
    for (versions, code) in [
        ("(9999)", "memory_schema_newer"),
        ("(2)", "memory_migration_failed"),
    ] {
        let file = scratch.0.join(format!("{code}.sqlite"));
        let engine = Engine::open(&file, Role::Probe, DEFAULT_BUSY_TIMEOUT).unwrap();
        engine
            .exec(&format!(
                "CREATE TABLE schema_versions(version INTEGER PRIMARY KEY); INSERT INTO schema_versions VALUES{versions}"
            ))
            .unwrap();
        drop(engine);
        let before = std::fs::read(&file).unwrap();
        let error = migrate_file(&file, MigrationOptions::default()).unwrap_err();
        assert_eq!(error.to_string(), code);
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert!(!file.with_extension("sqlite-wal").exists());
    }
}

/// The deadline also stops a statement that is running, and the transaction is undone.
#[test]
fn the_deadline_interrupts_the_statement_in_progress() {
    let scratch = std::env::temp_dir().join(format!("hub-slow-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&scratch).unwrap();
    let file = scratch.join("memory-v1.sqlite");
    let setup = rusqlite::Connection::open(&file).unwrap();
    setup
        .execute_batch(
            "CREATE TABLE schema_versions (version INTEGER PRIMARY KEY, applied_at TIMESTAMP);
             CREATE TRIGGER slow AFTER INSERT ON schema_versions BEGIN
               SELECT count(*) FROM (
                 WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<300000000)
                 SELECT x FROM c);
             END;",
        )
        .unwrap();
    let options = MigrationOptions {
        timeout: std::time::Duration::from_millis(400),
        ..MigrationOptions::default()
    };
    let started = std::time::Instant::now();
    let error = migrate_file(&file, options).unwrap_err();
    assert_eq!(error.to_string(), "memory_migration_failed");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let tables: i64 = setup
        .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tables, 2);
    assert_eq!(tables, 2);
    // An engine failure leaves as the code of 1.0.1.
    let damaged = scratch.join("damaged.sqlite");
    std::fs::write(&damaged, vec![7u8; 8192]).unwrap();
    let error = migrate_file(&damaged, MigrationOptions::default()).unwrap_err();
    assert_eq!(error.to_string(), "memory_migration_failed");
    drop(setup);
    std::fs::remove_dir_all(scratch).unwrap();
}
