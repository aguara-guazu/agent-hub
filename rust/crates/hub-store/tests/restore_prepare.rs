//! A preparation that fails before publishing reports its own error and leaves nothing to
//! apply, whether or not the journal of the capture is still there.

#![allow(clippy::unwrap_used, clippy::panic)]
#![cfg(unix)]

use hub_store::snapshot::*;
use hub_store::{Database, DatabaseOptions};
use std::fs;
use std::path::Path;

const KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";

#[derive(Clone, Copy, Debug)]
enum Fault {
    /// Writes past a file size limit fail, as they do on a full volume.
    Write,
    /// The archive changes after it was authenticated.
    Integrity,
    /// A sparse file makes the profile larger than the volume.
    Space,
}

#[allow(unsafe_code)]
fn file_size_limit(bytes: Option<libc::rlim_t>) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` outlives both calls; ignoring SIGXFSZ turns the fault into `EFBIG`.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &raw mut limit), 0);
        limit.rlim_cur = bytes.unwrap_or(limit.rlim_max);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &raw const limit), 0);
    }
}

fn break_now(fault: Fault, root: &Path, archive: &Path) {
    match fault {
        Fault::Write => file_size_limit(Some(512)),
        Fault::Integrity => {
            let mut bytes = fs::read(archive).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 0xff;
            fs::write(archive, bytes).unwrap();
        }
        Fault::Space => {
            let file = fs::File::create(root.join("memory/originals/huge")).unwrap();
            file.set_len(1 << 43).unwrap();
        }
    }
}

#[test]
fn a_failed_preparation_reports_its_error() {
    // SAFETY: the only test of this binary, set before any thread starts.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("AGENTHUB_BACKUP_AUTH_KEY", KEY);
    }
    for fault in [Fault::Write, Fault::Integrity, Fault::Space] {
        for keep_journal in [true, false] {
            let context = format!("{fault:?}, journal kept: {keep_journal}");
            let base = std::env::temp_dir().join(format!("hub-prepare-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(base.join("memory/originals")).unwrap();
            let root = fs::canonicalize(base).unwrap();
            fs::write(root.join("memory/originals/kept.txt"), "kept".repeat(1024)).unwrap();
            let database = root.join("memory/memory-v1.sqlite");
            Database::open(&database, DatabaseOptions::default())
                .unwrap()
                .close();
            let store = SnapshotStore::new(
                &root.join("memory"),
                &root.join("vault"),
                SnapshotOptions {
                    hub_database: Some(root.join("hub.db")),
                    ..SnapshotOptions::default()
                },
            );
            let receipt = store.create(CreateOptions::default()).unwrap();
            let backups = root.join("memory/backups");
            let generation = read_journals(&root.join("memory"))
                .unwrap()
                .remove(0)
                .generation;
            if !keep_journal {
                fs::remove_file(journal_file(&root.join("memory"), &generation)).unwrap();
            }
            let options = PrepareOptions {
                precondition: Some(Box::new(|| {
                    break_now(fault, &root, &receipt.path);
                    Ok(())
                })),
                ..PrepareOptions::default()
            };
            let outcome = store.prepare_restore(&receipt.path, options);
            file_size_limit(None);
            let error = outcome.unwrap_err().to_string();
            assert_ne!(error, "restart_required", "{context}");
            if matches!(fault, Fault::Space) {
                assert_eq!(error, "snapshot_insufficient_space", "{context}");
            }
            assert!(
                !backups.join(format!(".restore-{generation}")).exists(),
                "{context}: {error}"
            );
            let done = store.recover_at_startup().unwrap();
            assert_eq!(done.action, RecoveryAction::None, "{context}: {error}");
            fs::remove_dir_all(&root).unwrap();
        }
    }
    final_prepared_without_its_images_stays_pending();
}

/// A `final_prepared` journal without hashes or staging is a recovery still pending.
fn final_prepared_without_its_images_stays_pending() {
    let base = std::env::temp_dir().join(format!("hub-final-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(base.join("memory")).unwrap();
    let root = fs::canonicalize(base).unwrap();
    let directory = root.join("memory");
    Database::open(
        &directory.join("memory-v1.sqlite"),
        DatabaseOptions::default(),
    )
    .unwrap()
    .close();
    let store = SnapshotStore::new(
        &directory,
        &root.join("vault"),
        SnapshotOptions {
            hub_database: Some(root.join("hub.db")),
            ..SnapshotOptions::default()
        },
    );
    let receipt = store.create(CreateOptions::default()).unwrap();
    store
        .prepare_restore(&receipt.path, PrepareOptions::default())
        .unwrap();
    let journal = read_journals(&directory).unwrap().remove(0);
    let text = fs::read_to_string(&journal.path).unwrap();
    let advanced = text.replace(
        r#""state":"restore_prepared""#,
        r#""state":"final_prepared""#,
    );
    assert_ne!(advanced, text);
    fs::write(&journal.path, advanced).unwrap();
    let error = store.recover_at_startup().unwrap_err().to_string();
    assert_eq!(error, "snapshot_recovery_pending:snapshot_restore_pending");
    fs::remove_dir_all(&root).unwrap();
}
