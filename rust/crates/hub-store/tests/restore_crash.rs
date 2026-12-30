//! A restore killed at every durable step and taken up again, by this crate and by 1.0.1.
//!
//! The parent never opens the profile through the Hub: each step runs in a child process. The
//! kill points are shared out between `PARTS` profiles that run at the same time.
//! `HUB_CRASH_NESTED=N` also kills the resumption of every Nth interrupted profile.
//!
//! The round with 1.0.1 is ignored by default: run it with `--ignored` and `HUB_REF_RUNNER`
//! naming a program that runs JavaScript with the 1.0.1 build (`REPO` set), such as `node`.
//! 1.0.1 then takes up every interrupted profile, and is itself killed at each of its renames
//! and removals.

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
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
/// Profiles, and so processes, running at once.
const PARTS: u64 = 4;
/// A start takes less than a second; its longest wait for a lock is 30 seconds.
const START_LIMIT: Duration = Duration::from_secs(180);
const RECORDING: &str = "11111111-1111-4111-8111-111111111111";

/// Runs 1.0.1; `HUB_CRASH_AT` kills it at that rename or removal.
const REFERENCE: &str = r#"
import fs from "node:fs"
import { syncBuiltinESMExports } from "node:module"
import { join } from "node:path"
let steps = 0
const at = Number(process.env.HUB_CRASH_AT ?? 0)
const step = () => { if (++steps === at) process.kill(process.pid, "SIGKILL") }
for (const name of ["renameSync", "rmSync"]) {
  const original = fs[name]
  fs[name] = (...args) => { step(); const result = original(...args); step(); return result }
}
syncBuiltinESMExports()
const m = p => import(`${process.env.REPO}/packages/memory/dist/${p}`)
const { recoverSnapshotsAtStartup } = await m("snapshot.js")
const { Vault } = await m("config.js")
const root = process.argv[2]
const options = { hubDatabase: join(root, "hub.db"), desktopRecordings: join(root, "desktop") }
try {
  const done = recoverSnapshotsAtStartup(join(root, "memory"), new Vault(join(root, "vault")), options)
  console.log(`OUTCOME ok ${done.action}`)
} catch (error) { console.log(`OUTCOME error ${error.message}`) }
process.exit(0)
"#;

fn store(root: &Path) -> SnapshotStore {
    let options = SnapshotOptions {
        hub_database: Some(root.join("hub.db")),
        desktop_recordings: Some(root.join("desktop")),
        ..SnapshotOptions::default()
    };
    SnapshotStore::new(&root.join("memory"), &root.join("vault"), options)
}

fn memory_sql(root: &Path, batch: &str) {
    let file = root.join("memory/memory-v1.sqlite");
    let database = Database::open(&file, DatabaseOptions::default()).unwrap();
    database.execute(batch).wait().unwrap();
    database.close();
}

fn plain_sql(file: &Path, batch: &str) {
    Connection::open(file)
        .unwrap()
        .execute_batch(batch)
        .unwrap();
}

fn write(root: &Path, name: &str, content: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// A profile with a backup, later changes and a prepared restore of the backup.
fn prepare(root: &Path) {
    write(root, "memory/originals/a/kept.txt", "at backup");
    write(root, "memory/recordings/meeting.bin", "at backup");
    let meta = r#"{"ended_at":"2026-01-01T00:00:00.000Z"}"#;
    write(root, &format!("desktop/{RECORDING}/meta.json"), meta);
    write(root, &format!("desktop/{RECORDING}/audio.bin"), "at backup");
    memory_sql(
        root,
        "INSERT INTO entities(id,kind,title,data) \
         VALUES('00000000-0000-4000-8000-000000000001','note','at backup','{}')",
    );
    for name in ["hub.db", "memory/decisions.sqlite"] {
        plain_sql(
            &root.join(name),
            "PRAGMA journal_mode=WAL; CREATE TABLE kv(k TEXT); INSERT INTO kv VALUES('at backup')",
        );
    }
    let store = store(root);
    let receipt = store.create(CreateOptions::default()).unwrap();
    memory_sql(root, "UPDATE entities SET title='changed'");
    for name in ["hub.db", "memory/decisions.sqlite"] {
        plain_sql(&root.join(name), "UPDATE kv SET k='changed'");
    }
    write(root, "memory/originals/a/kept.txt", "changed");
    write(root, "memory/originals/later.txt", "later");
    write(root, "memory/recordings/meeting.bin", "changed");
    write(root, &format!("desktop/{RECORDING}/audio.bin"), "changed");
    store
        .prepare_restore(&receipt.path, PrepareOptions::default())
        .unwrap();
}

#[test]
fn child_process() {
    let Ok(mode) = std::env::var("HUB_CHILD") else {
        return;
    };
    let root = PathBuf::from(std::env::var("HUB_CHILD_ROOT").unwrap());
    match mode.as_str() {
        "prepare" => prepare(&root),
        _ => match store(&root).recover_at_startup() {
            Ok(done) => println!("\nOUTCOME ok {:?}", done.action),
            Err(error) => println!("\nOUTCOME error {error}"),
        },
    }
}

fn outcome(output: &Output) -> Option<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("OUTCOME ").map(str::to_owned))
}

