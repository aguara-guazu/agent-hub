//! Backups of the version upgrade, made and handled by this crate and by 1.0.1.
//!
//! The steps of 1.0.1 run only when `HUB_REF_RUNNER` names a program that runs JavaScript with its
//! build (`REPO` set). The kills in the middle of a backup need the `crash-points` feature.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::print_stdout
)]

use hub_store::snapshot::*;
use hub_store::{Database, DatabaseOptions};
use rusqlite::Connection;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
const ATTEMPT: &str = "22222222-2222-4222-8222-222222222222";

const REFERENCE: &str = r#"
import fs from "node:fs"
import { syncBuiltinESMExports } from "node:module"
import { join } from "node:path"
let steps = 0
const at = Number(process.env.HUB_CRASH_AT ?? 0)
const step = () => { if (++steps === at) process.kill(process.pid, "SIGKILL") }
for (const [object, name] of [[fs, "renameSync"], [fs.promises, "rename"]]) {
  const original = object[name]
  object[name] = (...args) => {
    step()
    const result = original(...args)
    if (result?.then) return result.then(value => { step(); return value })
    step()
    return result
  }
}
syncBuiltinESMExports()
const m = p => import(`${process.env.REPO}/packages/memory/dist/${p}`)
const snapshot = await m("snapshot.js")
const [operation, root, ...args] = process.argv.slice(2)
const directory = join(root, "memory")
const work = join(directory, ".upgrade-22222222-2222-4222-8222-222222222222")
const store = new snapshot.SnapshotStore(directory, join(root, "vault"), { hubDatabase: join(root, "hub.db") })
try {
  let out
  if (operation === "create") {
    const [parent] = args
    if (parent) store.targets.memoryDb = join(work, "memory-v1.sqlite")
    store.options.upgrade = { source: "origin", attempt: "22222222-2222-4222-8222-222222222222", ...(parent ? { parent } : {}) }
    out = (await store.create({ reason: "upgrade-v1" })).id
  } else if (operation === "reusable") {
    out = (await store.reusableUpgrade(work, async () => "origin"))?.id ?? "none"
  } else if (operation === "names") {
    out = await snapshot.withUpgradeBackups(directory, new Set(), names => names.sort().join(","))
  } else if (operation === "replace") {
    out = await snapshot.withReplacementBackup(directory, work, args[0], async (publish, provisional) => {
      publish()
      return provisional ? [provisional.id, provisional.generation, provisional.identity].join(" ") : "published"
    })
  } else if (operation === "restore") {
    await store.prepareRestore(join(directory, "backups", args[0] + ".ahb"))
    const { Vault } = await m("config.js")
    out = snapshot.recoverSnapshotsAtStartup(directory, new Vault(join(root, "vault")), { hubDatabase: join(root, "hub.db") }).action
  } else if (operation === "recover") {
    const { Vault } = await m("config.js")
    out = snapshot.recoverSnapshotsAtStartup(directory, new Vault(join(root, "vault")), { hubDatabase: join(root, "hub.db") }).action
  } else if (operation === "discard") {
    const [id, generation, identity, parent] = args
    await snapshot.discardProvisionalBackup(directory, { id, generation, identity }, parent)
    out = "discarded"
  }
  console.log(`OUTCOME ${out}`)
} catch (error) { console.log(`OUTCOME error ${error.message}`) }
process.exit(0)
"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hub {
    Rust,
    Reference,
}

struct Profile {
    root: PathBuf,
    runner: Option<PathBuf>,
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sql(file: &Path, batch: &str) {
    Connection::open(file)
        .unwrap()
        .execute_batch(batch)
        .unwrap();
}

fn memory(file: &Path) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    Database::open(file, DatabaseOptions::default())
        .unwrap()
        .close();
}

