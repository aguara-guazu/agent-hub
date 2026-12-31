//! The registry of recordings with this crate and with 1.0.3, each on a memory of its own. Needs
//! `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{AllOn, context, fixtures, reference};
use hub_js::{JsValue, stringify};
use hub_memory::Signals;
use hub_memory::error::Error;
use hub_memory::sql::{jsons, read, write};
use hub_memory::store::Store;
use hub_memory::transcriptions::recordings::{self, RecordingSettings, SETTINGS_PATCH};
use serde_json::{Value, json};

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

fn plain(value: &JsValue) -> Value {
    serde_json::from_str(&stringify(value)).unwrap()
}

#[cfg(unix)]
fn mode(path: &Path, bits: u32) -> std::io::Result<()> {
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(bits))
}

/// There it only fails when nothing has that name.
#[cfg(not(unix))]
fn mode(path: &Path, _: u32) -> std::io::Result<()> {
    fs::metadata(path).map(drop)
}

async fn run(store: &Store, root: &Path, name: &str, args: &[Value]) -> Result<Value, Error> {
    let text = |index: usize| args[index].as_str().unwrap().to_owned();
    let memory = root.join("memory");
    Ok(match name {
        "directory" => {
            let path = root.join("in").join(text(0));
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("meta.json"), text(1)).unwrap();
            for (file, content) in args[2].as_object().unwrap() {
                fs::write(path.join(file), content.as_str().unwrap()).unwrap();
            }
            Value::Null
        }
        "extra" => {
            fs::write(root.join("in").join(text(0)).join(text(1)), "x").unwrap();
            Value::Null
        }
        "register" => {
            let request = (!args[0].is_null()).then(|| args[0].clone());
            plain(&recordings::register(store, request).await?)
        }
        "list" => plain(&store.read(recordings::list).await?),
        "delete" => plain(&recordings::delete_audio(store, &text(0)).await?),
        "sweep" => json!(recordings::sweep(store).await?),
        "settings" => plain(&store.read(RecordingSettings::load).await?.to_js()),
        "save" => {
            let patch = hub_contracts::parse::<Value>(&SETTINGS_PATCH, Some(&args[0]))?;
            let saved = store.change(move |sql| RecordingSettings::save(sql, &patch));
            plain(&saved.await?.to_js())
        }
        "jobs" | "patch" => {
            let (query, param) = match name {
                "jobs" => ("UPDATE jobs SET state=$1".to_owned(), text(0)),
                _ => (
                    format!("UPDATE recordings SET {} WHERE id=$1", text(1)),
                    text(0),
                ),
            };
            write(&store.context.db, move |sql| {
                sql.query(&query, &[param.into()])?;
                Ok(())
            })
            .await?;
            Value::Null
        }
        "lock" | "unlock" => {
            let bits = if name == "lock" { 0o500 } else { 0o700 };
            mode(&memory.join("recordings").join(text(0)), bits)?;
            Value::Null
        }
        other => panic!("unknown step {other}"),
    })
}

fn files(path: &Path, shown: &str, out: &mut Vec<Value>) {
    let mut names: Vec<String> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    for name in names {
        if name.contains(".sqlite") || name == "logs" || name.contains("lock") {
            continue;
        }
        let inner = path.join(&name);
        let found = fs::symlink_metadata(&inner).unwrap();
        let label = format!("{shown}/{name}");
        #[cfg(unix)]
        let bits = std::os::unix::fs::PermissionsExt::mode(&found.permissions()) & 0o777;
        // What Node tells there of a file that can be written.
        #[cfg(not(unix))]
        let bits = 0o666;
        let content = (!found.is_dir()).then(|| fs::read_to_string(&inner).unwrap());
        out.push(json!([label, format!("{bits:o}"), content]));
        if found.is_dir() {
            files(&inner, &label, out);
        }
    }
}

