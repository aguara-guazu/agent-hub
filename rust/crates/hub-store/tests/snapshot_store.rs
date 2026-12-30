//! Creation and retention of backups over a synthetic profile.

#![allow(clippy::unwrap_used, clippy::panic, unsafe_code)]

use hub_store::snapshot::*;
use hub_store::{Database, DatabaseOptions};
use rusqlite::Connection;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn profile() -> (Scratch, PathBuf) {
    let root = std::env::temp_dir().join(format!("hub-profile-{}", uuid::Uuid::new_v4()));
    let memory = root.join("memory");
    fs::create_dir_all(memory.join("originals")).unwrap();
    fs::write(memory.join("originals/note.txt"), "synthetic\n".repeat(100)).unwrap();
    let database = Database::open(&memory.join("memory-v1.sqlite"), DatabaseOptions::default());
    drop(database.unwrap());
    let hub = Connection::open(root.join("hub.db")).unwrap();
    hub.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE api_tokens(id TEXT PRIMARY KEY, token_hash TEXT, revoked_at TEXT,
           last_used_at TEXT);
         CREATE TABLE chat_sessions(id TEXT PRIMARY KEY, key_hash TEXT, state TEXT,
           closed_at TEXT, process_id INTEGER, capability TEXT);
         CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT);
         INSERT INTO api_tokens VALUES('t1','synthetic-hash',NULL,'2026-01-01');
         INSERT INTO chat_sessions VALUES('s1','synthetic-hash','online',NULL,42,'push');
         INSERT INTO settings VALUES('update_admission','{}'),('kept','{}');",
    )
    .unwrap();
    let root = fs::canonicalize(root).unwrap();
    (Scratch(root.clone()), root)
}

fn store(root: &Path) -> SnapshotStore {
    let options = SnapshotOptions {
        hub_database: Some(root.join("hub.db")),
        cut_timeout: Some(Duration::from_millis(800)),
        ..SnapshotOptions::default()
    };
    SnapshotStore::new(&root.join("memory"), &root.join("vault"), options)
}

fn create(store: &SnapshotStore, reason: Option<&str>) -> Receipt {
    let options = CreateOptions {
        reason,
        ..CreateOptions::default()
    };
    store.create(options).unwrap()
}

