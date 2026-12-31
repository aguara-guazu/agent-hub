//! What the tests of this crate share.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use hub_fleet::fleet::own_environment;
use hub_fleet::launch::{Environment, Launcher};
use regress::Regex;
use serde_json::{Value, json};

pub fn joined(parts: impl IntoIterator<Item = Value>) -> Value {
    let parts = parts.into_iter();
    Value::Array(
        parts
            .flat_map(|part| part.as_array().unwrap().clone())
            .collect(),
    )
}

/// A folder as it is written inside a JSON text.
pub fn in_json(path: &Path) -> String {
    let text = Value::from(path.to_str().unwrap()).to_string();
    text[1..text.len() - 1].to_owned()
}

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

pub fn environment(folder: &Path, side: &str) -> Environment {
    let mut environment: Environment = own_environment().collect();
    let name = environment
        .keys()
        .find(|name| name.eq_ignore_ascii_case("PATH"));
    let name = name.unwrap().clone();
    let folders = std::env::split_paths(&environment[&name]);
    let folders = std::env::join_paths([folder.join("bin")].into_iter().chain(folders));
    environment.insert(name, folders.unwrap());
    environment.insert("AGENTHUB_JWT_SECRET".into(), "not for them".into());
    environment.insert("ORCA_WORKTREE_ID".into(), "not for them".into());
    environment.insert("CLAUDECODE".into(), "1".into());
    environment.insert("FAKE_STEPS".into(), folder.join("steps.json").into());
    environment.insert("FAKE_LOG".into(), folder.join(format!("{side}.log")).into());
    environment
}

/// Without what changes each time: ids by the order in which they come up, and no times.
pub fn plain(value: &Value) -> Value {
    fn walk(value: &mut Value, known: &mut HashMap<String, String>, id: &Regex, time: &Regex) {
        match value {
            Value::String(text) => {
                *text = time.replace_all(text, "TIME");
                while let Some(at) = id.find(text).map(|found| found.range()) {
                    let next = format!("ID{}", known.len() + 1);
                    let named = known.entry(text[at.clone()].to_owned()).or_insert(next);
                    text.replace_range(at, named);
                }
            }
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| walk(item, known, id, time)),
            Value::Object(fields) => {
                fields.remove("process_started");
                for name in ["pid", "generation"] {
                    if fields.get(name).is_some_and(|value| !value.is_null()) {
                        fields.insert(name.into(), name.into());
                    }
                }
                fields.sort_keys();
                fields
                    .values_mut()
                    .for_each(|item| walk(item, known, id, time));
            }
            _ => (),
        }
    }
    let id = Regex::new("[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap();
    let time = Regex::new(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z").unwrap();
    let mut value = value.clone();
    walk(&mut value, &mut HashMap::new(), &id, &time);
    value
}

pub fn heard(folder: &Path, side: &str) -> Value {
    let log = fs::read_to_string(folder.join(format!("{side}.log"))).unwrap_or_default();
    let mut lines: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut notes = lines.clone();
    lines.retain(|line| line["started"].is_string() || line["heard"].is_object());
    // They are told right before it is ended, and Windows does that at once.
    lines.retain(|line| {
        let told = &line["heard"];
        cfg!(unix)
            || told["error"]["code"] != -32601
                && !told["result"]["outcome"].is_object()
                && told["response"]["subtype"] != "error"
    });
    notes.retain(|line| line["asked"].is_string());
    json!([lines, notes])
}

/// Windows ends a program at once, and what it was told last may be missing in one of the two.
/// Only the answers to what it asked, at the end, are left out.
pub fn without_the_last(ours: &mut Value, theirs: &mut Value) {
    let (Some(ours), Some(theirs)) = (ours[0].as_array_mut(), theirs[0].as_array_mut()) else {
        return;
    };
    let least = ours.len().min(theirs.len());
    let answers = |line: &Value| {
        let told = &line["heard"];
        told["error"].is_object() || told["result"].is_object() || told["response"].is_object()
    };
    for lines in [ours, theirs] {
        if lines.iter().skip(least).all(answers) {
            lines.truncate(least);
        }
    }
}

/// The first place in which they are not the same.
pub fn difference(ours: &Value, theirs: &Value, at: &str) -> Option<String> {
    let both = match (ours, theirs) {
        (Value::Object(one), Value::Object(other)) => {
            let names: BTreeSet<&String> = one.keys().chain(other.keys()).collect();
            names
                .into_iter()
                .map(|name| (name.clone(), &ours[name], &theirs[name]))
                .collect::<Vec<_>>()
        }
        (Value::Array(one), Value::Array(other)) => (0..one.len().max(other.len()))
            .map(|item| {
                (
                    item.to_string(),
                    one.get(item).unwrap_or(&Value::Null),
                    other.get(item).unwrap_or(&Value::Null),
                )
            })
            .collect(),
        _ => {
            return (ours != theirs).then(|| format!("{at}\n    ours: {ours}\n  theirs: {theirs}"));
        }
    };
    both.into_iter()
        .find_map(|(name, one, other)| difference(one, other, &format!("{at}/{name}")))
}

/// The programs of the workers and a folder for them.
pub fn prepare(folder: &Path) {
    fs::create_dir_all(folder.join("bin")).unwrap();
    fs::create_dir_all(folder.join("work")).unwrap();
    for program in ["claude", "codex", "kiro-cli"] {
        let script = fixtures().join("program.mjs");
        let script = script.display();
        let file = folder.join("bin").join(program);
        #[cfg(windows)]
        {
            let text = format!("@node \"{script}\" {program} %*\r\n");
            fs::write(file.with_extension("cmd"), text).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let text = format!("#!/bin/sh\nexec node '{script}' {program} \"$@\"\n");
            fs::write(&file, text).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

pub fn launcher() -> Launcher {
    Launcher {
        host: vec![env!("CARGO_BIN_EXE_hub-fleet-host").into()],
    }
}

/// Of the programs that were started, and of those that they started.
pub fn processes(folder: &Path, side: &str) -> Vec<i32> {
    let log = fs::read_to_string(folder.join(format!("{side}.log"))).unwrap_or_default();
    let lines = log
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok());
    let processes = lines.flat_map(|line| [line["pid"].as_i64(), line["child"].as_i64()]);
    processes.flatten().map(|process| process as i32).collect()
}

#[cfg(unix)]
pub fn end(process: i32) {
    let process = rustix::process::Pid::from_raw(process).unwrap();
    rustix::process::kill_process(process, rustix::process::Signal::KILL).unwrap();
}

#[cfg(windows)]
pub fn end(process: i32) {
    let mut end = std::process::Command::new("taskkill");
    let end = end.args(["/F", "/PID", &process.to_string()]).output();
    assert!(end.unwrap().status.success());
}

#[cfg(unix)]
pub fn is_there(process: i32) -> bool {
    let process = rustix::process::Pid::from_raw(process).unwrap();
    rustix::process::test_kill_process(process).is_ok()
}

#[cfg(windows)]
pub fn is_there(process: i32) -> bool {
    let mut list = std::process::Command::new("tasklist");
    let list = list
        .args(["/NH", "/FI", &format!("PID eq {process}")])
        .output();
    String::from_utf8_lossy(&list.unwrap().stdout).contains(&process.to_string())
}
