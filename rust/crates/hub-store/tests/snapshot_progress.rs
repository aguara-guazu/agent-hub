//! Progress callbacks and log events of the backups, next to those of 1.0.1.
//!
//! The 1.0.1 side runs only when `HUB_REF_RUNNER` names a program that runs JavaScript with its
//! build (`REPO` set).

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)]
#![cfg(unix)]

use hub_js::JsValue;
use hub_store::snapshot::*;
use hub_store::{Database, DatabaseOptions, set_event_sink};
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";

const REFERENCE: &str = r#"
import { join } from "node:path"
import { readFileSync, writeFileSync } from "node:fs"
const root = process.argv[2]
process.env.AGENTHUB_LOG_DIR = join(root, "logs")
const m = p => import(`${process.env.REPO}/packages/memory/dist/${p}`)
const snapshot = await m("snapshot.js")
const { Vault } = await m("config.js")
const directory = join(root, "memory")
const seen = []
const note = (name, value = 0) => seen.push(`${name} ${value}`)
const observed = {
  onVerifyArchive: () => note("VerifyArchive"),
  onInspectCopy: () => note("InspectCopy"),
  onBackupCopy: bytes => note("BackupCopy", bytes),
  onArchiveProgress: bytes => note("ArchiveProgress", bytes),
  onSpaceEntry: () => note("SpaceEntry"),
  onSourceCheck: bytes => note("SourceCheck", bytes),
  onTransfer: (operation, bytes) => note(operation, bytes),
}
const store = new snapshot.SnapshotStore(directory, join(root, "vault"), { hubDatabase: join(root, "hub.db"), ...observed })
const step = name => seen.push(`step ${name}`)
store.options.upgrade = { source: "origin", attempt: "22222222-2222-4222-8222-222222222222" }
step("create")
const { id } = await store.create({ reason: "upgrade-v1" })
step("reusable")
await store.reusableUpgrade(join(directory, ".work"), async () => "origin")
step("restore")
await store.prepareRestore(join(directory, "backups", id + ".ahb"))
writeFileSync(join(root, "hub.db-wal"), "stray")
snapshot.recoverSnapshotsAtStartup(directory, new Vault(join(root, "vault")), { hubDatabase: join(root, "hub.db") })
for (const line of readFileSync(join(root, "logs", "hub.log"), "utf8").split("\n").filter(Boolean)) {
  const { ts, component, event, ...fields } = JSON.parse(line)
  seen.push(`event ${component} ${event} ${Object.keys(fields).sort().join(",")}`)
}
console.log(seen.map(line => `SEEN ${line}`).join("\n"))
process.exit(0)
"#;

type Seen = Arc<Mutex<Vec<String>>>;

fn note(seen: &Seen, line: String) {
    seen.lock().unwrap().push(line);
}

static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn event(_: &Path, component: &str, name: &str, fields: &[(&str, JsValue)]) {
    let mut keys: Vec<&str> = fields.iter().map(|(key, _)| *key).collect();
    keys.sort_unstable();
    EVENTS
        .lock()
        .unwrap()
        .push(format!("event {component} {name} {}", keys.join(",")));
}