/// The folder of the side and the instants of the run, which only keep how many days away they are.
fn masked(value: &Value, root: &Path) -> Value {
    let now = hub_memory::Clock::now_ms(&hub_memory::SystemClock);
    match value {
        Value::String(text) => {
            let text = text.replace(root.to_str().unwrap(), "$ROOT");
            match hub_js::parse_date(&text) {
                Some(at)
                    if text.len() >= 20
                        && text.as_bytes()[4] == b'-'
                        && !text.starts_with("2025")
                        && !text.starts_with("2099") =>
                {
                    let days = (at - now + 43_200_000).div_euclid(86_400_000);
                    json!(format!("<now+{days}d>"))
                }
                _ => json!(text),
            }
        }
        Value::Array(items) => items.iter().map(|item| masked(item, root)).collect(),
        Value::Object(entries) => entries
            .iter()
            .map(|(key, item)| (key.clone(), masked(item, root)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// `$ROOT` is replaced in the values: a Windows path inside serialized JSON needs escaping.
fn rooted(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => json!(text.replace("$ROOT", root)),
        Value::Array(items) => items.iter().map(|item| rooted(item, root)).collect(),
        Value::Object(entries) => entries
            .iter()
            .map(|(key, item)| (key.replace("$ROOT", root), rooted(item, root)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_steps_leave_the_same_recordings_as_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-recordings-{}", uuid::Uuid::new_v4()));
    let (ours, theirs) = (base.join("ours"), base.join("theirs"));
    for side in [&ours, &theirs] {
        fs::create_dir_all(side.join("memory")).unwrap();
    }
    // The references compare real paths.
    // Windows answers with the verbatim prefix, under which `/` does not separate names.
    let real = |side: &Path| {
        let real = side.canonicalize().unwrap();
        PathBuf::from(real.to_str().unwrap().trim_start_matches(r"\\?\"))
    };
    let (ours, theirs) = (real(&ours), real(&theirs));
    let file = fixtures().join("recordings-steps.json");
    let steps: Vec<Value> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let expected = reference("recordings-reference.mjs", &[&theirs, &file]);
    let expected: Value = serde_json::from_slice(&expected).unwrap();

    let store = Store::new(context(
        &ours.join("memory"),
        Arc::new(AllOn),
        Arc::new(Quiet),
    ));
    let mut different = Vec::new();
    for (at, step) in steps.iter().enumerate() {
        let name = step[0].as_str().unwrap();
        let root = ours.to_str().unwrap();
        let args = step.as_array().unwrap()[1..].iter();
        let args: Vec<Value> = args.map(|value| rooted(value, root)).collect();
        let answer = match run(&store, &ours, name, &args).await {
            Ok(answer) => answer,
            Err(Error::Refused(error)) => json!({ "refused": [error.status, error.message] }),
            Err(_) => json!({ "refused": "other" }),
        };
        let here = masked(&answer, &ours);
        let there = masked(&expected["answers"][at], &theirs);
        if here != there {
            different.push(format!("step {at} {name}\n  here  {here}\n  1.0.3 {there}"));
        }
    }
    let tables = read(&store.context.db, |sql| {
        let rows = |query: &str| jsons(&sql.query(query, &[])?);
        Ok([
            ("recordings", rows("SELECT * FROM recordings ORDER BY id")?),
            (
                "jobs",
                rows("SELECT kind,payload,dedupe_key,state FROM jobs ORDER BY dedupe_key,state")?,
            ),
            (
                "settings",
                rows("SELECT key,value FROM settings WHERE key='recording'")?,
            ),
        ])
    });
    for (name, rows) in tables.await.unwrap() {
        let here = masked(&plain(&rows), &ours);
        let there = masked(&expected["tables"][name], &theirs);
        if here != there {
            different.push(format!("{name}\n  here  {here}\n  1.0.3 {there}"));
        }
    }
    let mut here = Vec::new();
    files(&ours.join("memory/recordings"), "recordings", &mut here);
    files(&ours.join("in"), "in", &mut here);
    if Value::from(here.clone()) != expected["files"] {
        different.push(format!(
            "files\n  here  {}\n  1.0.3 {}",
            Value::from(here),
            expected["files"]
        ));
    }
    assert!(different.is_empty(), "{}", different.join("\n"));
    // Windows does not remove a file that is open.
    store.context.db.close();
    fs::remove_dir_all(base).unwrap();
}