impl Profile {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!("hub-upgrade-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(base.join("memory/originals")).unwrap();
        let root = fs::canonicalize(base).unwrap();
        fs::write(root.join("memory/originals/kept.txt"), "kept").unwrap();
        memory(&root.join("memory/memory-v1.sqlite"));
        memory(&root.join(format!("memory/.upgrade-{ATTEMPT}/memory-v1.sqlite")));
        for name in ["hub.db", "memory/decisions.sqlite"] {
            sql(
                &root.join(name),
                "CREATE TABLE kv(k TEXT); INSERT INTO kv VALUES('one')",
            );
        }
        let runner = std::env::var_os("HUB_REF_RUNNER").map(PathBuf::from);
        if runner.is_some() {
            fs::write(root.join("reference.mjs"), REFERENCE).unwrap();
        }
        Self { root, runner }
    }

    fn hubs(&self) -> Vec<Hub> {
        let mut hubs = vec![Hub::Rust];
        hubs.extend(self.runner.as_ref().map(|_| Hub::Reference));
        hubs
    }

    fn directory(&self) -> PathBuf {
        self.root.join("memory")
    }

    fn work(&self) -> PathBuf {
        self.directory().join(format!(".upgrade-{ATTEMPT}"))
    }

    fn store(&self) -> SnapshotStore {
        SnapshotStore::new(
            &self.directory(),
            &self.root.join("vault"),
            SnapshotOptions {
                hub_database: Some(self.root.join("hub.db")),
                ..SnapshotOptions::default()
            },
        )
    }

    /// A step in another process of this crate.
    fn spawned(&self, operation: &str, argument: &str) -> String {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_process", "--nocapture"])
            .env("HUB_CHILD", format!("{operation} {argument}"))
            .env("HUB_CHILD_ROOT", &self.root)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let line = text.lines().find_map(|l| l.strip_prefix("OUTCOME "));
        line.unwrap_or_else(|| panic!("{}", String::from_utf8_lossy(&output.stderr)))
            .to_owned()
    }

    fn run(&self, hub: Hub, operation: &str, args: &[&str]) -> String {
        if hub == Hub::Reference {
            let output = Command::new(self.runner.as_ref().unwrap())
                .arg(self.root.join("reference.mjs"))
                .arg(operation)
                .arg(&self.root)
                .args(args)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            let line = text.lines().find_map(|l| l.strip_prefix("OUTCOME "));
            return line
                .unwrap_or_else(|| panic!("{}", String::from_utf8_lossy(&output.stderr)))
                .to_owned();
        }
        self.rust(operation, args)
            .unwrap_or_else(|error| format!("error {error}"))
    }

    fn rust(&self, operation: &str, args: &[&str]) -> hub_store::Result<String> {
        let directory = self.directory();
        Ok(match operation {
            "create" => {
                let mut store = self.store();
                let parent = args
                    .first()
                    .filter(|p| !p.is_empty())
                    .map(|p| (*p).to_owned());
                if parent.is_some() {
                    store.set_memory_database(self.work().join("memory-v1.sqlite"));
                }
                store.set_upgrade(Some(UpgradeOrigin {
                    source: "origin".into(),
                    attempt: ATTEMPT.into(),
                    parent,
                }));
                let options = CreateOptions {
                    reason: Some("upgrade-v1"),
                    ..CreateOptions::default()
                };
                store.create(options)?.id
            }
            "reusable" => self
                .store()
                .reusable_upgrade(&self.work(), || Ok("origin".into()), None, None)?
                .map_or_else(|| "none".into(), |manifest| manifest.id),
            "names" => with_upgrade_backups(&directory, &HashSet::new(), |mut names| {
                names.sort();
                Ok(names.join(","))
            })?,
            "replace" => with_replacement_backup(&directory, &self.work(), args[0], |backup| {
                backup.publish()?;
                Ok(backup.provisional.as_ref().map_or_else(
                    || "published".into(),
                    |p| format!("{} {} {}", p.id, p.generation, p.identity),
                ))
            })?,
            "restore" => {
                let store = self.store();
                let path = directory.join(format!("backups/{}.ahb", args[0]));
                store.prepare_restore(&path, PrepareOptions::default())?;
                format!("{:?}", store.recover_at_startup()?.action).to_lowercase()
            }
            "recover" => format!("{:?}", self.store().recover_at_startup()?.action).to_lowercase(),
            "discard" => {
                let backup = ProvisionalBackup {
                    id: args[0].into(),
                    generation: args[1].into(),
                    identity: args[2].into(),
                };
                discard_provisional_backup(&directory, &backup, args[3])?;
                "discarded".into()
            }
            _ => panic!("unknown operation {operation}"),
        })
    }
}

