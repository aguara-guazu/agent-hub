//! Backups of the version upgrade, made and handled by this crate and by 1.0.1.
//!
//! The steps of 1.0.1 run only when `HUB_REF_RUNNER` names a script that runs JavaScript with its
//! build (`REPO` set).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::print_stdout
)]
#![cfg(unix)]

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
import { join } from "node:path"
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
                let parent = args.first().map(|p| (*p).to_owned());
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
            assert_eq!(profile.run(hub, "names", &[]), format!("backups/{id}.ahb"));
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
