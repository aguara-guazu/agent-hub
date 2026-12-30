//! A restore applied at the next start, over a synthetic profile.

#![allow(clippy::unwrap_used, clippy::panic, unsafe_code)]

use hub_store::snapshot::*;
use hub_store::{Database, DatabaseOptions};
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// JSON nested deeper than the Hub accepts, which a backup still has to carry as text.
fn deep() -> String {
    let depth = hub_js::MAX_DEPTH + 1;
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

fn profile() -> (Scratch, PathBuf) {
    let root = std::env::temp_dir().join(format!("hub-restore-{}", uuid::Uuid::new_v4()));
    let memory = root.join("memory");
    fs::create_dir_all(memory.join("originals/a")).unwrap();
    fs::write(memory.join("originals/a/kept.txt"), "at backup").unwrap();
    let root = fs::canonicalize(root).unwrap();
    memory_sql(
        &root,
        &format!(
            "INSERT INTO entities(id,kind,title,data) VALUES\
             ('00000000-0000-4000-8000-000000000001','note','first','{{}}');\
             INSERT INTO settings(key,value) VALUES('deep','{}')",
            deep()
        ),
    );
    sql(
        &root.join("hub.db"),
        "PRAGMA journal_mode=WAL; CREATE TABLE kv(k TEXT); INSERT INTO kv VALUES('at backup')",
    );
    (Scratch(root.clone()), root)
}

fn memory_file(root: &Path) -> PathBuf {
    root.join("memory/memory-v1.sqlite")
}

fn sql(file: &Path, batch: &str) {
    let database = Connection::open(file).unwrap();
    database.execute_batch(batch).unwrap();
}

/// Through the Hub connection, which has the functions the triggers call.
fn memory_sql(root: &Path, batch: &str) {
    let database = Database::open(&memory_file(root), DatabaseOptions::default()).unwrap();
    database.execute(batch).wait().unwrap();
    database.close();
}

fn read(file: &Path, query: &str) -> String {
    Connection::open(file)
        .unwrap()
        .query_row(query, [], |row| row.get(0))
        .unwrap()
}

fn store(root: &Path) -> SnapshotStore {
    let options = SnapshotOptions {
        hub_database: Some(root.join("hub.db")),
        ..SnapshotOptions::default()
    };
    SnapshotStore::new(&root.join("memory"), &root.join("vault"), options)
}

const TITLES: &str = "SELECT group_concat(title,',') FROM (SELECT title FROM entities ORDER BY id)";

fn change(root: &Path) {
    memory_sql(
        root,
        "UPDATE entities SET title='changed' WHERE title='first';\
         DELETE FROM settings WHERE key='deep'",
    );
    sql(&root.join("hub.db"), "UPDATE kv SET k='changed'");
    fs::write(root.join("memory/originals/a/kept.txt"), "changed").unwrap();
    fs::write(root.join("memory/originals/later.txt"), "later").unwrap();
}

fn leftovers(root: &Path) -> Vec<String> {
    fs::read_dir(root.join("memory/backups"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.starts_with("journal")
                || [".restore", ".rollback", ".final"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
        .collect()
}

#[test]
fn a_prepared_restore_is_applied_or_undone_at_the_next_start() {
    // SAFETY: the only test of this binary; no other thread of this process exists yet.
    unsafe {
        std::env::set_var(
            "AGENTHUB_BACKUP_AUTH_KEY",
            "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc",
        );
    }
    applied();
    undone();
}

fn applied() {
    let (_scratch, root) = profile();
    let store = store(&root);
    assert!(!store.recovery_pending().unwrap());
    let receipt = store.create(CreateOptions::default()).unwrap();
    change(&root);
    // An archive from outside the profile is staged as a copy that the finished restore removes.
    let outside = root.join("outside.snapshot");
    fs::copy(&receipt.path, &outside).unwrap();
    store
        .prepare_restore(&outside, PrepareOptions::default())
        .unwrap();
    assert!(store.recovery_pending().unwrap());

    let recovery = store.recover_at_startup().unwrap();
    assert_eq!(recovery.action, RecoveryAction::Restored);
    assert_eq!(read(&memory_file(&root), TITLES), "first");
    let stored = read(
        &memory_file(&root),
        "SELECT CAST(value AS TEXT) FROM settings WHERE key='deep'",
    );
    assert_eq!(stored, deep());
    assert_eq!(read(&root.join("hub.db"), "SELECT k FROM kv"), "at backup");
    let originals = root.join("memory/originals");
    assert_eq!(
        fs::read_to_string(originals.join("a/kept.txt")).unwrap(),
        "at backup"
    );
    // Files added after the backup stay.
    assert!(originals.join("later.txt").exists());
    assert_eq!(leftovers(&root), Vec::<String>::new());
    assert!(outside.exists() && receipt.path.exists());
    drop(Database::open(&memory_file(&root), DatabaseOptions::default()).unwrap());
    assert_eq!(
        store.recover_at_startup().unwrap().action,
        RecoveryAction::None
    );
}

/// A staged file altered after preparing: the live data stays as it was.
fn undone() {
    let (_scratch, root) = profile();
    let store = store(&root);
    let receipt = store.create(CreateOptions::default()).unwrap();
    change(&root);
    let prepared = store
        .prepare_restore(&receipt.path, PrepareOptions::default())
        .unwrap();
    fs::write(prepared.staging.join("originals/a/kept.txt"), "tampered").unwrap();
    let error = store.recover_at_startup().unwrap_err();
    assert_eq!(
        error.to_string(),
        "snapshot_recovery_failed:snapshot_restore_hash_mismatch"
    );
    assert_eq!(read(&memory_file(&root), TITLES), "changed");
    assert_eq!(read(&root.join("hub.db"), "SELECT k FROM kv"), "changed");
    // The next start quarantines what the failed restore staged.
    assert_eq!(
        store.recover_at_startup().unwrap().action,
        RecoveryAction::Discarded
    );
    drop(Database::open(&memory_file(&root), DatabaseOptions::default()).unwrap());
}