#[test]
fn child_process() {
    let Ok(step) = std::env::var("HUB_CHILD") else {
        return;
    };
    let (operation, argument) = step.split_once(' ').unwrap();
    let profile = std::mem::ManuallyDrop::new(Profile {
        root: std::env::var_os("HUB_CHILD_ROOT").unwrap().into(),
        runner: None,
    });
    let outcome = profile.run(Hub::Rust, operation, &[argument]);
    println!("\nOUTCOME {outcome}");
}

fn set_key() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: every test waits here before it touches the environment or starts a process.
    #[allow(unsafe_code)]
    ONCE.call_once(|| unsafe { std::env::set_var("AGENTHUB_BACKUP_AUTH_KEY", KEY) });
}

#[test]
fn an_earlier_backup_is_reused_only_while_the_data_match() {
    set_key();
    let hubs = Profile::new().hubs();
    for creator in hubs {
        let profile = Profile::new();
        let id = profile.run(creator, "create", &[]);
        assert!(!id.starts_with("error"), "{creator:?}: {id}");
        for reader in profile.hubs() {
            let found = profile.run(reader, "reusable", &[]);
            eprintln!(
                "created by {creator:?}, reusable by {reader:?}: {}",
                found == id
            );
            if reader == creator {
                assert_eq!(found, id, "{creator:?}");
            } else {
                assert!(found == id || found == "none", "{found}");
            }
        }
        let unchanged = |expected: &str, step: &str| {
            assert_eq!(
                profile.run(creator, "reusable", &[]),
                expected,
                "{creator:?} {step}"
            );
        };
        let original = profile.directory().join("originals/kept.txt");
        fs::write(&original, "edit").unwrap();
        unchanged("none", "edited original");
        fs::write(&original, "kept").unwrap();
        unchanged(&id, "original back");
        fs::write(profile.directory().join("originals/new.txt"), "new").unwrap();
        unchanged("none", "added original");
        fs::remove_file(profile.directory().join("originals/new.txt")).unwrap();
        sql(&profile.root.join("hub.db"), "UPDATE kv SET k='two'");
        unchanged("none", "changed database");
        let receipt = profile.store().create(CreateOptions::default()).unwrap();
        assert!(receipt.retention.removed.is_empty(), "{receipt:?}");
        for hub in profile.hubs() {
            let names = profile.run(hub, "names", &[]).replace('\\', "/");
            assert_eq!(names, format!("backups/{id}.ahb"));
        }
    }
}

#[test]
fn a_second_migration_publishes_and_discards_its_backup() {
    set_key();
    let profile = Profile::new();
    let parent = "33333333-3333-4333-8333-333333333333";
    for creator in profile.hubs() {
        for publisher in profile.hubs() {
            for discarder in profile.hubs() {
                let context = format!("{creator:?} {publisher:?} {discarder:?}");
                let id = profile.run(creator, "create", &[parent]);
                let held = profile.work().join(format!("backups/{id}.ahb"));
                let public = profile.directory().join(format!("backups/{id}.ahb"));
                assert!(held.exists() && !public.exists(), "{context}: {id}");
                let provisional = profile.run(publisher, "replace", &[&id]);
                assert!(
                    !held.exists() && public.exists(),
                    "{context}: {provisional}"
                );
                assert_eq!(profile.run(publisher, "replace", &[&id]), "published");
                let parts: Vec<&str> = provisional.split(' ').collect();
                let wrong = [parts[0], parts[1], "0/0/0/0/0", parent];
                assert_eq!(
                    profile.run(discarder, "discard", &wrong),
                    "error upgrade_backup_changed",
                    "{context}"
                );
                let other = [parts[0], parts[1], parts[2], ATTEMPT];
                assert_eq!(
                    profile.run(discarder, "discard", &other),
                    "error upgrade_backup_changed",
                    "{context}"
                );
                let right = [parts[0], parts[1], parts[2], parent];
                assert_eq!(
                    profile.run(discarder, "discard", &right),
                    "discarded",
                    "{context}"
                );
                assert!(!public.exists(), "{context}");
                // A receipt left by an interruption finishes without error.
                assert_eq!(profile.run(discarder, "discard", &right), "discarded");
            }
        }
    }
}