/// The output of `command`, and whether it had to be ended at [`START_LIMIT`].
fn output(command: &mut Command) -> (Output, bool) {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let limit = Instant::now() + START_LIMIT;
    let mut ended = false;
    // Both ends print less than a pipe holds.
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > limit {
            ended = true;
            child.kill().unwrap();
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    (child.wait_with_output().unwrap(), ended)
}

/// `None` when the process was killed; otherwise what it reported.
fn run(mut command: Command, root: &Path, crash_at: u64) -> Option<String> {
    command
        .env("AGENTHUB_BACKUP_AUTH_KEY", KEY)
        .env("HUB_CHILD_ROOT", root)
        .env_remove("HUB_CRASH_AT");
    if crash_at > 0 {
        command.env("HUB_CRASH_AT", crash_at.to_string());
    }
    let (output, ended) = output(&mut command);
    let outcome = outcome(&output);
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if ended {
        // Node can deadlock while it exits (nodejs/node#54918), with the restore already over.
        let node = command.get_program() != std::env::current_exe().unwrap();
        assert!(
            node && outcome.is_some(),
            "a start did not end at {}: {printed}",
            root.display()
        );
        eprintln!("node did not exit after reporting: {printed}");
        return outcome;
    }
    if output.status.signal() == Some(9) {
        return None;
    }
    assert!(output.status.success(), "{printed}");
    Some(outcome.unwrap_or_default())
}

fn child(mode: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "child_process", "--nocapture"])
        .env("HUB_CHILD", mode);
    command
}

#[derive(Clone)]
enum Hub {
    Rust,
    Reference { runner: PathBuf, script: PathBuf },
}

impl Hub {
    fn recover(&self, root: &Path, crash_at: u64) -> Option<String> {
        match self {
            Self::Rust => run(child("recover"), root, crash_at),
            // The runner starts from an empty environment, so the step travels in the script.
            Self::Reference { runner, script } => {
                let source = fs::read_to_string(script).unwrap();
                let step = crash_at.to_string();
                let ready = script.with_extension("step.mjs");
                fs::write(
                    &ready,
                    source.replace("process.env.HUB_CRASH_AT ?? 0", &step),
                )
                .unwrap();
                let mut command = Command::new(runner);
                command.arg(ready).arg(root);
                run(command, root, 0)
            }
        }
    }
}

fn copy(from: &Path, to: &Path) {
    if to.exists() {
        fs::remove_dir_all(to).unwrap();
    }
    let status = Command::new("cp").arg("-Rp").arg(from).arg(to).status();
    assert!(status.unwrap().success());
}

fn tree(root: &Path, relative: &str, found: &mut BTreeMap<String, String>) {
    let Ok(entries) = fs::read_dir(root.join(relative)) else {
        return;
    };
    for entry in entries {
        let entry = entry.unwrap();
        let name = format!("{relative}/{}", entry.file_name().to_string_lossy());
        if entry.file_type().unwrap().is_dir() {
            tree(root, &name, found);
        } else if !entry.file_name().to_string_lossy().starts_with(".agenthub") {
            found.insert(name, fs::read_to_string(entry.path()).unwrap());
        }
    }
}