struct Profile(PathBuf);

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn profile() -> Profile {
    let base = std::env::temp_dir().join(format!("hub-progress-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(base.join("memory/originals/folder")).unwrap();
    fs::create_dir_all(base.join("memory/.work")).unwrap();
    let root = fs::canonicalize(base).unwrap();
    fs::write(root.join("memory/originals/kept.txt"), "kept").unwrap();
    fs::write(root.join("memory/originals/folder/other.txt"), "other").unwrap();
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
    Profile(root)
}

fn rust(root: &Path) -> Vec<String> {
    let seen: Seen = Seen::default();
    let observed = seen.clone();
    let progress = Progress::new(move |event| {
        let (name, value) = match event {
            SnapshotProgress::VerifyArchive => ("VerifyArchive", 0),
            SnapshotProgress::InspectCopy(_) => ("InspectCopy", 0),
            SnapshotProgress::BackupCopy(bytes) => ("BackupCopy", bytes),
            SnapshotProgress::ArchiveProgress(bytes) => ("ArchiveProgress", bytes),
            SnapshotProgress::SpaceEntry => ("SpaceEntry", 0),
            SnapshotProgress::SourceCheck(bytes) => ("SourceCheck", bytes),
            SnapshotProgress::Transfer(Transfer::Write, bytes) => ("write", bytes),
            SnapshotProgress::Transfer(Transfer::Verify, bytes) => ("verify", bytes),
            SnapshotProgress::Transfer(Transfer::Extract, bytes) => ("extract", bytes),
        };
        note(&observed, format!("{name} {value}"));
    });
    let directory = root.join("memory");
    let mut store = SnapshotStore::new(
        &directory,
        &root.join("vault"),
        SnapshotOptions {
            hub_database: Some(root.join("hub.db")),
            progress,
            ..SnapshotOptions::default()
        },
    );
    store.set_upgrade(Some(UpgradeOrigin {
        source: "origin".into(),
        attempt: "22222222-2222-4222-8222-222222222222".into(),
        parent: None,
    }));
    note(&seen, "step create".into());
    let options = CreateOptions {
        reason: Some("upgrade-v1"),
        ..CreateOptions::default()
    };
    let id = store.create(options).unwrap().id;
    note(&seen, "step reusable".into());
    let work = directory.join(".work");
    store
        .reusable_upgrade(&work, || Ok("origin".into()), None, None)
        .unwrap();
    note(&seen, "step restore".into());
    let path = directory.join(format!("backups/{id}.ahb"));
    store
        .prepare_restore(&path, PrepareOptions::default())
        .unwrap();
    fs::write(root.join("hub.db-wal"), "stray").unwrap();
    store.recover_at_startup().unwrap();
    let mut lines = seen.lock().unwrap().clone();
    lines.extend(EVENTS.lock().unwrap().clone());
    lines
}

fn reference(runner: &Path, root: &Path) -> Vec<String> {
    let script = root.join("reference.mjs");
    fs::write(&script, REFERENCE).unwrap();
    let output = Command::new(runner)
        .arg(&script)
        .arg(root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<String> = text
        .lines()
        .filter_map(|line| line.strip_prefix("SEEN ").map(str::to_owned))
        .collect();
    assert!(
        !lines.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    lines
}

/// Callback names in order, a run of the same name counted once.
fn order(lines: &[String]) -> Vec<String> {
    let mut names: Vec<String> = lines
        .iter()
        .map(|line| {
            if line.starts_with("step ") || line.starts_with("event ") {
                line.clone()
            } else {
                line.split(' ').next().unwrap().to_owned()
            }
        })
        .collect();
    names.dedup();
    names
}

/// The values of one callback within each step.
fn values(lines: &[String], name: &str) -> Vec<Vec<u64>> {
    let mut steps: Vec<Vec<u64>> = Vec::new();
    for line in lines {
        if line.starts_with("step ") {
            steps.push(Vec::new());
        } else if let Some(value) = line.strip_prefix(&format!("{name} ")) {
            steps.last_mut().unwrap().push(value.parse().unwrap());
        }
    }
    steps
}

#[test]
fn progress_and_events_match_1_0_1() {
    // SAFETY: the only test of this binary; no other thread of this process exists yet.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("AGENTHUB_BACKUP_AUTH_KEY", KEY);
    };
    set_event_sink(event);
    let ours = rust(&profile().0);
    for name in [
        "VerifyArchive",
        "InspectCopy",
        "BackupCopy",
        "ArchiveProgress",
        "SpaceEntry",
        "SourceCheck",
        "write",
        "verify",
        "extract",
    ] {
        assert!(
            ours.iter()
                .any(|line| line.starts_with(&format!("{name} "))),
            "{name} missing"
        );
    }
    assert!(
        ours.iter()
            .any(|line| line.starts_with("event backup restore_sidecar_quarantined ")),
        "{ours:#?}"
    );
    let Some(runner) = std::env::var_os("HUB_REF_RUNNER").map(PathBuf::from) else {
        return;
    };
    let other = profile();
    let theirs = reference(&runner, &other.0);
    assert_eq!(order(&ours), order(&theirs));
    for name in ["SpaceEntry", "VerifyArchive", "InspectCopy"] {
        let counts =
            |lines: &[String]| -> Vec<usize> { values(lines, name).iter().map(Vec::len).collect() };
        assert_eq!(counts(&ours), counts(&theirs), "{name}");
    }
    for name in ["ArchiveProgress", "extract", "BackupCopy", "SourceCheck"] {
        let last = |lines: &[String]| -> Vec<Option<u64>> {
            values(lines, name)
                .iter()
                .map(|step| step.iter().max().copied())
                .collect()
        };
        eprintln!("{name}: ours {:?}, theirs {:?}", last(&ours), last(&theirs));
        assert_eq!(last(&ours), last(&theirs), "{name}");
    }
}