#[test]
fn the_backup_of_an_upgrade_restores_in_either_version() {
    set_key();
    let hubs = Profile::new().hubs();
    for creator in hubs.clone() {
        for restorer in hubs.clone() {
            let profile = Profile::new();
            let id = profile.run(creator, "create", &[]);
            sql(&profile.root.join("hub.db"), "UPDATE kv SET k='upgraded'");
            let original = profile.directory().join("originals/kept.txt");
            fs::write(&original, "upgraded").unwrap();
            let done = profile.run(restorer, "restore", &[&id]);
            assert_eq!(done, "restored", "{creator:?} {restorer:?}");
            let value: String = Connection::open(profile.root.join("hub.db"))
                .unwrap()
                .query_row("SELECT k FROM kv", [], |row| row.get(0))
                .unwrap();
            assert_eq!(value, "one", "{creator:?} {restorer:?}");
            assert_eq!(fs::read_to_string(original).unwrap(), "kept");
        }
    }
}

#[test]
fn concurrent_publications_move_the_backup_once() {
    set_key();
    let profile = Profile::new();
    let parent = "33333333-3333-4333-8333-333333333333";
    for _ in 0..3 {
        let id = profile.run(Hub::Rust, "create", &[parent]);
        let hubs: Vec<Hub> = profile.hubs().into_iter().cycle().take(8).collect();
        let results: Vec<String> = std::thread::scope(|scope| {
            let running: Vec<_> = hubs
                .iter()
                .map(|hub| {
                    scope.spawn(|| match hub {
                        Hub::Rust => profile.spawned("replace", &id),
                        Hub::Reference => profile.run(*hub, "replace", &[&id]),
                    })
                })
                .collect();
            running.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let moved = results.iter().filter(|r| r.starts_with(&id)).count();
        let found = results.iter().filter(|r| *r == "published").count();
        assert_eq!((moved, found), (1, 7), "{results:?}");
        assert!(
            profile
                .directory()
                .join(format!("backups/{id}.ahb"))
                .exists()
        );
    }
}

/// A backup killed at the given durable step; `false` once the step is past the last one.
#[cfg(all(unix, feature = "crash-points"))]
fn create_killed(profile: &Profile, hub: Hub, parent: Option<&str>, step: u64) -> bool {
    use std::os::unix::process::ExitStatusExt;
    let mut command = match hub {
        Hub::Rust => {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "child_process", "--nocapture"])
                .env(
                    "HUB_CHILD",
                    format!("create {}", parent.unwrap_or_default()),
                )
                .env("HUB_CHILD_ROOT", &profile.root)
                .env("HUB_CRASH_AT", step.to_string());
            command
        }
        Hub::Reference => {
            let script = profile.root.join("crash.mjs");
            let at = step.to_string();
            fs::write(
                &script,
                REFERENCE.replace("process.env.HUB_CRASH_AT ?? 0", &at),
            )
            .unwrap();
            let mut command = Command::new(profile.runner.as_ref().unwrap());
            command.arg(script).arg("create").arg(&profile.root);
            command.args(parent);
            command
        }
    };
    let output = command.output().unwrap();
    output.status.signal() == Some(9)
}