/// Everything a restore replaces, read from a copy so that reading changes nothing.
fn data(root: &Path) -> BTreeMap<String, String> {
    let scratch = root.with_extension("read");
    copy(root, &scratch);
    let mut found = BTreeMap::new();
    for (name, query) in [
        ("memory/memory-v1.sqlite", "SELECT title FROM entities"),
        ("hub.db", "SELECT k FROM kv"),
        ("memory/decisions.sqlite", "SELECT k FROM kv"),
    ] {
        let value = Connection::open(scratch.join(name))
            .ok()
            .filter(|_| scratch.join(name).exists())
            .and_then(|db| {
                let ok: String = db
                    .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                    .ok()?;
                let value: String = db.query_row(query, [], |row| row.get(0)).ok()?;
                (ok == "ok").then_some(value)
            });
        found.insert(name.to_owned(), value.unwrap_or_else(|| "MISSING".into()));
    }
    for name in ["memory/originals", "memory/recordings", "desktop"] {
        tree(&scratch, name, &mut found);
    }
    fs::remove_dir_all(scratch).unwrap();
    found
}

fn journal_state(root: &Path) -> String {
    let found = fs::read_dir(root.join("memory/backups"))
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            (name.starts_with("journal-") && name.ends_with(".json")).then(|| entry.path())
        })
        .find_map(|path| {
            let text = fs::read_to_string(path).unwrap();
            let journal: serde_json::Value = serde_json::from_str(&text).unwrap();
            journal["state"].as_str().map(str::to_owned)
        });
    found.unwrap_or_else(|| "none".into())
}

/// Removes every file a killed restore saved aside.
fn lose_saved_files(directory: &Path, inside: bool) -> u32 {
    let mut lost = 0;
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };
    for entry in entries {
        let entry = entry.unwrap();
        let saved = inside
            || entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rollback-");
        if entry.file_type().unwrap().is_dir() {
            lost += lose_saved_files(&entry.path(), saved);
        } else if saved {
            fs::remove_file(entry.path()).unwrap();
            lost += 1;
        }
    }
    lost
}

struct Run {
    root: PathBuf,
    pristine: PathBuf,
    crashed: PathBuf,
    previous: BTreeMap<String, String>,
    restored: BTreeMap<String, String>,
}

impl Run {
    /// With the saved files gone, a start ends on one whole side or stays indeterminate.
    fn settle_damaged(&self, hub: &Hub, context: &str) -> Option<&'static str> {
        copy(&self.crashed, &self.root);
        if lose_saved_files(&self.root, false) == 0 {
            return None;
        }
        let first = hub.recover(&self.root, 0).unwrap();
        let second = hub.recover(&self.root, 0).unwrap();
        if second.starts_with("ok") {
            let found = data(&self.root);
            if found == self.previous {
                return Some("previous");
            }
            assert_eq!(found, self.restored, "{context}: {first}; {second}");
            return Some("restored");
        }
        assert!(
            second.contains("snapshot_restore_indeterminate"),
            "{context}: {first}; {second}"
        );
        assert_eq!(journal_state(&self.root), "indeterminate", "{context}");
        Some("indeterminate")
    }

    /// Starts until a start succeeds, then requires one of the two whole sides.
    fn settle(&self, hub: &Hub, context: &str) -> (&'static str, Vec<String>) {
        let mut outcomes = Vec::new();
        for _ in 0..3 {
            let outcome = hub.recover(&self.root, 0).unwrap();
            let done = outcome.starts_with("ok");
            outcomes.push(outcome);
            if done {
                break;
            }
        }
        assert!(
            outcomes.last().is_some_and(|o| o.starts_with("ok")),
            "{context}: {outcomes:?}"
        );
        let found = data(&self.root);
        let side = if found == self.previous {
            "previous"
        } else if found == self.restored {
            "restored"
        } else {
            panic!("{context}: mixed data after {outcomes:?}: {found:#?}")
        };
        (side, outcomes)
    }
}

type Table = BTreeMap<(String, &'static str, &'static str), u32>;

/// What one part saw with one writer.
#[derive(Default)]
struct Seen {
    table: Table,
    kills: u32,
    indeterminate: u32,
}

/// A profile of its own, since journals hold absolute paths.
fn profile(base: &Path) -> Run {
    let root = base.join("profile");
    fs::create_dir_all(&root).unwrap();
    assert!(run(child("prepare"), &root, 0).is_some());
    let pristine = base.join("pristine");
    copy(&root, &pristine);
    let previous = data(&root);
    assert_eq!(Hub::Rust.recover(&root, 0).unwrap(), "ok Restored");
    let restored = data(&root);
    assert_ne!(previous, restored);
    assert_eq!(restored["hub.db"], "at backup");
    let audio = format!("desktop/{RECORDING}/audio.bin");
    assert_eq!(previous[&audio], "changed");
    assert_eq!(restored[&audio], "at backup");
    Run {
        crashed: base.join("crashed"),
        root,
        pristine,
        previous,
        restored,
    }
}