/// The only test of this binary: it sets the signing key in the environment before any thread.
#[test]
fn creation_sanitizing_retention_and_confirmation() {
    // SAFETY: no other thread of this process exists yet.
    unsafe {
        std::env::set_var(
            "AGENTHUB_BACKUP_AUTH_KEY",
            "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc",
        );
    }
    let (_scratch, root) = profile();
    let store = store(&root);
    let first = create(&store, None);
    assert!(first.retention.errors.is_empty(), "{:?}", first.retention);
    let manifest = store.verify_good(&first.path).unwrap();
    let names: Vec<&str> = manifest.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "databases/memory.sqlite",
            "databases/hub.db",
            "originals/note.txt"
        ]
    );
    assert_eq!(manifest.databases.len(), 2);
    let extracted = root.join("extracted");
    let mut archive = File::open(&first.path).unwrap();
    let copy = stage_entry(&mut archive, &manifest, &manifest.entries[1], &extracted).unwrap();
    let db = Connection::open(copy).unwrap();
    let text = |sql: &str| {
        db.query_row(sql, [], |row| row.get::<_, String>(0))
            .unwrap()
    };
    assert_eq!(text("SELECT token_hash FROM api_tokens"), "restored-t1");
    assert_eq!(
        text("SELECT key_hash||' '||state||' '||capability FROM chat_sessions"),
        "restored-s1 offline next_turn"
    );
    assert_eq!(text("SELECT group_concat(key) FROM settings"), "kept");
    let live = Connection::open(root.join("hub.db")).unwrap();
    let kept: String = live
        .query_row("SELECT token_hash FROM api_tokens", [], |row| row.get(0))
        .unwrap();
    assert_eq!(kept, "synthetic-hash");

    // A writer that holds its transaction past the cut.
    live.execute_batch("BEGIN IMMEDIATE").unwrap();
    let error = store.create(CreateOptions::default()).unwrap_err();
    assert_eq!(error.to_string(), "snapshot_cut_timeout");
    live.execute_batch("ROLLBACK").unwrap();

    #[cfg(unix)]
    {
        let link = root.join("memory/originals/link");
        std::os::unix::fs::symlink(root.join("hub.db"), &link).unwrap();
        let error = store.create(CreateOptions::default()).unwrap_err();
        // The space estimate meets the link before the cut does, as in 1.0.1.
        assert_eq!(error.status(), 409);
        fs::remove_file(link).unwrap();
    }
    // A hard link to a database or lock of the profile is refused without opening it.
    #[cfg(unix)]
    {
        let link = root.join("memory/originals/link");
        for held in ["hub.db-shm", "hub.db-wal"] {
            fs::hard_link(root.join(held), &link).unwrap();
            let error = store.create(CreateOptions::default()).unwrap_err();
            assert_eq!(error.to_string(), "snapshot_profile_file_in_tree");
            fs::remove_file(&link).unwrap();
        }
    }
    let failed = store.journals().unwrap();
    // The hard links refused above exist only on Unix.
    let refused = if cfg!(unix) { 3 } else { 1 };
    assert_eq!(
        failed.iter().filter(|j| j.state == "failed").count(),
        refused
    );
    let backups = root.join("memory/backups");
    let leftovers: Vec<String> = fs::read_dir(&backups)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".tmp-") || name.starts_with(".verify-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Retention keeps the three newest verified backups.
    for _ in 0..3 {
        create(&store, None);
    }
    let listed = store.list().unwrap();
    assert_eq!(listed.len(), 3);
    assert!(listed.iter().all(|item| item.verified && item.header_valid));
    assert!(!first.path.exists());

    // Update backups stay until one of them is confirmed.
    let older = create(&store, Some("update"));
    let newer = create(&store, Some("update"));
    for _ in 0..3 {
        create(&store, None);
    }
    assert!(older.path.exists() && newer.path.exists());
    assert_eq!(
        store.confirm_update(&first.id).unwrap_err().to_string(),
        "update_backup_unknown"
    );
    store.confirm_update(&newer.id).unwrap();
    store.rotate().unwrap();
    assert!(!older.path.exists() && newer.path.exists());

    // A backup that stops verifying is kept and reported.
    let damaged = store.list().unwrap().pop().unwrap();
    let mut bytes = fs::read(&damaged.path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&damaged.path, bytes).unwrap();
    create(&store, None);
    assert!(damaged.path.exists());

    prepare_with_a_database_in_use(&store, &root);
}

/// A restore staged while another thread queries the memory database of this process.
fn prepare_with_a_database_in_use(store: &SnapshotStore, root: &Path) {
    let chosen = create(store, None);
    let outside = root.join("chosen.ahb");
    fs::copy(&chosen.path, &outside).unwrap();
    let database = Arc::new(
        Database::open(
            &root.join("memory/memory-v1.sqlite"),
            DatabaseOptions::default(),
        )
        .unwrap(),
    );
    let reader = {
        let database = database.clone();
        thread::spawn(move || {
            loop {
                if let Err(error) = database.query("SELECT 1", Vec::new()).wait()
                    && error.to_string() == "restart_required"
                {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let expecting = |id: &str| {
        let options = PrepareOptions {
            expected_id: Some(id),
            ..PrepareOptions::default()
        };
        store.prepare_restore(&outside, options)
    };
    let refused = expecting("00000000-0000-4000-8000-000000000000").unwrap_err();
    assert_eq!(refused.to_string(), "snapshot_identity_changed");
    let backups = root.join("memory/backups");
    let copies = || {
        fs::read_dir(&backups)
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with(".restore-")
            })
            .count()
    };
    assert_eq!(copies(), 0);
    let error = store
        .prepare_restore(
            &root.join("memory/memory-v1.sqlite"),
            PrepareOptions::default(),
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "snapshot_format_invalid");

    let prepared = expecting(&chosen.id).unwrap();
    reader.join().unwrap();
    assert!(prepared.staging.join("databases/memory.sqlite").is_file());
    assert_eq!(
        fs::read(prepared.staging.join("originals/note.txt")).unwrap(),
        fs::read(root.join("memory/originals/note.txt")).unwrap()
    );
    let journal = fs::read_to_string(store.journal_path(&prepared.generation)).unwrap();
    assert!(journal.contains(r#""state":"restore_prepared""#));
    assert_eq!(
        store
            .create(CreateOptions::default())
            .unwrap_err()
            .to_string(),
        // The shared lock refuses first: admission stays closed until the restart.
        "restart_required"
    );
    assert_eq!(
        expecting(&chosen.id).unwrap_err().to_string(),
        "snapshot_restore_pending"
    );
}