#[cfg(all(unix, feature = "crash-points"))]
fn assert_whole_backups(profile: &Profile, context: &str) {
    for listed in profile.store().list().unwrap() {
        assert!(listed.verified, "{context}: {:?}", listed.path);
    }
}

#[cfg(all(unix, feature = "crash-points"))]
fn assert_live_data(profile: &Profile, context: &str) {
    let value: String = Connection::open(profile.root.join("hub.db"))
        .unwrap()
        .query_row("SELECT k FROM kv", [], |row| row.get(0))
        .unwrap();
    let kept = fs::read_to_string(profile.directory().join("originals/kept.txt")).unwrap();
    assert_eq!(
        (value.as_str(), kept.as_str()),
        ("one", "kept"),
        "{context}"
    );
}

#[cfg(all(unix, feature = "crash-points"))]
#[test]
fn a_second_migration_survives_a_backup_killed_halfway() {
    set_key();
    let parent = "33333333-3333-4333-8333-333333333333";
    let hubs = Profile::new().hubs();
    for creator in hubs.clone() {
        for reader in hubs.clone() {
            let (mut kills, mut publishable, mut refused) = (0, 0, 0);
            for step in 1.. {
                let profile = Profile::new();
                if !create_killed(&profile, creator, Some(parent), step) {
                    break;
                }
                kills += 1;
                let context = format!("{creator:?} killed at {step}, {reader:?}");
                let journaled = read_journals(&profile.work()).unwrap();
                if let Some(journal) = journaled.first() {
                    let id = journal.backup_id.clone();
                    let done = profile.run(reader, "replace", &[&id]);
                    if done.starts_with(&id) {
                        publishable += 1;
                    } else {
                        assert_eq!(done, "error upgrade_backup_changed", "{context}");
                        refused += 1;
                    }
                }
                assert_whole_backups(&profile, &context);
                assert_live_data(&profile, &context);
                // The upgrade drops the work directory of a dead attempt and starts over.
                fs::remove_dir_all(profile.work()).unwrap();
                memory(&profile.work().join("memory-v1.sqlite"));
                let id = profile.run(reader, "create", &[parent]);
                assert!(!id.starts_with("error"), "{context}: {id}");
                let done = profile.run(reader, "replace", &[&id]);
                assert!(done.starts_with(&id), "{context}: {done}");
                assert_whole_backups(&profile, &context);
            }
            assert!(kills > 0);
            eprintln!(
                "second migration, {creator:?} killed, {reader:?}: {kills} kills, \
                 {publishable} published, {refused} refused"
            );
        }
    }
}

#[cfg(all(unix, feature = "crash-points"))]
#[test]
fn a_first_migration_survives_a_backup_killed_halfway() {
    set_key();
    let hubs = Profile::new().hubs();
    for creator in hubs.clone() {
        for reader in hubs.clone() {
            let (mut kills, mut reused) = (0, 0);
            for step in 1.. {
                let profile = Profile::new();
                if !create_killed(&profile, creator, None, step) {
                    break;
                }
                kills += 1;
                let context = format!("{creator:?} killed at {step}, {reader:?}");
                let recovered = profile.run(reader, "recover", &[]);
                assert!(!recovered.starts_with("error"), "{context}: {recovered}");
                let found = profile.run(reader, "reusable", &[]);
                assert!(!found.starts_with("error"), "{context}: {found}");
                reused += u32::from(found != "none");
            }
            assert!(kills > 0);
            eprintln!(
                "first migration, {creator:?} killed, {reader:?}: {kills} kills, {reused} reused"
            );
        }
    }
}

