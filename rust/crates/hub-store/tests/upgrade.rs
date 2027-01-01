//! The data of 0.15 brought to the file of 1.0, by this crate and by 1.0.3.
//!
//! Every step runs in a process of its own. Those of 1.0.3 need `HUB_REF_RUNNER` naming a program
//! that runs JavaScript with its build (`REPO` set), such as `node`. The interruptions at every
//! durable step need the `crash-points` feature and `--ignored`.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::print_stdout
)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use flate2::read::ZlibDecoder;
use hub_js::{JsValue, stringify};
use hub_store::locks::{LockOptions, acquire_file_lock};
use hub_store::migrations::{apply, migration_count};
use hub_store::restore::restore_marker_path;
use hub_store::snapshot::SnapshotOptions;
use hub_store::upgrade::{
    Action, clean_legacy_backup_temporaries, needs_startup_upgrade, previous_data,
    publication_pending, upgrade_memory,
};
use hub_store::{DEFAULT_BUSY_TIMEOUT, Engine, Role, set_log_sink};
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde_json::{Value, json};

const KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
/// Migrations of 0.15.0, of 0.15.6 and of a later one.
const SCHEMAS: [usize; 3] = [44, 48, 60];

const REFERENCE: &str = r#"
import fs from "node:fs"
import { syncBuiltinESMExports } from "node:module"
import { join } from "node:path"
const [operation, root, argument, crash] = process.argv.slice(2)
let steps = 0
const step = () => { if (++steps === Number(crash)) process.kill(process.pid, "SIGKILL") }
if (Number(crash)) {
  for (const name of ["renameSync", "linkSync", "unlinkSync"]) {
    const original = fs[name]
    fs[name] = (...args) => { step(); const result = original(...args); step(); return result }
  }
  const { rename } = fs.promises
  fs.promises.rename = async (...args) => { step(); await rename(...args); step() }
  syncBuiltinESMExports()
}
process.env.AGENTHUB_DATABASE_PATH = join(root, "hub.db")
const m = p => import(`${process.env.REPO}/packages/memory/dist/${p}`)
const upgrade = await m("upgrade.js")
const { Vault } = await m("config.js")
const directory = join(root, "memory")
const said = []
let result
try {
  if (operation === "upgrade") {
    await upgrade.upgradeMemory(directory, new Vault(join(root, "vault")), (phase, percent) => said.push([phase, percent]))
    result = null
  } else if (operation === "needs") result = upgrade.needsStartupUpgrade(directory)
  else if (operation === "pending") result = upgrade.publicationPending(directory)
  else if (operation === "previous") result = await upgrade.previousData(directory, JSON.parse(argument))
  else if (operation === "temporaries") {
    result = Number(await upgrade.cleanLegacyBackupTemps(directory, join(root, "hub.db"), { ownsInstance: () => true, corePortFree: async () => true }))
  }
  console.log("OUTCOME " + JSON.stringify({ result, said }))
} catch (error) { console.log("OUTCOME " + JSON.stringify({ error: error.detail ?? error.message, said })) }
process.exit(0)
"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hub {
    Rust,
    Reference,
}

fn runner() -> Option<PathBuf> {
    std::env::var_os("HUB_REF_RUNNER").map(PathBuf::from)
}

fn hubs() -> Vec<Hub> {
    let mut hubs = vec![Hub::Rust];
    hubs.extend(runner().map(|_| Hub::Reference));
    hubs
}