/// The kill points of `writer` that fall to `part`.
fn kill_points(
    run: &Run,
    part: u64,
    writer: &(&'static str, Hub),
    readers: &[(&'static str, Hub)],
    nested: Option<u64>,
) -> Seen {
    let (writer_name, writer) = writer;
    let mut seen = Seen::default();
    for step in (part + 1..).step_by(usize::try_from(PARTS).unwrap()) {
        copy(&run.pristine, &run.root);
        if writer.recover(&run.root, step).is_some() {
            break;
        }
        seen.kills += 1;
        let state = journal_state(&run.root);
        copy(&run.root, &run.crashed);
        for (reader_name, reader) in readers {
            copy(&run.crashed, &run.root);
            let context = format!("{writer_name} killed at {step} ({state}), {reader_name}");
            let (side, _) = run.settle(reader, &context);
            *seen
                .table
                .entry((state.clone(), reader_name, side))
                .or_default() += 1;
        }
        if *writer_name == "rust" && matches!(state.as_str(), "restoring" | "final_prepared") {
            let mut ends = Vec::new();
            for (reader_name, reader) in readers {
                let context =
                    format!("{writer_name} killed at {step}, saved files lost, {reader_name}");
                if let Some(end) = run.settle_damaged(reader, &context) {
                    seen.indeterminate += u32::from(end == "indeterminate");
                    ends.push(end);
                    *seen
                        .table
                        .entry((format!("{state}, damaged"), reader_name, end))
                        .or_default() += 1;
                }
            }
            assert!(
                ends.windows(2).all(|pair| pair[0] == pair[1]),
                "{step}: {ends:?}"
            );
        }
        if nested.is_some_and(|every| step % every == 0) {
            for again in 1.. {
                copy(&run.crashed, &run.root);
                if writer.recover(&run.root, again).is_some() {
                    break;
                }
                let context = format!("{writer_name} killed at {step} then at {again}");
                run.settle(writer, &context);
                seen.kills += 1;
            }
        }
    }
    seen
}

fn killed_restores(reference: Option<PathBuf>) {
    let base = std::env::temp_dir().join(format!("hub-crash-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&base).unwrap();
    let base = fs::canonicalize(base).unwrap();
    let nested: Option<u64> = std::env::var("HUB_CRASH_NESTED")
        .ok()
        .and_then(|every| every.parse().ok());
    let parts: Vec<Vec<(&str, Seen)>> = std::thread::scope(|scope| {
        let running: Vec<_> = (0..PARTS)
            .map(|part| {
                let base = base.join(part.to_string());
                let reference = reference.clone();
                scope.spawn(move || {
                    let run = profile(&base);
                    let mut writers = vec![("rust", Hub::Rust)];
                    if let Some(runner) = reference {
                        let script = base.join("reference.mjs");
                        fs::write(&script, REFERENCE).unwrap();
                        writers.push(("1.0.1", Hub::Reference { runner, script }));
                    }
                    writers
                        .iter()
                        .map(|writer| {
                            let seen = kill_points(&run, part, writer, &writers, nested);
                            (writer.0, seen)
                        })
                        .collect()
                })
            })
            .collect();
        running.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let mut totals: BTreeMap<&str, Seen> = BTreeMap::new();
    for (writer, seen) in parts.into_iter().flatten() {
        let total = totals.entry(writer).or_default();
        total.kills += seen.kills;
        total.indeterminate += seen.indeterminate;
        for (key, count) in seen.table {
            *total.table.entry(key).or_default() += count;
        }
    }
    for (writer, total) in &totals {
        eprintln!("{writer}: {} kills", total.kills);
        for ((state, reader, side), count) in &total.table {
            eprintln!("  journal {state:<23} resumed by {reader:<5} -> {side}: {count}");
        }
    }
    assert!(
        totals["rust"].indeterminate > 0,
        "no kill left an indeterminate restore"
    );
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_killed_restore_ends_on_one_whole_side() {
    killed_restores(None);
}

#[test]
#[ignore = "needs the 1.0.1 build: set HUB_REF_RUNNER and REPO"]
fn a_killed_restore_is_taken_up_by_1_0_1() {
    let runner = std::env::var_os("HUB_REF_RUNNER").unwrap();
    killed_restores(Some(runner.into()));
}