#[test]
fn round_trips_keep_one_backup_per_version_until_retirement() {
    set_key();
    let hubs = Profile::new().hubs();
    for changing in [false, true] {
        let profile = Profile::new();
        for trip in 0..3 {
            for hub in hubs.clone() {
                if changing {
                    let value = format!("UPDATE kv SET k='{trip} {hub:?}'");
                    sql(&profile.root.join("hub.db"), &value);
                }
                if profile.run(hub, "reusable", &[]) == "none" {
                    let id = profile.run(hub, "create", &[]);
                    assert!(!id.starts_with("error"), "{id}");
                }
            }
        }
        let receipt = profile.store().create(CreateOptions::default()).unwrap();
        assert!(receipt.retention.removed.is_empty(), "{receipt:?}");
        let listed = profile.run(Hub::Rust, "names", &[]);
        for hub in hubs.clone() {
            assert_eq!(profile.run(hub, "names", &[]), listed);
        }
        eprintln!(
            "3 round trips of {hubs:?}, data changing: {changing}: {} upgrade backups",
            listed.split(',').count()
        );
    }
}

fn tree_bytes(directory: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(info) if info.is_dir() => tree_bytes(&entry.path()),
            Ok(info) => info.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Runs a step and reports its time and the peak size of the profile meanwhile.
fn measured(profile: &Profile, label: &str, step: impl FnOnce() -> String) -> String {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let (running, peak) = (AtomicBool::new(true), AtomicU64::new(0));
    let before = tree_bytes(&profile.root);
    let started = std::time::Instant::now();
    let outcome = std::thread::scope(|scope| {
        scope.spawn(|| {
            while running.load(Ordering::Relaxed) {
                peak.fetch_max(tree_bytes(&profile.root), Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
        let outcome = step();
        running.store(false, Ordering::Relaxed);
        outcome
    });
    let elapsed = started.elapsed().as_secs_f64();
    let (after, peak) = (tree_bytes(&profile.root), peak.into_inner());
    eprintln!(
        "{label}: {elapsed:.1} s, profile {} MB -> {} MB, peak {} MB, {outcome}",
        before >> 20,
        after >> 20,
        peak >> 20
    );
    outcome
}

/// `HUB_LARGE_MB` of incompressible data in `hub.db`, the last tenth only in its WAL.
#[test]
#[ignore = "writes several gigabytes; run with --release"]
fn a_large_wal_database_is_reused_across_versions() {
    set_key();
    let megabytes: u32 = std::env::var("HUB_LARGE_MB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1024);
    let hubs = Profile::new().hubs();
    for creator in hubs.clone() {
        let profile = Profile::new();
        let hub_db = profile.root.join("hub.db");
        let writers: Vec<Connection> = [&hub_db, &profile.directory().join("decisions.sqlite")]
            .into_iter()
            .map(|file| {
                let writer = Connection::open(file).unwrap();
                writer
                    .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE big(b BLOB)")
                    .unwrap();
                writer
            })
            .collect();
        let fill = |rows: u32| {
            format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<{rows}) \
                 INSERT INTO big SELECT randomblob(1048576) FROM n"
            )
        };
        writers[0].execute_batch(&fill(megabytes * 9 / 10)).unwrap();
        writers[0]
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA wal_autocheckpoint=0")
            .unwrap();
        writers[0].execute_batch(&fill(megabytes / 10)).unwrap();
        writers[0]
            .execute_batch("DELETE FROM big WHERE rowid % 50 = 0")
            .unwrap();
        writers[1].execute_batch(&fill(4)).unwrap();
        let size = |suffix: &str| {
            fs::metadata(profile.root.join(format!("hub.db{suffix}"))).map_or(0, |m| m.len() >> 20)
        };
        eprintln!("hub.db {} MB, WAL {} MB", size(""), size("-wal"));
        let id = measured(&profile, &format!("create by {creator:?}"), || {
            profile.run(creator, "create", &[])
        });
        assert!(!id.starts_with("error"), "{id}");
        for reader in hubs.clone() {
            let found = measured(&profile, &format!("reusable by {reader:?}"), || {
                profile.run(reader, "reusable", &[])
            });
            if reader == creator || reader == Hub::Rust {
                assert_eq!(found, id, "{creator:?} {reader:?}");
            }
        }
        assert!(size("-wal") > 0, "the WAL was checkpointed");
    }
}
