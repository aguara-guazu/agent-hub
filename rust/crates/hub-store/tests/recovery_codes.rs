//! `message` and `code` of the errors of the recovery at start, next to those of 1.0.1.
//!
//! The 1.0.1 side runs only when `HUB_REF_RUNNER` names a program that runs JavaScript with its
//! build (`REPO` set).

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)]

use hub_store::snapshot::*;
use hub_store::{Database, DatabaseOptions};
use rusqlite::Connection;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";

const REFERENCE: &str = r#"
import { join } from "node:path"
const root = process.argv[2]
const m = p => import(`${process.env.REPO}/packages/memory/dist/${p}`)
const snapshot = await m("snapshot.js")
const { Vault } = await m("config.js")
try {
  const out = snapshot.recoverSnapshotsAtStartup(join(root, "memory"), new Vault(join(root, "vault")), { hubDatabase: join(root, "hub.db") })
  console.log(`OUTCOME ok ${out.action}`)
} catch (error) { console.log(`OUTCOME ${error.code ?? "-"} ${error.message}`) }
process.exit(0)
"#;

struct Profile(PathBuf);

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+rwX"])
            .arg(&self.0)
            .status();
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn store(root: &Path) -> SnapshotStore {
    SnapshotStore::new(
        &root.join("memory"),
        &root.join("vault"),
        SnapshotOptions {
            hub_database: Some(root.join("hub.db")),
            ..SnapshotOptions::default()
        },
    )
}

/// A profile with a restore prepared and not applied.
fn prepared() -> (Profile, String) {
    let base = std::env::temp_dir().join(format!("hub-codes-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(base.join("memory/originals")).unwrap();
    let root = fs::canonicalize(base).unwrap();
    fs::write(root.join("memory/originals/kept.txt"), "kept").unwrap();
    Database::open(
        &root.join("memory/memory-v1.sqlite"),
        DatabaseOptions::default(),
    )
    .unwrap()
    .close();
    for name in ["hub.db", "memory/decisions.sqlite"] {
        Connection::open(root.join(name))
            .unwrap()
            .execute_batch("CREATE TABLE kv(k TEXT); INSERT INTO kv VALUES('one')")
            .unwrap();
    }
    let store = store(&root);
    let receipt = store.create(CreateOptions::default()).unwrap();
    store
        .prepare_restore(&receipt.path, PrepareOptions::default())
        .unwrap();
    (Profile(root), receipt.id)
}

fn journal(root: &Path) -> PathBuf {
    let journals = read_journals(&root.join("memory")).unwrap();
    journals
        .into_iter()
        .find(|j| j.state == "restore_prepared")
        .unwrap()
        .path
}

fn indeterminate(root: &Path, reason: &str) {
    let path = journal(root);
    let text = fs::read_to_string(&path).unwrap();
    let state = format!("\"state\":\"indeterminate\",\"error\":\"{reason}\"");
    let next = text.replace("\"state\":\"restore_prepared\"", &state);
    assert_ne!(text, next);
    fs::write(path, next).unwrap();
}

#[cfg(unix)]
fn unreadable_staged(root: &Path) {
    let backups = root.join("memory/backups");
    let staging = fs::read_dir(&backups)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(".restore-") && path.is_dir()
        })
        .unwrap();
    let file = staging.join("databases/hub.db");
    fs::set_permissions(file, fs::Permissions::from_mode(0o000)).unwrap();
}

fn damaged_staged(root: &Path) {
    let backups = root.join("memory/backups");
    for entry in fs::read_dir(backups).unwrap() {
        let file = entry.unwrap().path().join("databases/hub.db");
        if file.exists() {
            fs::write(file, "damaged").unwrap();
        }
    }
}

fn ours(root: &Path) -> String {
    match store(root).recover_at_startup() {
        Ok(recovery) => format!("ok {:?}", recovery.action).to_lowercase(),
        Err(error) => format!("{} {error}", error.code().unwrap_or_else(|| "-".into())),
    }
}

fn theirs(runner: &Path, root: &Path) -> String {
    let script = root.join("reference.mjs");
    fs::write(&script, REFERENCE).unwrap();
    let output = Command::new(runner)
        .arg(&script)
        .arg(root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().find_map(|l| l.strip_prefix("OUTCOME "));
    line.unwrap_or_else(|| panic!("{}", String::from_utf8_lossy(&output.stderr)))
        .to_owned()
}

/// The code and the message up to the text of a system error, which each runtime words.
fn comparable(outcome: &str) -> &str {
    let end = outcome
        .find("EACCES:")
        .or_else(|| outcome.find("Permission"));
    outcome.get(..end.unwrap_or(outcome.len())).unwrap()
}

#[test]
fn recovery_errors_carry_the_code_of_1_0_1() {
    // SAFETY: the only test of this binary; no other thread of this process exists yet.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("AGENTHUB_BACKUP_AUTH_KEY", KEY);
    };
    let runner = std::env::var_os("HUB_REF_RUNNER").map(PathBuf::from);
    type Case = (&'static str, fn(&Path), &'static str);
    let cases: Vec<Case> = vec![
        (
            "indeterminate",
            |root| indeterminate(root, "restore_saved_missing:hub.db"),
            "restore_saved_missing ",
        ),
        (
            "indeterminate without reason",
            |root| indeterminate(root, ""),
            "snapshot_restore_indeterminate ",
        ),
        #[cfg(unix)]
        ("unreadable staged file", unreadable_staged, "EACCES "),
        ("damaged staged file", damaged_staged, "- "),
    ];
    for (name, damage, code) in cases {
        let (profile, _) = prepared();
        damage(&profile.0);
        let found = ours(&profile.0);
        eprintln!("{name}: {found}");
        assert!(found.starts_with(code), "{name}: {found}");
        if let Some(runner) = &runner {
            let (profile, _) = prepared();
            damage(&profile.0);
            let other = theirs(runner, &profile.0);
            eprintln!("{name} (1.0.1): {other}");
            assert_eq!(comparable(&found), comparable(&other), "{name}");
        }
    }
}