struct Profile {
    root: PathBuf,
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Every version of the hub keeps its databases with a write-ahead log. On Linux, without its
/// locks, nothing proves that a database is not in use while some process cannot be read.
fn sql(file: &Path, batch: &str) {
    let connection = Connection::open(file).unwrap();
    connection.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    connection.execute_batch(batch).unwrap();
}

/// The file 0.15 left, with its last changes still in the log.
fn older(file: &Path, schema: usize) {
    let engine = Engine::open(file, Role::Writer, DEFAULT_BUSY_TIMEOUT).unwrap();
    // Without `mremap`, SQLite leaves the last page of a map that moved: `lsof` would see this
    // process as one that uses the file.
    engine.exec("PRAGMA mmap_size=0").unwrap();
    engine
        .exec("CREATE TABLE schema_versions (version INTEGER PRIMARY KEY, applied_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')))")
        .unwrap();
    let skipped: Vec<i64> = (schema as i64 + 1..=migration_count() as i64).collect();
    engine.exec("BEGIN IMMEDIATE").unwrap();
    apply(&engine, &skipped, &mut || Ok(())).unwrap();
    engine.exec("COMMIT").unwrap();
    engine
        .exec(
            "INSERT INTO entities(id,kind,title,data,created_at,updated_at) VALUES
             ('00000000-0000-4000-8000-000000000001','person','Ñandú','{\"email\":\"a@example.test\"}','2026-01-02T03:04:05.000Z','2026-01-02T03:04:05.000Z'),
             ('00000000-0000-4000-8000-000000000002','note','dos','{\"text\":\"hola 🌵\"}','2026-01-02T03:04:05.000Z','2026-01-02T03:04:05.000Z');
             INSERT INTO sources(id,entity_id,provider,external_id,account,status) VALUES
             ('00000000-0000-4000-8000-000000000003','00000000-0000-4000-8000-000000000002','manual','x','','active');
             INSERT INTO versions(id,source_id,content_hash,original_path,created_at) VALUES
             ('00000000-0000-4000-8000-000000000004','00000000-0000-4000-8000-000000000003','abc','kept.txt','2026-01-02T03:04:05.000Z');
             INSERT INTO fragments(id,version_id,ordinal,text,metadata) VALUES
             ('00000000-0000-4000-8000-000000000005','00000000-0000-4000-8000-000000000004',0,'cuerpo','{}');
             INSERT INTO changes(entity_id,action,actor,before_value,after_value,created_at) VALUES
             ('00000000-0000-4000-8000-000000000002','update','owner','{\"a\":1}','{\"a\":2}','2025-01-02T03:04:05.000Z');",
        )
        .unwrap();
    // Closing would empty the log.
    let log = |name: &str| file.with_file_name(name);
    fs::copy(log("memory.sqlite-wal"), log("kept-wal")).unwrap();
    let base = fs::read(file).unwrap();
    drop(engine);
    fs::write(file, base).unwrap();
    fs::rename(log("kept-wal"), log("memory.sqlite-wal")).unwrap();
}

impl Profile {
    fn new(schema: usize) -> Self {
        let base = std::env::temp_dir().join(format!("hub-older-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(base.join("memory/originals")).unwrap();
        let root = fs::canonicalize(base).unwrap();
        fs::write(root.join("memory/originals/kept.txt"), "kept").unwrap();
        older(&root.join("memory/memory.sqlite"), schema);
        for name in ["hub.db", "memory/decisions.sqlite"] {
            sql(
                &root.join(name),
                "CREATE TABLE kv(k TEXT); INSERT INTO kv VALUES('one')",
            );
        }
        fs::write(root.join("reference.mjs"), REFERENCE).unwrap();
        Self { root }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.join("memory").join(name)
    }

    /// `None` when it was killed.
    fn try_step(&self, hub: Hub, operation: &str, argument: &str, crash: u64) -> Option<Value> {
        let mut command = match hub {
            Hub::Rust => {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .args(["--exact", "child_process", "--nocapture"])
                    .env("HUB_CHILD", operation)
                    .env("HUB_CHILD_ROOT", &self.root)
                    .env("HUB_CHILD_ARGUMENT", argument);
                if crash > 0 {
                    command.env("HUB_CRASH_AT", crash.to_string());
                }
                command
            }
            Hub::Reference => {
                let mut command = Command::new(runner().unwrap());
                command
                    .arg(self.root.join("reference.mjs"))
                    .arg(operation)
                    .arg(&self.root)
                    .arg(argument)
                    .arg(crash.to_string());
                command
            }
        };
        let output = command
            .env("AGENTHUB_BACKUP_AUTH_KEY", KEY)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let line = text.lines().find_map(|line| line.strip_prefix("OUTCOME "));
        if line.is_none() && crash > 0 && output.status.code().is_none() {
            return None;
        }
        let line = line.unwrap_or_else(|| {
            panic!(
                "{hub:?} {operation}: {text}{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        Some(serde_json::from_str(line).unwrap())
    }

    fn step(&self, hub: Hub, operation: &str, argument: &str) -> Value {
        self.try_step(hub, operation, argument, 0).unwrap()
    }

    fn result(&self, hub: Hub, operation: &str, argument: &str) -> Value {
        let outcome = self.step(hub, operation, argument);
        outcome
            .get("error")
            .or(outcome.get("result"))
            .unwrap()
            .clone()
    }

    fn upgrade(&self, hub: Hub) {
        assert_eq!(self.result(hub, "upgrade", ""), Value::Null, "{hub:?}");
    }

    fn receipt(&self) -> Value {
        serde_json::from_slice(&fs::read(self.file(".upgrade-v1.json")).unwrap()).unwrap()
    }

    fn change_receipt(&self, change: impl FnOnce(&mut Value)) {
        let mut receipt = self.receipt();
        change(&mut receipt);
        fs::write(self.file(".upgrade-v1.json"), receipt.to_string()).unwrap();
    }

    /// The names under the folder, those of each attempt without their identifiers.
    fn names(&self) -> Vec<String> {
        fn walk(folder: &Path, prefix: &str, names: &mut Vec<String>) {
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
                if entry.file_type().unwrap().is_dir() {
                    walk(&entry.path(), &format!("{name}/"), names);
                } else if !name.contains(".lock") && !name.starts_with("logs/") {
                    names.push(anonymous(&name));
                }
            }
        }
        let mut names = Vec::new();
        walk(&self.root.join("memory"), "", &mut names);
        names.sort();
        names
    }

    /// 0.15 writes again, after 1.0 opened the published memory.
    fn older_writes(&self, batch: &str) {
        sql(&self.file("memory-v1.sqlite"), "");
        sql(&self.file("memory.sqlite"), batch);
    }

    fn write_older(&self, title: &str) {
        self.older_writes(&format!(
            "UPDATE entities SET title='{title}' WHERE kind='note'"
        ));
    }

    /// The hub of 1.0 leaves its last changes in the log of the published memory.
    fn write_published(&self, title: &str) {
        self.write_into_the_log("memory-v1.sqlite", title);
    }

    fn write_into_the_log(&self, name: &str, title: &str) {
        let file = self.file(name);
        let log = self.file(&format!("{name}-wal"));
        let kept = self.root.join("kept-wal");
        // Its triggers call functions that only this engine registers.
        let engine = Engine::open(&file, Role::Writer, DEFAULT_BUSY_TIMEOUT).unwrap();
        engine.exec("PRAGMA mmap_size=0").unwrap();
        engine.exec("PRAGMA wal_autocheckpoint=0").unwrap();
        engine
            .exec(&format!(
                "UPDATE entities SET title='{title}' WHERE kind='note'"
            ))
            .unwrap();
        fs::copy(&log, &kept).unwrap();
        let base = fs::read(&file).unwrap();
        drop(engine);
        fs::write(&file, base).unwrap();
        fs::rename(kept, log).unwrap();
    }

    /// The memory has the name and the receipt does not say it yet.
    fn forget_the_publication(&self) {
        self.change_receipt(|receipt| {
            let fields = receipt.as_object_mut().unwrap();
            fields.remove("published");
            fields.remove("published_at");
        });
        // The folder of the attempt is there until the receipt says so.
        let attempt = self.receipt()["attempt"].as_str().unwrap().to_owned();
        fs::create_dir(self.file(&format!(".upgrade-{attempt}"))).unwrap();
    }

    fn abandoned(&self) -> Vec<String> {
        let mut names = self.names();
        names.retain(|name| name.starts_with("memory-abandoned-"));
        names
    }

    fn title(&self, file: &str) -> String {
        let copy = self.root.join("read.sqlite");
        for suffix in ["", "-wal"] {
            let _ = fs::remove_file(self.root.join(format!("read.sqlite{suffix}")));
            let from = self.file(&format!("{file}{suffix}"));
            if from.exists() {
                fs::copy(from, self.root.join(format!("read.sqlite{suffix}"))).unwrap();
            }
        }
        let connection = Connection::open(&copy).unwrap();
        let sound: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sound, "ok");
        let title = "SELECT title FROM entities WHERE kind='note'";
        connection.query_row(title, [], |row| row.get(0)).unwrap()
    }
}

/// Identifiers and dates out of a text.
fn anonymous(text: &str) -> String {
    let is_id = |part: &str| {
        part.len() == 36
            && part.bytes().enumerate().all(|(at, byte)| match at {
                8 | 13 | 18 | 23 => byte == b'-',
                _ => byte.is_ascii_hexdigit(),
            })
    };
    let mut out = String::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        if rest.get(..36).is_some_and(is_id) {
            out.push_str("ID");
            rest = &rest[36..];
        } else if rest.starts_with("20") && rest.get(10..11) == Some("T") {
            let end = rest.find('Z').map_or(rest.len(), |at| at + 1);
            out.push_str("DATE");
            rest = &rest[end..];
        } else {
            out.push(first);
            rest = &rest[first.len_utf8()..];
        }
    }
    out
}

/// What someone else does between the preparation of the copy and its publication. Only the hub
/// of this crate can be held at that point.
fn meanwhile(what: &str, directory: &Path, stage: &Path) {
    let source = directory.join("memory.sqlite");
    let target = directory.join("memory-v1.sqlite");
    let beside = |file: &Path| {
        let mut name = file.as_os_str().to_owned();
        name.push("-wal");
        PathBuf::from(name)
    };
    match what {
        "older_writes" => sql(
            &source,
            "UPDATE entities SET title='durante' WHERE kind='note'",
        ),
        "older_opens" => {
            let open = Connection::open(source).unwrap();
            open.query_row("SELECT count(*) FROM entities", [], |_| Ok(()))
                .unwrap();
            std::mem::forget(open);
        }
        "a_log_beside_the_memory" => fs::write(beside(&target), "x").unwrap(),
        "a_log_beside_the_copy" => fs::write(beside(stage), "x").unwrap(),
        "a_restore" => fs::write(restore_marker_path(&target).unwrap(), "x").unwrap(),
        "another_memory" => fs::write(target, "x").unwrap(),
        "the_copy_named_twice" => fs::hard_link(stage, stage.with_file_name("other")).unwrap(),
        "a_journal_beside_the_memory" => {
            let mut name = target.into_os_string();
            name.push("-journal");
            fs::write(name, "x").unwrap();
        }
        "no_receipt" => fs::remove_file(directory.join(".upgrade-v1.json")).unwrap(),
        #[cfg(unix)]
        "the_folder_closed" => mode(stage.parent().unwrap(), 0o500),
        other => panic!("{other}"),
    }
}

#[cfg(unix)]
fn mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn action(argument: &str) -> Action {
    let value: Value = serde_json::from_str(argument).unwrap();
    let text = |name: &str| value[name].as_str().map(str::to_owned);
    match value["kind"].as_str().unwrap() {
        "status" => Action::Status,
        "automatic" => Action::Automatic,
        "notice" => Action::Notice {
            attempt: text("attempt").unwrap(),
        },
        _ => Action::Retire {
            attempt: text("attempt").unwrap(),
            confirmation: text("confirmation"),
        },
    }
}

#[test]
fn child_process() {
    let Ok(operation) = std::env::var("HUB_CHILD") else {
        return;
    };
    let root = PathBuf::from(std::env::var_os("HUB_CHILD_ROOT").unwrap());
    let argument = std::env::var("HUB_CHILD_ARGUMENT").unwrap();
    let directory = root.join("memory");
    let said = Arc::new(Mutex::new(Vec::new()));
    set_log_sink(|detail| {
        let file = PathBuf::from(std::env::var_os("HUB_CHILD_ROOT").unwrap()).join("log.txt");
        let mut file = fs::File::options()
            .create(true)
            .append(true)
            .open(file)
            .unwrap();
        writeln!(file, "{detail}").unwrap();
    });
    let done = match operation.as_str() {
        "upgrade" => {
            let options = SnapshotOptions {
                hub_database: Some(root.join("hub.db")),
                ..SnapshotOptions::default()
            };
            let said = said.clone();
            let (hook, folder) = (argument.clone(), directory.clone());
            let report = Arc::new(move |phase: &str, percent: u8, work: Option<&Path>| {
                said.lock().unwrap().push(json!([phase, percent]));
                if let Some(stage) = work
                    && phase == "Publicando tus datos"
                    && !hook.is_empty()
                {
                    meanwhile(&hook, &folder, stage);
                }
            });
            upgrade_memory(&directory, &root.join("vault"), &options, report).map(|()| Value::Null)
        }
        "needs" => Ok(needs_startup_upgrade(&directory).into()),
        "pending" => publication_pending(&directory).map(Value::from),
        "previous" => previous_data(&directory, &action(&argument)).map(|state| {
            let state = state.unwrap_or(JsValue::Null);
            serde_json::from_str(&stringify(&state)).unwrap()
        }),
        _ => clean_legacy_backup_temporaries(&directory, &root.join("hub.db"), &|| true)
            .map(Value::from),
    };
    let said = said.lock().unwrap().clone();
    let outcome = match done {
        Ok(result) => json!({ "result": result, "said": said }),
        Err(error) => json!({ "error": error.to_string(), "said": said }),
    };
    println!("\nOUTCOME {outcome}");
}

/// A text, or that it is a date other than those of the data.
fn past(text: &str) -> String {
    let is_now = anonymous(text) == "DATE" && !text.contains("-01-02T03:04:05");
    if is_now { "NOW".into() } else { text.into() }
}

/// Every row of a database, without the dates of now.
fn inflated(blob: &[u8]) -> String {
    let mut text = String::new();
    ZlibDecoder::new(blob).read_to_string(&mut text).unwrap();
    text
}

fn dump(file: &Path) -> BTreeMap<String, Vec<String>> {
    let connection = Connection::open(file).unwrap();
    let mut tables = connection
        .prepare("SELECT name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
        .unwrap();
    let tables: Vec<(String, String)> = tables
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut found = BTreeMap::new();
    for (name, sql) in tables {
        let mut rows = vec![sql.clone()];
        if sql.starts_with("CREATE TABLE") {
            let mut statement = connection
                .prepare(&format!("SELECT * FROM \"{name}\""))
                .unwrap();
            let columns = statement.column_count();
            let mut values = statement.query([]).unwrap();
            while let Some(row) = values.next().unwrap() {
                let row: Vec<String> = (0..columns)
                    .map(|index| match row.get_ref(index).unwrap() {
                        ValueRef::Text(text) => past(&String::from_utf8_lossy(text)),
                        // The same text is compressed to other bytes on another processor.
                        ValueRef::Blob(blob) if blob.starts_with(&[0x78]) => inflated(blob),
                        value => format!("{value:?}"),
                    })
                    .collect();
                rows.push(row.join("|"));
            }
            rows.sort();
        }
        if name == "schema_versions" {
            let rows_only = rows.len();
            rows = vec![sql, rows_only.to_string()];
        }
        found.insert(name, rows);
    }
    found
}

/// The phases that do not depend on the time a step takes.
fn phases(outcome: &Value) -> Vec<&Value> {
    let timed = |said: &Value| {
        let phase = said[0].as_str().unwrap_or_default();
        phase.contains(" · ") || phase == "Calculando el espacio para el respaldo"
    };
    let mut said: Vec<_> = outcome["said"].as_array().unwrap().iter().collect();
    said.retain(|said| !timed(said));
    said.dedup();
    said
}

#[test]
fn older_data_become_the_same_memory() {
    for schema in SCHEMAS {
        let mut results = Vec::new();
        for hub in hubs() {
            let profile = Profile::new(schema);
            let before = fs::read(profile.file("memory.sqlite")).unwrap();
            assert_eq!(profile.result(hub, "needs", ""), true);
            let outcome = profile.step(hub, "upgrade", "");
            assert_eq!(outcome.get("error"), None, "{hub:?} {schema}: {outcome}");
            for reader in hubs() {
                assert_eq!(
                    profile.result(reader, "needs", ""),
                    false,
                    "{hub:?} {reader:?}"
                );
                assert_eq!(profile.result(reader, "pending", ""), false);
                let receipt = profile.receipt();
                profile.upgrade(reader);
                assert_eq!(profile.receipt(), receipt, "{hub:?} {reader:?}");
            }
            assert_eq!(fs::read(profile.file("memory.sqlite")).unwrap(), before);
            let receipt = profile.receipt();
            let fields: Vec<String> = receipt.as_object().unwrap().keys().cloned().collect();
            let names = profile.names();
            let phases: Vec<Value> = phases(&outcome).into_iter().cloned().collect();
            assert_eq!(profile.title("memory-v1.sqlite"), "dos");
            results.push((
                receipt["source_sha256"].clone(),
                fields,
                names,
                phases,
                dump(&profile.file("memory-v1.sqlite")),
            ));
        }
        if let [ours, theirs] = &results[..] {
            assert_eq!(ours.1, theirs.1, "{schema}");
            assert_eq!(ours.2, theirs.2, "{schema}");
            assert_eq!(ours.3, theirs.3, "{schema}");
            for (table, rows) in &theirs.4 {
                assert_eq!(ours.4.get(table), Some(rows), "{schema} {table}");
            }
            assert_eq!(ours.4.len(), theirs.4.len());
        }
    }
}

/// 0.15 writes after the upgrade: the next start brings its data again and keeps both memories.
#[test]
fn what_the_older_one_wrote_later_is_brought_again() {
    for first in hubs() {
        for second in hubs() {
            for third in hubs() {
                let context = format!("{first:?} {second:?} {third:?}");
                let profile = Profile::new(48);
                profile.upgrade(first);
                profile.write_older("tres");
                assert_eq!(profile.result(second, "needs", ""), true, "{context}");
                assert_eq!(profile.result(second, "pending", ""), false, "{context}");
                profile.upgrade(second);
                assert_eq!(profile.title("memory-v1.sqlite"), "tres", "{context}");
                let receipt = profile.receipt();
                let abandoned = receipt["abandoned"][0]["name"].as_str().unwrap();
                assert_eq!(profile.title(abandoned), "dos", "{context}");
                assert_eq!(receipt["published"], true);
                assert_eq!(receipt.get("replacing"), None);
                profile.write_older("cuatro");
                profile.upgrade(third);
                assert_eq!(profile.title("memory-v1.sqlite"), "cuatro", "{context}");
                assert_eq!(profile.receipt()["abandoned"].as_array().unwrap().len(), 2);
                assert_eq!(profile.result(first, "needs", ""), false, "{context}");
            }
        }
    }
}

/// A second migration that cannot be done leaves the published memory, and is not tried again
/// with the same data.
#[test]
fn a_second_migration_that_fails_leaves_the_published_one() {
    for hub in hubs() {
        let profile = Profile::new(48);
        profile.upgrade(hub);
        profile.older_writes("INSERT INTO schema_versions(version) VALUES(9999)");
        let published = fs::read(profile.file("memory-v1.sqlite")).unwrap();
        profile.upgrade(hub);
        let receipt = profile.receipt();
        assert!(receipt["failed_sha256"].is_string(), "{hub:?} {receipt}");
        assert_eq!(
            fs::read(profile.file("memory-v1.sqlite")).unwrap(),
            published
        );
        for reader in hubs() {
            assert_eq!(
                profile.result(reader, "needs", ""),
                false,
                "{hub:?} {reader:?}"
            );
            let status = profile.result(reader, "previous", r#"{"kind":"status"}"#);
            assert_eq!(status, json!({ "migration_failed": true }));
        }
        assert_eq!(
            profile
                .names()
                .iter()
                .filter(|name| name.ends_with(".ahb"))
                .count(),
            1
        );
    }
}

type Break = fn(&Profile);

#[test]
fn what_cannot_be_upgraded_is_refused_the_same() {
    let cases: [(&str, Break, &str); 11] = [
        (
            "a memory without a receipt",
            |p| fs::write(p.file("memory-v1.sqlite"), "x").unwrap(),
            "upgrade_ambiguous_destination",
        ),
        (
            "only the log",
            |p| fs::remove_file(p.file("memory.sqlite")).unwrap(),
            "upgrade_orphan_auxiliary",
        ),
        (
            "another name",
            |p| fs::hard_link(p.file("memory.sqlite"), p.file("other")).unwrap(),
            "upgrade_ambiguous_source",
        ),
        (
            "a write cut short",
            |p| fs::write(p.file("memory.sqlite-journal"), "x").unwrap(),
            "upgrade_pending_journal",
        ),
        (
            "another program",
            |p| {
                fs::remove_file(p.file("memory.sqlite-wal")).unwrap();
                fs::remove_file(p.file("memory.sqlite")).unwrap();
                sql(&p.file("memory.sqlite"), "CREATE TABLE a(b)");
            },
            "upgrade_unknown_schema",
        ),
        (
            "a receipt that is not one",
            |p| fs::write(p.file(".upgrade-v1.json"), "{}").unwrap(),
            "upgrade_receipt_invalid",
        ),
        (
            "an importer that runs",
            |p| fs::write(p.file("migration.json"), r#"{"state":"completed"}"#).unwrap(),
            "upgrade_legacy_busy",
        ),
        (
            "a damaged log",
            |p| {
                let mut log = fs::read(p.file("memory.sqlite-wal")).unwrap();
                log[60] ^= 1;
                fs::write(p.file("memory.sqlite-wal"), log).unwrap();
            },
            "upgrade_wal_invalid",
        ),
        (
            "a published memory that is gone",
            |p| {
                p.upgrade(Hub::Rust);
                fs::remove_file(p.file("memory-v1.sqlite")).unwrap();
            },
            "upgrade_published_missing",
        ),
        (
            "an attempt over other data",
            |p| {
                let id = "11111111-1111-4111-8111-111111111111";
                let receipt = json!({ "attempt": id, "backup": id, "source": "x", "sealed": "x" });
                fs::write(p.file(".upgrade-v1.json"), receipt.to_string()).unwrap();
            },
            "upgrade_source_changed",
        ),
        (
            "nothing",
            |p| {
                fs::remove_file(p.file("memory.sqlite-wal")).unwrap();
                fs::remove_file(p.file("memory.sqlite")).unwrap();
            },
            "",
        ),
    ];
    for (name, damage, expected) in cases {
        for hub in hubs() {
            let profile = Profile::new(48);
            damage(&profile);
            let before = profile.names();
            let needs = profile.result(hub, "needs", "");
            assert_eq!(needs, !expected.is_empty(), "{hub:?} {name}");
            let found = profile.result(hub, "upgrade", "");
            assert_eq!(
                found.as_str().unwrap_or_default(),
                expected,
                "{hub:?} {name}"
            );
            assert_eq!(profile.names(), before, "{hub:?} {name}");
        }
    }
}

/// A first publication stops, without a receipt, when the data or the destination change after the
/// copy was made. The next start publishes.
#[test]
fn what_changes_while_publishing_stops_a_first_migration() {
    let cases = [
        ("older_writes", "upgrade_cut_changed", "durante"),
        ("older_opens", "upgrade_legacy_busy", "dos"),
        ("a_log_beside_the_memory", "upgrade_cut_changed", "dos"),
        ("a_log_beside_the_copy", "upgrade_cut_changed", "dos"),
        ("a_restore", "upgrade_cut_changed", "dos"),
        ("another_memory", "upgrade_destination_conflict", "dos"),
        (
            "the_copy_named_twice",
            "upgrade_destination_conflict",
            "dos",
        ),
    ];
    for (what, expected, title) in cases {
        let profile = Profile::new(48);
        assert_eq!(
            profile.result(Hub::Rust, "upgrade", what),
            expected,
            "{what}"
        );
        assert!(!profile.file(".upgrade-v1.json").exists(), "{what}");
        match what {
            "another_memory" => {
                assert_eq!(fs::read(profile.file("memory-v1.sqlite")).unwrap(), b"x");
                fs::remove_file(profile.file("memory-v1.sqlite")).unwrap();
            }
            _ => assert!(!profile.file("memory-v1.sqlite").exists(), "{what}"),
        }
        if what == "a_log_beside_the_memory" {
            fs::remove_file(profile.file("memory-v1.sqlite-wal")).unwrap();
        }
        if what == "a_restore" {
            fs::remove_file(restore_marker_path(&profile.file("memory-v1.sqlite")).unwrap())
                .unwrap();
        }
        profile.upgrade(Hub::Rust);
        assert_eq!(profile.title("memory-v1.sqlite"), title, "{what}");
    }
}

/// A second migration that cannot be published leaves the published memory with its name, its log
/// and its receipt.
#[test]
fn what_changes_while_publishing_leaves_the_published_memory() {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut cases = vec![
        "older_writes",
        "older_opens",
        "a_log_beside_the_copy",
        "a_restore",
        "the_copy_named_twice",
        "a_journal_beside_the_memory",
    ];
    // It fails at the rename of the copy, with the published memory already set aside. Root writes
    // in a closed folder.
    #[cfg(unix)]
    if std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|user| user.stdout != b"0\n")
    {
        cases.push("the_folder_closed");
    }
    for what in cases {
        let profile = Profile::new(48);
        profile.upgrade(Hub::Rust);
        profile.write_older("tres");
        profile.write_published("publicado");
        // With the log already there, opening the older data does not change their identity.
        if what == "older_opens" {
            profile.write_into_the_log("memory.sqlite", "tres");
        }
        let found = profile.result(Hub::Rust, "upgrade", what);
        #[cfg(unix)]
        for entry in fs::read_dir(profile.file("")).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                mode(&path, 0o700);
            }
        }
        assert_eq!(found, Value::Null, "{what}");
        let receipt = profile.receipt();
        assert_eq!(receipt["published"], true, "{what}");
        assert_eq!(receipt.get("replacing"), None, "{what} {receipt}");
        assert!(receipt["failed_sha256"].is_string(), "{what} {receipt}");
        assert_eq!(profile.title("memory-v1.sqlite"), "publicado", "{what}");
        assert_eq!(profile.abandoned(), Vec::<String>::new(), "{what}");
        // Only the backup of the published memory stays: that of the attempt is discarded.
        let backup = receipt["backup"].as_str().unwrap();
        assert!(
            profile.file(&format!("backups/{backup}.ahb")).exists(),
            "{what}"
        );
        let mut backups = profile.names();
        backups.retain(|name| name.ends_with(".ahb"));
        assert_eq!(backups.len(), 1, "{what} {backups:?}");
        assert_eq!(receipt.get("provisional"), None, "{what} {receipt}");
        assert_eq!(receipt.get("deferred_backups"), None, "{what} {receipt}");
        if what == "a_restore" {
            fs::remove_file(restore_marker_path(&profile.file("memory-v1.sqlite")).unwrap())
                .unwrap();
        }
        let needs = profile.result(Hub::Rust, "needs", "");
        assert_eq!(needs, what == "older_writes", "{what}");
        if what == "older_writes" {
            profile.upgrade(Hub::Rust);
            assert_eq!(profile.title("memory-v1.sqlite"), "durante");
        }
    }
}

/// The memory that loses the name keeps what was only in its log.
#[test]
fn the_log_of_the_published_memory_goes_with_it() {
    for writer in hubs() {
        for resumer in hubs() {
            let context = format!("{writer:?} {resumer:?}");
            let profile = Profile::new(48);
            profile.upgrade(writer);
            profile.write_older("tres");
            profile.write_published("publicado");
            profile.upgrade(resumer);
            assert_eq!(profile.title("memory-v1.sqlite"), "tres", "{context}");
            let receipt = profile.receipt();
            let name = receipt["abandoned"][0]["name"].as_str().unwrap();
            assert_eq!(profile.title(name), "publicado", "{context}");
            assert!(!profile.file("memory-v1.sqlite-wal").exists(), "{context}");
        }
    }
}

/// A second migration does not take the name from a memory that someone has open.
#[test]
fn a_published_memory_in_use_is_not_replaced() {
    for hub in hubs() {
        let profile = Profile::new(48);
        profile.upgrade(hub);
        profile.write_older("tres");
        let open = Connection::open(profile.file("memory-v1.sqlite")).unwrap();
        open.query_row("SELECT count(*) FROM entities", [], |_| Ok(()))
            .unwrap();
        profile.upgrade(hub);
        drop(open);
        assert_eq!(profile.title("memory-v1.sqlite"), "dos", "{hub:?}");
        assert_eq!(profile.abandoned(), Vec::<String>::new(), "{hub:?}");
    }
}

/// With the name already given, only the copy that was sealed and the backup that was made of the
/// same data let the publication end.
#[test]
fn a_publication_ends_only_over_what_it_sealed() {
    let cases: [(&str, Break, &str); 4] = [
        ("as it was", |_| {}, ""),
        (
            "a log beside it",
            |p| p.write_published("publicado"),
            "upgrade_cut_changed",
        ),
        (
            "a written copy",
            |p| {
                let file = p.file("memory-v1.sqlite");
                let engine = Engine::open(&file, Role::Writer, DEFAULT_BUSY_TIMEOUT).unwrap();
                engine
                    .exec("UPDATE entities SET title='publicado' WHERE kind='note'")
                    .unwrap();
            },
            "upgrade_stage_changed",
        ),
        (
            "a backup of other data",
            |p| p.change_receipt(|receipt| receipt["backupSource"] = "0".repeat(64).into()),
            "upgrade_backup_changed",
        ),
    ];
    for (name, damage, expected) in cases {
        for hub in hubs() {
            let profile = Profile::new(48);
            profile.upgrade(hub);
            profile.forget_the_publication();
            damage(&profile);
            let found = profile.result(hub, "upgrade", "");
            assert_eq!(
                found.as_str().unwrap_or_default(),
                expected,
                "{hub:?} {name}"
            );
            let is_published = profile.receipt()["published"] == true;
            assert_eq!(is_published, expected.is_empty(), "{hub:?} {name}");
        }
    }
}

/// What a start is told before opening the memory, and what its upgrade does then. `None` leaves
/// the state as it is.
#[test]
fn a_start_is_told_what_is_left() {
    type Case = (&'static str, Break, bool, bool, Option<&'static str>);
    let cases: [Case; 8] = [
        ("as published", |_| {}, false, false, Some("")),
        (
            "an empty published memory",
            |p| fs::write(p.file("memory-v1.sqlite"), "").unwrap(),
            true,
            false,
            Some("upgrade_published_missing"),
        ),
        (
            "a second name of the published memory",
            |p| fs::hard_link(p.file("memory-v1.sqlite"), p.file("other")).unwrap(),
            true,
            false,
            Some("upgrade_published_missing"),
        ),
        (
            "without the hash of the content",
            |p| forget_field(p, "source_sha256"),
            true,
            false,
            Some(""),
        ),
        (
            "without the date",
            |p| forget_field(p, "published_at"),
            true,
            false,
            Some(""),
        ),
        (
            "without the older data",
            |p| {
                fs::remove_file(p.file("memory.sqlite-wal")).unwrap();
                fs::remove_file(p.file("memory.sqlite")).unwrap();
            },
            true,
            false,
            Some(""),
        ),
        (
            "a change of memories recorded",
            |p| p.change_receipt(|receipt| receipt["replacing"] = true.into()),
            true,
            true,
            None,
        ),
        (
            "a name not yet recorded",
            |p| p.forget_the_publication(),
            true,
            true,
            None,
        ),
    ];
    for (name, damage, needs, pending, expected) in cases {
        for hub in hubs() {
            let context = format!("{hub:?} {name}");
            let profile = Profile::new(48);
            profile.upgrade(hub);
            damage(&profile);
            assert_eq!(profile.result(hub, "needs", ""), needs, "{context}");
            assert_eq!(profile.result(hub, "pending", ""), pending, "{context}");
            let Some(expected) = expected else {
                continue;
            };
            let found = profile.result(hub, "upgrade", "");
            assert_eq!(found.as_str().unwrap_or_default(), expected, "{context}");
            if !expected.is_empty() {
                continue;
            }
            assert_eq!(profile.result(hub, "needs", ""), false, "{context}");
            assert_eq!(profile.abandoned(), Vec::<String>::new(), "{context}");
            let receipt = profile.receipt();
            assert!(receipt["source_sha256"].is_string(), "{context} {receipt}");
            assert!(receipt["published_at"].is_string(), "{context} {receipt}");
            let is_gone = !profile.file("memory.sqlite").exists();
            assert_eq!(receipt["retired"] == true, is_gone, "{context} {receipt}");
        }
    }
}

fn forget_field(profile: &Profile, name: &str) {
    profile.change_receipt(|receipt| {
        receipt.as_object_mut().unwrap().remove(name);
    });
}

/// While another process upgrades, a start waits for it even over a published memory.
#[test]
fn a_start_waits_for_the_upgrade_of_another_process() {
    for hub in hubs() {
        let profile = Profile::new(48);
        profile.upgrade(hub);
        let options = LockOptions::with_timeout(std::time::Duration::from_secs(5));
        let held = acquire_file_lock(&profile.file(".upgrade.lock"), options).unwrap();
        assert_eq!(profile.result(hub, "needs", ""), true, "{hub:?}");
        drop(held);
        assert_eq!(profile.result(hub, "needs", ""), false, "{hub:?}");
    }
}

/// A memory without one of its tables is not published.
#[test]
fn a_memory_without_a_table_is_not_published() {
    for hub in hubs() {
        let profile = Profile::new(48);
        let source = profile.file("memory.sqlite");
        let engine = Engine::open(&source, Role::Writer, DEFAULT_BUSY_TIMEOUT).unwrap();
        engine.exec("PRAGMA foreign_keys=OFF").unwrap();
        engine.exec("DROP TABLE fragments").unwrap();
        drop(engine);
        let found = profile.result(hub, "upgrade", "");
        assert_eq!(found, "upgrade_unknown_schema", "{hub:?}");
        assert!(!profile.file("memory-v1.sqlite").exists(), "{hub:?}");
        assert_eq!(profile.title("memory.sqlite"), "dos", "{hub:?}");
    }
}

#[test]
fn data_in_use_wait() {
    for hub in hubs() {
        let profile = Profile::new(48);
        let open = Connection::open(profile.file("memory.sqlite")).unwrap();
        let rows: i64 = open
            .query_row("SELECT count(*) FROM entities", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2);
        let found = profile.result(hub, "upgrade", "");
        assert_eq!(found, "upgrade_legacy_busy", "{hub:?}");
        drop(open);
        profile.upgrade(hub);
    }
}

fn days_ago(days: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let at = now.unwrap() - std::time::Duration::from_secs(days * 86_400);
    hub_js::iso_string(i64::try_from(at.as_millis()).unwrap()).unwrap()
}

/// The older data stay thirty days, three of them with a notice, or until the person removes them.
#[test]
fn the_older_data_go_on_their_date() {
    let status = r#"{"kind":"status"}"#;
    let automatic = r#"{"kind":"automatic"}"#;
    let mut results = Vec::new();
    for hub in hubs() {
        let profile = Profile::new(48);
        assert_eq!(profile.result(hub, "previous", status), Value::Null);
        profile.upgrade(hub);
        let attempt = profile.receipt()["attempt"].clone();
        let of = |kind: &str| json!({ "kind": kind, "attempt": attempt }).to_string();
        let mut seen = Vec::new();
        let mut see = |profile: &Profile, argument: &str| {
            let found = profile.result(hub, "previous", argument);
            let mut found = found.clone();
            if let Some(fields) = found.as_object_mut() {
                // What each side compressed is not of the same size.
                fields.remove("bytes");
            }
            seen.push(anonymous(&found.to_string()));
        };
        if hub == Hub::Rust && runner().is_some() {
            let ours = profile.result(Hub::Rust, "previous", status);
            let theirs = profile.result(Hub::Reference, "previous", status);
            let dateless = |mut state: Value| {
                state["delete_at"] = Value::Null;
                state
            };
            assert_eq!(dateless(ours), dateless(theirs));
        }
        see(&profile, status);
        see(&profile, automatic);
        see(&profile, &of("notice"));
        assert_eq!(profile.receipt().get("notice_shown_at"), None);
        profile.change_receipt(|receipt| receipt["published_at"] = days_ago(28).into());
        see(&profile, status);
        see(&profile, &of("notice"));
        assert!(profile.receipt()["notice_shown_at"].is_string());
        see(&profile, status);
        see(&profile, automatic);
        assert!(profile.file("memory.sqlite").exists());
        profile.change_receipt(|receipt| {
            receipt["published_at"] = days_ago(31).into();
            receipt["notice_shown_at"] = days_ago(4).into();
        });
        see(&profile, r#"{"kind":"notice","attempt":"other"}"#);
        see(&profile, automatic);
        assert!(!profile.file("memory.sqlite").exists());
        see(&profile, status);
        assert_eq!(profile.result(hub, "needs", ""), false);
        profile.upgrade(hub);
        assert_eq!(profile.title("memory-v1.sqlite"), "dos");
        results.push((seen, profile.names()));

        let profile = Profile::new(48);
        profile.upgrade(hub);
        profile.write_older("tres");
        profile.upgrade(hub);
        profile.write_older("cuatro");
        let state = profile.result(hub, "previous", status);
        assert_eq!(state["unverified"], true, "{hub:?} {state}");
        let attempt = &state["attempt"];
        let without = json!({ "kind": "retire", "attempt": attempt }).to_string();
        assert_eq!(
            profile.result(hub, "previous", &without),
            "upgrade_attempt_changed"
        );
        let with =
            json!({ "kind": "retire", "attempt": attempt, "confirmation": state["confirmation"] });
        assert_eq!(
            profile.result(hub, "previous", &with.to_string()),
            Value::Null
        );
        assert_eq!(profile.title("memory-v1.sqlite"), "tres");
        results.push((Vec::new(), profile.names()));
    }
    if let [ours, ours_forced, theirs, theirs_forced] = &results[..] {
        assert_eq!(ours, theirs);
        assert_eq!(ours_forced, theirs_forced);
    }
}

/// A removal that the person asks for takes nothing while the older data may be in use, or when
/// what is there is not what the request was about.
#[test]
fn a_removal_is_refused_without_touching_the_older_data() {
    type Case = (&'static str, Break, &'static str);
    let cases: [Case; 4] = [
        ("of another attempt", |_| {}, "upgrade_attempt_changed"),
        (
            "with the older data open",
            |p| {
                let open = Connection::open(p.file("memory.sqlite")).unwrap();
                open.query_row("SELECT count(*) FROM entities", [], |_| Ok(()))
                    .unwrap();
                std::mem::forget(open);
            },
            "upgrade_legacy_busy",
        ),
        (
            "while an importer runs",
            |p| fs::write(p.file("migration.json"), r#"{"state":"completed"}"#).unwrap(),
            "upgrade_retirement_blocked",
        ),
        (
            "with the older data moved away",
            |p| {
                for name in ["memory.sqlite", "memory.sqlite-wal"] {
                    fs::rename(p.file(name), p.root.join(name)).unwrap();
                }
            },
            "upgrade_source_changed",
        ),
    ];
    for (name, damage, expected) in cases {
        for hub in hubs() {
            let context = format!("{hub:?} {name}");
            let profile = Profile::new(48);
            profile.upgrade(hub);
            let receipt = profile.receipt();
            let attempt = match name {
                "of another attempt" => json!("00000000-0000-4000-8000-000000000000"),
                _ => receipt["attempt"].clone(),
            };
            damage(&profile);
            let before = profile.names();
            let retire = json!({ "kind": "retire", "attempt": attempt }).to_string();
            let found = profile.result(hub, "previous", &retire);
            assert_eq!(found, expected, "{context}");
            assert_eq!(profile.names(), before, "{context}");
            assert_eq!(profile.receipt(), receipt, "{context}");
        }
    }
}

/// Older data that appear again after they were found gone are not those of the upgrade: neither
/// their date nor the person removes them.
#[test]
fn older_data_installed_again_stay() {
    for hub in hubs() {
        let profile = Profile::new(48);
        profile.upgrade(hub);
        for name in ["memory.sqlite", "memory.sqlite-wal"] {
            fs::remove_file(profile.file(name)).unwrap();
        }
        profile.upgrade(hub);
        assert_eq!(profile.receipt()["retired"], true, "{hub:?}");
        fs::write(profile.file("memory.sqlite"), "installed again").unwrap();
        profile.change_receipt(|receipt| {
            receipt["published_at"] = days_ago(31).into();
            receipt["notice_shown_at"] = days_ago(4).into();
        });
        profile.result(hub, "previous", r#"{"kind":"automatic"}"#);
        let kept = fs::read_to_string(profile.file("memory.sqlite")).unwrap();
        assert_eq!(kept, "installed again", "{hub:?}");
    }
}

/// What the status says of the older data, from their publication to their removal.
#[test]
fn the_status_follows_the_older_data() {
    let status = r#"{"kind":"status"}"#;
    for hub in hubs() {
        let profile = Profile::new(48);
        profile.upgrade(hub);
        let attempt = profile.receipt()["attempt"].clone();
        let found = profile.result(hub, "previous", status);
        assert_eq!(found["can_retire"], true, "{hub:?} {found}");
        assert_eq!(found["acknowledged"], false, "{hub:?} {found}");
        assert!(found["delete_at"].is_string(), "{hub:?} {found}");
        profile.change_receipt(|receipt| receipt["published_at"] = days_ago(28).into());
        let notice = json!({ "kind": "notice", "attempt": attempt }).to_string();
        profile.result(hub, "previous", &notice);
        let found = profile.result(hub, "previous", status);
        assert_eq!(found["acknowledged"], true, "{hub:?} {found}");
        let retire = json!({ "kind": "retire", "attempt": attempt }).to_string();
        assert_eq!(profile.result(hub, "previous", &retire), Value::Null);
        assert_eq!(profile.result(hub, "previous", status), Value::Null);
        assert_eq!(profile.receipt()["cleanup_done"], true, "{hub:?}");
        assert!(!profile.file("memory.sqlite").exists(), "{hub:?}");

        let profile = Profile::new(48);
        profile.upgrade(hub);
        profile.write_older("tres");
        let found = profile.result(hub, "previous", status);
        assert_eq!(found["unverified"], true, "{hub:?} {found}");
        assert_eq!(found["delete_at"], Value::Null, "{hub:?} {found}");
    }
}

const ID: &str = "11111111-1111-4111-8111-111111111111";

/// Name of the case, the field of the receipt that changes and what the upgrade answers.
type Damaged = (String, Option<(&'static str, Value)>, &'static str);

/// A receipt is read only whole: its fields, the names it records, its size and its one name.
#[test]
fn a_receipt_that_does_not_tell_everything_is_refused() {
    let archive = |name: String| json!([{ "name": name, "stamps": ["1/2/3/4", null, null] }]);
    let at = "2026-01-01T00-00-00.000Z";
    let mut cases: Vec<Damaged> = Vec::new();
    let invalid = "upgrade_receipt_invalid";
    for field in ["attempt", "backup", "source", "sealed"] {
        cases.push((
            format!("without {field}"),
            Some((field, Value::Null)),
            invalid,
        ));
    }
    for (name, value) in [
        (
            "a date with letters",
            format!("memory-abandoned-xx-{ID}.sqlite"),
        ),
        ("no date", format!("memory-abandoned--{ID}.sqlite")),
        (
            "no identifier",
            format!("memory-abandoned-{at}-{}.sqlite", "z".repeat(36)),
        ),
    ] {
        cases.push((
            name.to_owned(),
            Some(("abandoned", archive(value))),
            invalid,
        ));
    }
    let named = format!("memory-abandoned-{at}-{ID}.sqlite");
    cases.push((
        "an archive".to_owned(),
        Some(("abandoned", archive(named))),
        "",
    ));
    cases.push((
        "an empty deferred backup".to_owned(),
        Some(("deferred_backups", json!([{}]))),
        invalid,
    ));
    for (name, change, expected) in cases {
        for hub in hubs() {
            let profile = Profile::new(48);
            profile.upgrade(hub);
            profile.change_receipt(|receipt| {
                let (field, value) = change.clone().unwrap();
                match value {
                    Value::Null => drop(receipt.as_object_mut().unwrap().remove(field)),
                    value => receipt[field] = value,
                }
            });
            let found = profile.result(hub, "upgrade", "");
            assert_eq!(
                found.as_str().unwrap_or_default(),
                expected,
                "{hub:?} {name}"
            );
        }
    }
    for (name, size, expected) in [
        ("the largest", 1 << 20, ""),
        ("too large", (1 << 20) + 1, invalid),
        ("named twice", 0, invalid),
    ] {
        for hub in hubs() {
            let profile = Profile::new(48);
            profile.upgrade(hub);
            let file = profile.file(".upgrade-v1.json");
            if size == 0 {
                fs::hard_link(&file, profile.file("other")).unwrap();
            } else {
                let mut text = fs::read(&file).unwrap();
                text.resize(size, b' ');
                fs::write(&file, text).unwrap();
            }
            let found = profile.result(hub, "upgrade", "");
            assert_eq!(
                found.as_str().unwrap_or_default(),
                expected,
                "{hub:?} {name}"
            );
        }
    }
}

/// With a backup left to discard, a published memory that is not the one recorded is left alone.
#[test]
fn a_memory_that_is_not_the_published_one_is_left_with_its_deferred_backup() {
    let cases: [(&str, Break); 3] = [
        ("named twice", |p| {
            fs::hard_link(p.file("memory-v1.sqlite"), p.file("other")).unwrap()
        }),
        ("empty", |p| {
            fs::write(p.file("memory-v1.sqlite"), "").unwrap()
        }),
        ("another file", |p| {
            p.write_older("tres");
            let file = p.file("memory-v1.sqlite");
            fs::copy(&file, p.file("other")).unwrap();
            fs::rename(p.file("other"), file).unwrap();
        }),
    ];
    for (name, damage) in cases {
        for hub in hubs() {
            let profile = Profile::new(48);
            profile.upgrade(hub);
            profile.change_receipt(|receipt| {
                receipt["deferred_backups"] =
                    json!([{ "id": ID, "generation": ID, "identity": "x", "parent": ID }]);
            });
            damage(&profile);
            assert_eq!(
                profile.result(hub, "upgrade", ""),
                Value::Null,
                "{hub:?} {name}"
            );
            assert_eq!(profile.abandoned(), Vec::<String>::new(), "{hub:?} {name}");
        }
    }
}

/// A receipt that goes away while the second memory is published is not written again.
#[test]
fn a_receipt_that_is_gone_is_not_written_again() {
    let profile = Profile::new(48);
    profile.upgrade(Hub::Rust);
    profile.write_older("tres");
    let found = profile.result(Hub::Rust, "upgrade", "no_receipt");
    assert_eq!(found, "upgrade_receipt_changed");
    assert!(!profile.file(".upgrade-v1.json").exists());
}

/// The temporaries stay while a database is missing, open elsewhere, or the temporary itself is.
#[test]
fn temporaries_stay_while_something_is_not_known_to_be_free() {
    for (name, expected) in [
        ("no hub database", Some(0)),
        ("the memory open", None),
        ("the temporary open", Some(0)),
    ] {
        let mut found = Vec::new();
        for hub in hubs() {
            let profile = Profile::new(48);
            let temporary = profile.file("backups").join(format!("{ID}.json.tmp"));
            fs::create_dir_all(profile.file("backups")).unwrap();
            fs::write(&temporary, "12345").unwrap();
            let mut open = None;
            let mut held = None;
            match name {
                "no hub database" => fs::remove_file(profile.root.join("hub.db")).unwrap(),
                "the memory open" => {
                    let memory = Connection::open(profile.file("memory.sqlite")).unwrap();
                    memory
                        .query_row("SELECT count(*) FROM entities", [], |_| Ok(()))
                        .unwrap();
                    open = Some(memory);
                }
                _ => held = Some(fs::File::open(&temporary).unwrap()),
            }
            let result = profile.result(hub, "temporaries", "");
            assert!(temporary.exists(), "{hub:?} {name}");
            if let Some(expected) = expected {
                assert_eq!(result, expected, "{hub:?} {name}");
            }
            found.push(result);
            drop((open, held));
        }
        assert!(
            found.windows(2).all(|pair| pair[0] == pair[1]),
            "{name}: {found:?}"
        );
    }
    // Another hub starts between the locks and the first file.
    let profile = Profile::new(48);
    let temporary = profile.file("backups").join(format!("{ID}.json.tmp"));
    fs::create_dir_all(profile.file("backups")).unwrap();
    fs::write(&temporary, "12345").unwrap();
    let asked = std::cell::Cell::new(0);
    let is_alone = || {
        asked.set(asked.get() + 1);
        asked.get() <= 2
    };
    let directory = profile.root.join("memory");
    let freed =
        clean_legacy_backup_temporaries(&directory, &profile.root.join("hub.db"), &is_alone)
            .unwrap();
    assert_eq!(freed, 0);
    assert!(temporary.exists());
}

/// The checksum of a write-ahead log over pairs of words, from zero.
fn checksum(bytes: &[u8], little: bool) -> [u8; 8] {
    let (mut a, mut b) = (0_u32, 0_u32);
    for pair in bytes.as_chunks::<8>().0 {
        let word = |at: usize| {
            let four = [pair[at], pair[at + 1], pair[at + 2], pair[at + 3]];
            if little {
                u32::from_le_bytes(four)
            } else {
                u32::from_be_bytes(four)
            }
        };
        a = a.wrapping_add(word(0)).wrapping_add(b);
        b = b.wrapping_add(word(4)).wrapping_add(a);
    }
    let mut sum = [0; 8];
    sum[..4].copy_from_slice(&a.to_be_bytes());
    sum[4..].copy_from_slice(&b.to_be_bytes());
    sum
}

/// A log of one frame that commits nothing, under a header whose checksum holds.
fn log_of(page: u32, format: u32) -> Vec<u8> {
    let mut log = Vec::new();
    for word in [0x377f_0682, format, page, 0, 7, 9] {
        log.extend_from_slice(&u32::to_be_bytes(word));
    }
    let sum = checksum(&log, true);
    log.extend_from_slice(&sum);
    let mut frame = vec![0; 24 + page as usize];
    frame[3] = 1;
    frame[8..16].copy_from_slice(&log[16..24]);
    log.extend_from_slice(&frame);
    log
}

#[test]
fn a_log_is_read_as_far_as_it_holds() {
    let invalid = "upgrade_wal_invalid";
    type Change = Box<dyn Fn(Vec<u8>) -> Vec<u8>>;
    let page_of = |log: &[u8]| u32::from_be_bytes([log[8], log[9], log[10], log[11]]) as usize;
    let torn = move |total: u8| -> Change {
        Box::new(move |mut log| {
            let mut frame = vec![0; 24 + page_of(&log)];
            frame[3] = 1;
            frame[7] = total;
            frame[8..16].copy_from_slice(&log[16..24]);
            log.extend_from_slice(&frame);
            log
        })
    };
    let last = move |byte: usize| -> Change {
        Box::new(move |mut log| {
            let at = log.len() - (24 + page_of(&log)) + byte;
            log[at] ^= 1;
            log
        })
    };
    let replaced = |log: Vec<u8>| -> Change { Box::new(move |_| log.clone()) };
    let cases: [(&str, Change, &str); 10] = [
        ("whole", Box::new(|log| log), ""),
        ("a frame cut short of its commit", torn(0), ""),
        ("a commit that does not hold", torn(9), invalid),
        ("the first word of a sum", last(16), invalid),
        ("the second word of a sum", last(20), invalid),
        ("only a header that is not one", replaced(vec![7; 32]), ""),
        ("a small page", replaced(log_of(256, 3_007_000)), invalid),
        (
            "a large page",
            replaced(log_of(131_072, 3_007_000)),
            invalid,
        ),
        (
            "a page of no power of two",
            replaced(log_of(1000, 3_007_000)),
            invalid,
        ),
        ("another format", replaced(log_of(4096, 1)), invalid),
    ];
    for (name, change, expected) in cases {
        let mut sums = Vec::new();
        let made = Profile::new(48);
        sql(
            &made.file("memory.sqlite"),
            "PRAGMA wal_checkpoint(TRUNCATE)",
        );
        made.write_into_the_log("memory.sqlite", "en el log");
        let log = change(fs::read(made.file("memory.sqlite-wal")).unwrap());
        for hub in hubs() {
            let profile = Profile::new(48);
            for file in ["memory.sqlite", "memory.sqlite-wal"] {
                let _ = fs::remove_file(profile.file(file));
            }
            fs::copy(made.file("memory.sqlite"), profile.file("memory.sqlite")).unwrap();
            fs::write(profile.file("memory.sqlite-wal"), &log).unwrap();
            let found = profile.result(hub, "upgrade", "");
            assert_eq!(
                found.as_str().unwrap_or_default(),
                expected,
                "{hub:?} {name}"
            );
            if expected.is_empty() {
                let receipt = profile.receipt();
                sums.push([
                    receipt["source_sha256"].clone(),
                    receipt["backupSource"].clone(),
                ]);
            }
        }
        assert!(
            sums.windows(2).all(|pair| pair[0] == pair[1]),
            "{name}: {sums:?}"
        );
    }
}

/// Dates a file or a folder as written at `from_now`.
#[cfg(unix)]
fn dated(path: &Path, from_now: i64) {
    let span = std::time::Duration::from_secs(from_now.unsigned_abs());
    let now = std::time::SystemTime::now();
    let at = if from_now < 0 { now - span } else { now + span };
    fs::File::open(path).unwrap().set_modified(at).unwrap();
}

/// The state the importer of 0.15.12 writes, an hour old.
#[cfg(unix)]
fn importer_state(profile: &Profile, state: &str, size: usize) {
    let file = profile.file("migration.json");
    let mut text = state.as_bytes().to_vec();
    text.resize(size.max(text.len()), b' ');
    fs::write(&file, text).unwrap();
    dated(&file, -3600);
}

/// The folder that takes the name of the temporary file of the importer, as `change` leaves it.
#[cfg(unix)]
fn reserved(profile: &Profile, change: impl FnOnce(&mut Value)) -> PathBuf {
    let folder = profile.file("memory.sqlite.migrating");
    fs::create_dir(&folder).unwrap();
    let mut mark = json!({ "version": 1, "kind": "agenthub-legacy-import-reservation", "attempt": ID, "empty": { "name": format!("empty-{ID}") } });
    change(&mut mark);
    fs::write(folder.join("reserva.json"), mark.to_string()).unwrap();
    folder
}

/// A reservation with the empty database it set aside, recorded as 1.0.3 records it.
#[cfg(unix)]
fn set_aside(profile: &Profile, change: impl FnOnce(&mut Value)) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let folder = reserved(profile, |_| {});
    let name = format!("empty-{ID}");
    fs::write(folder.join(&name), "").unwrap();
    let file = fs::metadata(folder.join(&name)).unwrap();
    let mark = folder.join("reserva.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&mark).unwrap()).unwrap();
    value["empty"] =
        json!({ "name": name, "dev": file.dev().to_string(), "ino": file.ino().to_string() });
    change(&mut value);
    fs::write(mark, value.to_string()).unwrap();
    folder
}

#[cfg(unix)]
fn sized(file: &Path, size: usize) {
    let mut text = fs::read(file).unwrap();
    text.resize(size, b' ');
    fs::write(file, text).unwrap();
}

#[cfg(unix)]
#[test]
fn what_the_importer_left_settles_whether_it_runs() {
    let busy = "upgrade_legacy_busy";
    let kept = format!("empty-{ID}");
    type Left = Box<dyn Fn(&Profile)>;
    let state = |text: &'static str, size: usize| -> Left {
        Box::new(move |p| importer_state(p, text, size))
    };
    let mark = |change: fn(&mut Value)| -> Left { Box::new(move |p| drop(reserved(p, change))) };
    let aside = |change: fn(&mut Value)| -> Left { Box::new(move |p| drop(set_aside(p, change))) };
    let completed = r#"{"state":"completed"}"#;
    let cases: Vec<(&str, Left, &str)> = vec![
        ("completed", state(completed, 0), ""),
        ("failed", state(r#"{"state":"failed"}"#, 0), ""),
        (
            "running long ago",
            state(
                r#"{"state":"running","updated_at":"2020-01-01T00:00:00.000Z"}"#,
                0,
            ),
            "",
        ),
        (
            "running now",
            state(
                r#"{"state":"running","updated_at":"2999-01-01T00:00:00.000Z"}"#,
                0,
            ),
            busy,
        ),
        ("another state", state(r#"{"state":"paused"}"#, 0), busy),
        ("the largest state", state(completed, 1 << 20), ""),
        ("a larger state", state(completed, (1 << 20) + 1), busy),
        (
            "written a little ahead",
            Box::new(move |p| {
                importer_state(p, completed, 0);
                dated(&p.file("migration.json"), 40);
            }),
            busy,
        ),
        (
            "an old temporary file",
            Box::new(|p| {
                let file = p.file("memory.sqlite.migrating");
                fs::write(&file, "x").unwrap();
                dated(&file, -3600);
            }),
            "",
        ),
        ("a reservation", mark(|_| {}), ""),
        ("with its empty file", aside(|_| {}), ""),
        (
            "another version",
            mark(|mark| mark["version"] = json!(2)),
            busy,
        ),
        (
            "another kind",
            mark(|mark| mark["kind"] = json!("other")),
            busy,
        ),
        (
            "no attempt",
            mark(|mark| mark["attempt"] = json!("x")),
            busy,
        ),
        (
            "a file it does not name",
            Box::new(|p| fs::write(reserved(p, |_| {}).join("other"), "").unwrap()),
            busy,
        ),
        (
            "an empty file with content",
            Box::new({
                let kept = kept.clone();
                move |p| fs::write(set_aside(p, |_| {}).join(&kept), "x").unwrap()
            }),
            busy,
        ),
        (
            "an empty file not recorded",
            aside(|mark| drop(mark.as_object_mut().unwrap().remove("empty"))),
            busy,
        ),
        (
            "another name recorded",
            aside(|mark| mark["empty"]["name"] = json!("other")),
            busy,
        ),
        (
            "another device recorded",
            aside(|mark| mark["empty"]["dev"] = json!("1")),
            busy,
        ),
        (
            "another file recorded",
            aside(|mark| mark["empty"]["ino"] = json!("1")),
            busy,
        ),
        (
            "no file recorded",
            aside(|mark| drop(mark["empty"].as_object_mut().unwrap().remove("ino"))),
            busy,
        ),
        (
            "a recorded name of its own",
            Box::new(|p| {
                let folder = set_aside(p, |mark| mark["empty"]["name"] = json!("other"));
                fs::rename(folder.join(format!("empty-{ID}")), folder.join("other")).unwrap();
            }),
            busy,
        ),
        (
            "an empty file named twice",
            Box::new(move |p| {
                fs::hard_link(set_aside(p, |_| {}).join(&kept), p.file("twice")).unwrap();
            }),
            busy,
        ),
        (
            "the largest mark",
            Box::new(|p| sized(&reserved(p, |_| {}).join("reserva.json"), 4096)),
            "",
        ),
        (
            "a larger mark",
            Box::new(|p| sized(&reserved(p, |_| {}).join("reserva.json"), 4097)),
            busy,
        ),
        (
            "a mark named twice",
            Box::new(|p| {
                let folder = reserved(p, |_| {});
                fs::hard_link(folder.join("reserva.json"), p.file("twice")).unwrap();
            }),
            busy,
        ),
    ];
    for (name, left, expected) in cases {
        for hub in hubs() {
            let profile = Profile::new(48);
            left(&profile);
            let found = profile.result(hub, "upgrade", "");
            assert_eq!(
                found.as_str().unwrap_or_default(),
                expected,
                "{hub:?} {name}"
            );
        }
    }
}

#[test]
fn only_the_temporaries_of_older_backups_go() {
    for hub in hubs() {
        let profile = Profile::new(48);
        let backups = profile.file("backups");
        fs::create_dir_all(&backups).unwrap();
        let temporary = "11111111-1111-4111-8111-111111111111.json.tmp";
        let kept = [
            "11111111-1111-1111-8111-111111111111.json.tmp",
            "11111111-1111-4111-8111-111111111111.json",
            "other.json.tmp",
        ];
        for name in kept.iter().chain([&temporary]) {
            fs::write(backups.join(name), "12345").unwrap();
        }
        let freed = profile.result(hub, "temporaries", "");
        // Linux does not tell who has a file open when a process of the user hides what it has.
        let is_unknown = cfg!(target_os = "linux") && freed == 0;
        assert!(freed == 5 || is_unknown, "{hub:?} {freed}");
        assert_eq!(backups.join(temporary).exists(), is_unknown);
        assert!(kept.iter().all(|name| backups.join(name).exists()));
        assert_eq!(profile.result(hub, "temporaries", ""), 0, "{hub:?}");
    }
}

/// Root reads everything, so there it tells nothing.
#[test]
#[cfg(unix)]
fn the_log_names_the_file_that_fails() {
    use std::os::unix::fs::PermissionsExt;
    let allow = |path: &Path, mode: u32| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    for name in [
        "memory.sqlite",
        "memory.sqlite-wal",
        "originals",
        "originals/kept.txt",
        "backups",
        "backups is a file",
    ] {
        let profile = Profile::new(SCHEMAS[2]);
        let path = profile.file(name.split(' ').next().unwrap());
        match name {
            "backups" => fs::create_dir(&path).unwrap(),
            "backups is a file" => fs::write(&path, "").unwrap(),
            _ => {}
        }
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        if name != "backups is a file" {
            allow(&path, 0);
        }
        if fs::read_dir(&path).is_ok() || fs::read(&path).is_ok_and(|text| !text.is_empty()) {
            allow(&path, mode);
            return;
        }
        let failure = profile.result(Hub::Rust, "upgrade", "");
        allow(&path, mode);
        assert_ne!(failure, Value::Null, "{name}");
        let said = fs::read_to_string(profile.root.join("log.txt")).unwrap_or_default();
        let named: Vec<_> = said
            .lines()
            .filter(|line| line.contains(": io: ") && !line.starts_with("upgrade: "))
            .collect();
        assert!(!named.is_empty(), "{name}: {failure} {said}");
        for line in named {
            assert!(
                Path::new(line).starts_with(&path)
                    || line.starts_with(&format!("{}: ", path.display())),
                "{name}: {line}"
            );
        }
    }
}

/// Killed at every durable step, and taken up by any of the two.
#[cfg(all(unix, feature = "crash-points"))]
fn interruptions(scenario: &str) {
    let hubs = hubs();
    let works = hubs
        .iter()
        .flat_map(|writer| hubs.iter().map(|resumer| (*writer, *resumer)));
    let next = Mutex::new(works.collect::<Vec<_>>().into_iter());
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                loop {
                    let work = next.lock().unwrap().next();
                    let Some((writer, resumer)) = work else {
                        break;
                    };
                    let is_killed = |step: &u64| interrupted(scenario, writer, resumer, *step);
                    let kills = (1..).take_while(is_killed).count();
                    println!("{scenario}: {writer:?}, then {resumer:?}: {kills} interruptions");
                    assert!(kills > 10, "{scenario} {writer:?} {resumer:?} {kills}");
                }
            });
        }
    });
}

#[cfg(all(unix, feature = "crash-points"))]
#[test]
#[ignore = "takes minutes"]
fn a_first_migration_goes_on_after_any_interruption() {
    interruptions("first");
}

#[cfg(all(unix, feature = "crash-points"))]
#[test]
#[ignore = "takes minutes"]
fn a_second_migration_goes_on_after_any_interruption() {
    interruptions("second");
}

#[cfg(all(unix, feature = "crash-points"))]
#[test]
#[ignore = "takes minutes"]
fn a_second_migration_with_a_log_goes_on_after_any_interruption() {
    interruptions("logged");
}

/// Kills a second migration with the change of memories recorded and not begun.
#[cfg(all(unix, feature = "crash-points"))]
fn stopped_before_the_exchange(writer: Hub) -> Profile {
    for step in 1.. {
        let profile = Profile::new(48);
        profile.upgrade(writer);
        profile.write_older("tres");
        let done = profile.try_step(writer, "upgrade", "", step);
        assert!(
            done.is_none(),
            "{writer:?}: the exchange was never recorded"
        );
        if profile.receipt()["replacing"] == true && profile.abandoned().is_empty() {
            return profile;
        }
    }
    unreachable!()
}

/// What was recorded is not gone on with while someone has the memory open, once it has a log
/// that was not there, or once its backup is damaged.
#[cfg(all(unix, feature = "crash-points"))]
#[test]
#[ignore = "takes minutes"]
fn a_change_of_memories_left_halfway_waits() {
    for writer in hubs() {
        for resumer in hubs() {
            let context = format!("{writer:?} {resumer:?}");
            let profile = stopped_before_the_exchange(writer);
            let open = Connection::open(profile.file("memory-v1.sqlite")).unwrap();
            open.query_row("SELECT count(*) FROM entities", [], |_| Ok(()))
                .unwrap();
            let found = profile.result(resumer, "upgrade", "");
            assert_eq!(found, "upgrade_legacy_busy", "{context}");
            assert_eq!(profile.abandoned(), Vec::<String>::new(), "{context}");
            drop(open);
            profile.upgrade(resumer);
            assert_eq!(profile.title("memory-v1.sqlite"), "tres", "{context}");

            let profile = stopped_before_the_exchange(writer);
            let log = profile.file("memory-v1.sqlite-wal");
            fs::write(&log, "x").unwrap();
            let found = profile.result(resumer, "upgrade", "");
            assert_eq!(found, "upgrade_archive_changed", "{context}");
            assert_eq!(profile.title("memory-v1.sqlite"), "dos", "{context}");
            assert!(log.exists(), "{context}");
            fs::remove_file(log).unwrap();
            profile.upgrade(resumer);
            assert_eq!(profile.title("memory-v1.sqlite"), "tres", "{context}");

            let profile = stopped_before_the_exchange(writer);
            let receipt = profile.receipt();
            let backup = receipt["backup"].as_str().unwrap();
            let file = profile.file(&format!("backups/{backup}.ahb"));
            let mut content = fs::read(&file).unwrap();
            let middle = content.len() / 2;
            content[middle] ^= 1;
            fs::write(&file, content).unwrap();
            let found = profile.result(resumer, "upgrade", "");
            assert!(found.is_string(), "{context} {found}");
            assert_eq!(profile.title("memory-v1.sqlite"), "dos", "{context}");
            assert_eq!(profile.abandoned(), Vec::<String>::new(), "{context}");
        }
    }
}

#[cfg(all(unix, feature = "crash-points"))]
#[test]
#[ignore = "takes minutes"]
fn a_removal_goes_on_after_any_interruption() {
    interruptions("retire");
}

#[cfg(all(unix, feature = "crash-points"))]
fn interrupted(scenario: &str, writer: Hub, resumer: Hub, step: u64) -> bool {
    let context = format!("{scenario} {writer:?} {resumer:?} {step}");
    let profile = Profile::new(48);
    let mut expected = "dos";
    let (mut operation, mut argument) = ("upgrade", String::new());
    if scenario != "first" {
        profile.upgrade(writer);
        profile.write_older("tres");
        expected = "tres";
    }
    if scenario == "logged" {
        profile.write_published("publicado");
    }
    if scenario == "retire" {
        profile.upgrade(writer);
        let attempt = profile.receipt()["attempt"].clone();
        operation = "previous";
        argument = json!({ "kind": "retire", "attempt": attempt }).to_string();
    }
    let done = profile.try_step(writer, operation, &argument, step);
    if scenario == "retire" {
        // The memory is never at stake: the removal ends by itself or was not begun.
        let state = profile.result(resumer, "previous", r#"{"kind":"automatic"}"#);
        assert_eq!(state, Value::Null, "{context}");
        let has_begun = profile.receipt()["retired"] == true;
        assert_eq!(
            profile.file("memory.sqlite").exists(),
            !has_begun,
            "{context}"
        );
    }
    let outcome = profile.step(resumer, "upgrade", "");
    // 1.0.3 does not go on by itself when Linux cannot tell who has the new memory open.
    let is_stuck = cfg!(target_os = "linux")
        && resumer == Hub::Reference
        && outcome["error"] == "upgrade_proc_unavailable";
    if is_stuck {
        return done.is_none();
    }
    assert_eq!(outcome.get("error"), None, "{context}: {outcome}");
    assert_eq!(profile.title("memory-v1.sqlite"), expected, "{context}");
    for hub in [writer, resumer] {
        assert_eq!(profile.result(hub, "needs", ""), false, "{context}");
    }
    let receipt = profile.receipt();
    assert_eq!(receipt["published"], true, "{context}");
    if scenario == "logged" {
        let name = receipt["abandoned"][0]["name"].as_str().unwrap();
        assert_eq!(profile.title(name), "publicado", "{context}");
    }
    for name in ["replacing", "provisional", "deferred_backups"] {
        assert_eq!(receipt.get(name), None, "{context} {receipt}");
    }
    if scenario != "retire" {
        let backup = receipt["backup"].as_str().unwrap();
        assert!(
            profile.file(&format!("backups/{backup}.ahb")).exists(),
            "{context}"
        );
    }
    let left: Vec<String> = profile
        .names()
        .into_iter()
        .filter(|name| name.starts_with(".upgrade-ID/") || name.starts_with(".upgrade-receipt"))
        .collect();
    if resumer == Hub::Rust && writer == Hub::Rust {
        assert!(left.is_empty(), "{context} {left:?}");
    }
    done.is_none()
}
