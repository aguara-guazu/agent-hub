//! What 1.0.x leaves in the data folder: the lock of a running instance, what its page chose, what
//! Chromium wrote and its copies of the runtime.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod common;

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Scratch, repository};
use hub_desktop::legacy::{hold, keep_choices, release, remove_leftovers, running, seed_script};

/// A process of the test, ended with it even when an assertion fails.
struct Started(Child);

impl Drop for Started {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(command: &mut Command) -> Started {
    Started(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn link(state: &Path, name: &str, target: &str) {
    let path = state.join(name);
    let _ = fs::remove_file(&path);
    symlink(target, path).unwrap();
}

#[test]
fn tells_a_running_instance_from_what_one_left() {
    let scratch = Scratch::new();
    let state = &scratch.0;
    let executable = Path::new("/bin/sleep");
    assert!(!running(state, executable));

    let socket = PathBuf::from(format!(
        "/tmp/hd-{}",
        &uuid::Uuid::new_v4().to_string()[..8]
    ));
    let listener = UnixListener::bind(&socket).unwrap();
    link(state, "SingletonLock", "elsewhere-1");
    link(state, "SingletonSocket", socket.to_str().unwrap());
    assert!(running(state, executable));
    // The file stays and nothing answers it, as after a crash.
    drop(listener);
    assert!(!running(state, executable));
    fs::remove_file(&socket).unwrap();

    // Without the socket the process of the lock decides.
    let host = hub_gateway::platform::host_name();
    let other = start(Command::new("/bin/sleep").arg("30"));
    let pid = other.0.id();
    link(state, "SingletonLock", &format!("{host}-{pid}"));
    assert!(running(state, executable));
    assert!(!running(
        state,
        Path::new("/Applications/Other.app/Contents/MacOS/Agent Hub")
    ));
    link(state, "SingletonLock", &format!("elsewhere-{pid}"));
    assert!(!running(state, executable));
    link(state, "SingletonLock", &format!("{host}-{pid}"));
    drop(other);
    assert!(!running(state, executable));
    // This process is not the other instance, whatever the lock says.
    link(
        state,
        "SingletonLock",
        &format!("{host}-{}", std::process::id()),
    );
    assert!(!running(state, &std::env::current_exe().unwrap()));
    link(state, "SingletonLock", "without a process");
    assert!(!running(state, executable));
}

/// A folder of 1.0.x with the Local Storage that Electron wrote for `case`: `a` is a log with two
/// origins, `c` has tables too and a choice that was removed.
fn electron_folder(state: &Path, case: &str) {
    let folder = state.join("Local Storage/leveldb");
    fs::create_dir_all(&folder).unwrap();
    fs::write(state.join("Local State"), "{}").unwrap();
    let written = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/local-storage");
    for entry in fs::read_dir(written.join(case)).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), folder.join(entry.file_name())).unwrap();
    }
}

fn kept(state: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(state.join("interface-preferences.json")).unwrap()).unwrap()
}

#[test]
fn copies_the_choices_of_the_origin_written_last() {
    for (case, expected) in [
        (
            "a",
            serde_json::json!({ "agenthub.language": "en", "agenthub.theme": "light" }),
        ),
        ("c", serde_json::json!({ "agenthub.theme": "dark" })),
    ] {
        let scratch = Scratch::new();
        electron_folder(&scratch.0, case);
        keep_choices(&scratch.0).unwrap();
        assert_eq!(kept(&scratch.0), expected, "{case}");
        let script = seed_script(&scratch.0);
        assert!(!script.contains("token"), "{script}");
    }
}

#[test]
fn copies_the_choices_only_while_the_folder_is_of_electron() {
    let scratch = Scratch::new();
    let state = &scratch.0;
    keep_choices(state).unwrap();
    assert!(!state.join("interface-preferences.json").exists());

    // Without a Local Storage there is nothing to lose, and the copy says so.
    fs::write(state.join("Local State"), "{}").unwrap();
    keep_choices(state).unwrap();
    assert_eq!(kept(state), serde_json::json!({}));

    electron_folder(state, "a");
    keep_choices(state).unwrap();
    let first = kept(state);
    assert_ne!(first, serde_json::json!({}));
    // An update that was taken back, with other choices made meanwhile.
    fs::remove_dir_all(state.join("Local Storage")).unwrap();
    electron_folder(state, "c");
    keep_choices(state).unwrap();
    let later = kept(state);
    assert_ne!(later, first);

    // A removal that was cut leaves nothing to read, and the copy stays.
    let storage = state.join("Local Storage");
    fs::rename(storage.join("leveldb"), storage.join("removed")).unwrap();
    keep_choices(state).unwrap();
    assert_eq!(kept(state), later);
    remove_leftovers(state).unwrap();
    assert!(!storage.exists());
    keep_choices(state).unwrap();
    assert_eq!(kept(state), later);
}

#[test]
fn reads_the_choices_that_only_the_tables_hold() {
    let scratch = Scratch::new();
    electron_folder(&scratch.0, "c");
    // Without the log, what was written before the changes that it holds.
    fs::remove_file(scratch.0.join("Local Storage/leveldb/000014.log")).unwrap();
    keep_choices(&scratch.0).unwrap();
    assert_eq!(
        kept(&scratch.0),
        serde_json::json!({ "agenthub.language": "en", "agenthub.theme": "light" })
    );
}

#[test]
fn takes_the_last_write_of_a_record_that_was_split() {
    let scratch = Scratch::new();
    let folder = scratch.0.join("Local Storage/leveldb");
    fs::create_dir_all(&folder).unwrap();
    fs::write(scratch.0.join("Local State"), "{}").unwrap();
    // One batch from sequence 1 that writes the same key twice.
    let mut batch = [1_u64.to_le_bytes().to_vec(), 2_u32.to_le_bytes().to_vec()].concat();
    for value in ["dark", "light"] {
        let key = b"_http://127.0.0.1:47660\0\x01agenthub.theme";
        batch.extend([1, u8::try_from(key.len()).unwrap()]);
        batch.extend(key);
        batch.extend([u8::try_from(value.len()).unwrap() + 1, 1]);
        batch.extend(value.as_bytes());
    }
    // The record in its first and last part, as LevelDB leaves it across two blocks.
    let (first, last) = batch.split_at(batch.len() / 2);
    let mut log = Vec::new();
    for (kind, part) in [(2, first), (4, last)] {
        log.extend([0; 4]);
        log.extend(u16::try_from(part.len()).unwrap().to_le_bytes());
        log.push(kind);
        log.extend(part);
    }
    fs::write(folder.join("000001.log"), log).unwrap();
    keep_choices(&scratch.0).unwrap();
    assert_eq!(
        kept(&scratch.0),
        serde_json::json!({ "agenthub.theme": "light" })
    );
}

#[test]
fn gives_the_page_only_the_values_that_1_0_x_writes() {
    let scratch = Scratch::new();
    let stored = serde_json::json!({
        "agenthub.theme": "\"}); alert(1) //",
        "agenthub.language": "fr",
        "agenthub.token": "not-a-token",
    });
    fs::write(
        scratch.0.join("interface-preferences.json"),
        stored.to_string(),
    )
    .unwrap();
    let script = seed_script(&scratch.0);
    assert!(script.contains("const choices = {}\n"), "{script}");
}

#[test]
fn a_log_cut_short_gives_what_it_had_and_a_broken_table_gives_nothing() {
    let scratch = Scratch::new();
    let state = &scratch.0;
    electron_folder(state, "a");
    let log = state.join("Local Storage/leveldb/000003.log");
    let written = fs::read(&log).unwrap();
    fs::write(&log, &written[..written.len() - 40]).unwrap();
    keep_choices(state).unwrap();
    assert!(kept(state).is_object());

    fs::remove_file(state.join("interface-preferences.json")).unwrap();
    let table = state.join("Local Storage/leveldb/000099.ldb");
    fs::write(&table, [0_u8; 100]).unwrap();
    assert!(keep_choices(state).is_err());
    assert!(!state.join("interface-preferences.json").exists());
    // Without the copy the state of Chromium stays.
    assert_eq!(remove_leftovers(state).unwrap(), Vec::<&str>::new());
}

#[test]
fn removes_the_state_of_chromium_once_the_choices_are_copied() {
    let scratch = Scratch::new();
    let (state, outside) = (scratch.0.join("state"), scratch.0.join("outside"));
    electron_folder(&state, "a");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("theirs"), "x").unwrap();
    for folder in [
        "Cache",
        "Session Storage",
        "compile-cache/1.0.3",
        "Network",
        "memory",
        "backups",
        "recordings",
        "runtime/bin",
        "snapshots",
    ] {
        fs::create_dir_all(state.join(folder)).unwrap();
    }
    for file in [
        "Cookies",
        "Cookies-journal",
        "DIPS",
        "DIPS-shm",
        "DIPS-wal",
        "Preferences",
        "Trust Tokens",
        "agents.json",
        "hub.db",
        "hub.db-wal",
    ] {
        fs::write(state.join(file), "x").unwrap();
    }
    // A link and a folder with the name of something of Chromium are not one.
    symlink(outside.join("theirs"), state.join("Trust Tokens-journal")).unwrap();
    fs::create_dir(state.join("Network Persistent State")).unwrap();
    symlink(&outside, state.join("Shared Dictionary")).unwrap();

    // What an import that did not finish left, next to what the person has.
    let memory = state.join("memory");
    fs::create_dir_all(memory.join(".legacy-import-Ab3dEf/rollback")).unwrap();
    fs::create_dir(memory.join(".legacy-import-a.b")).unwrap();
    fs::create_dir(memory.join(".legacy-import-")).unwrap();
    symlink(&outside, memory.join(".legacy-import-Link01")).unwrap();
    for file in [
        "memory-v1.sqlite",
        ".legacy-import-Ab3dEf/rollback/x",
        ".legacy-import-file",
        ".legacy-import-journal.json",
    ] {
        fs::write(memory.join(file), "x").unwrap();
    }

    keep_choices(&state).unwrap();
    remove_leftovers(&state).unwrap();
    let names = |folder: &Path| {
        let mut names: Vec<String> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        names(&memory),
        [
            ".legacy-import-",
            ".legacy-import-Link01",
            ".legacy-import-a.b",
            ".legacy-import-file",
            "memory-v1.sqlite"
        ]
    );
    assert_eq!(
        names(&state),
        [
            "Network",
            "Network Persistent State",
            "Shared Dictionary",
            "Trust Tokens-journal",
            "agents.json",
            "backups",
            "hub.db",
            "hub.db-wal",
            "interface-preferences.json",
            "memory",
            "recordings",
            "runtime",
            "snapshots"
        ]
    );
    assert!(outside.join("theirs").exists());
    // Nothing tells anymore that the folder was of Electron.
    assert_eq!(remove_leftovers(&state).unwrap(), Vec::<&str>::new());
}

#[test]
fn the_page_takes_each_copy_once_and_keeps_its_own() {
    let scratch = Scratch::new();
    assert_eq!(seed_script(&scratch.0), "");
    electron_folder(&scratch.0, "a");
    keep_choices(&scratch.0).unwrap();
    let first = seed_script(&scratch.0);
    let stored = serde_json::json!({ "agenthub.theme": "light" });
    fs::write(
        scratch.0.join("interface-preferences.json"),
        stored.to_string(),
    )
    .unwrap();
    let page = r#"
const stored = new Map([["agenthub.theme", "dark"]])
globalThis.localStorage = {
  getItem: key => stored.get(key) ?? null,
  setItem: (key, value) => stored.set(key, String(value)),
  removeItem: key => stored.delete(key),
}
// The window joins the seed with the script of the bridge, which starts with a parenthesis.
const seed = script => eval(script + "\n(() => { globalThis.bridged = (globalThis.bridged ?? 0) + 1 })()")
const seen = () => { const { "agenthub.imported": taken, ...own } = Object.fromEntries(stored); return [own, JSON.parse(taken)] }
const [, first, later] = process.argv
seed(first)
const given = seen()
stored.delete("agenthub.language")
seed(first)
const kept = seen()
stored.set("agenthub.language", "es")
seed(later)
console.log(JSON.stringify([given, kept, seen(), globalThis.bridged]))
"#;
    let run = Command::new("node")
        .args(["-e", page, &first, &seed_script(&scratch.0)])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let pages: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(
        pages,
        serde_json::json!([
            [
                { "agenthub.theme": "dark", "agenthub.language": "en" },
                { "agenthub.theme": "light", "agenthub.language": "en" },
            ],
            [
                { "agenthub.theme": "dark" },
                { "agenthub.theme": "light", "agenthub.language": "en" },
            ],
            [{ "agenthub.theme": "light" }, { "agenthub.theme": "light" }],
            3,
        ])
    );
}

/// What the second start of Chromium does with the links: the cookies, the connection and the
/// message; gives the reply.
fn second_start(state: &Path, message: &[u8]) -> String {
    let socket = fs::read_link(state.join("SingletonSocket")).unwrap();
    assert_eq!(
        fs::read_link(state.join("SingletonCookie")).unwrap(),
        fs::read_link(socket.parent().unwrap().join("SingletonCookie")).unwrap()
    );
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.write_all(message).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

#[test]
fn answers_the_second_starts_of_1_0_x_while_it_stays() {
    let scratch = Scratch::new();
    let state = scratch.0.join("state");
    // What an instance that was killed leaves.
    fs::create_dir_all(&state).unwrap();
    link(&state, "SingletonLock", "elsewhere-1");
    link(&state, "SingletonSocket", "/tmp/gone/SingletonSocket");
    link(&state, "SingletonCookie", "1");

    let staying = Arc::new(AtomicBool::new(true));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (stays, heard) = (staying.clone(), asked.clone());
    hold(&state, move |arguments| {
        heard.lock().unwrap().push(arguments.join(" "));
        stays.load(Ordering::SeqCst)
    })
    .unwrap();
    let lock = fs::read_link(state.join("SingletonLock")).unwrap();
    assert!(
        lock.to_str()
            .unwrap()
            .ends_with(&format!("-{}", std::process::id()))
    );
    let folder = fs::read_link(state.join("SingletonSocket")).unwrap();
    let folder = folder.parent().unwrap().to_owned();
    let permissions = fs::metadata(&folder).unwrap().permissions();
    assert_eq!(permissions.mode() & 0o777, 0o700);

    assert_eq!(second_start(&state, b"START\x00/\x001\x00app"), "ACK");
    staying.store(false, Ordering::SeqCst);
    assert_eq!(second_start(&state, b"START\x00/\x001\x00app"), "SHUTDOWN");
    // A connection that only looks, and what is not a start, get nothing.
    assert_eq!(second_start(&state, b""), "");
    assert_eq!(second_start(&state, b"STOP\0"), "");
    assert_eq!(*asked.lock().unwrap(), ["1 app", "1 app"]);

    // The next holder takes the folder of this one with it.
    hold(&state, |_| true).unwrap();
    assert!(!folder.exists());
    assert_eq!(second_start(&state, b"START\x00/\x001\x00app"), "ACK");
    let last = fs::read_link(state.join("SingletonSocket")).unwrap();
    // The app that starts again does not find itself, and it does not open the door of another one.
    let program = std::env::current_exe().unwrap();
    assert!(running(&state, &program));
    release(&state);
    assert!(!running(&state, &program));
    link(&state, "SingletonLock", "elsewhere-1");
    release(&state);
    assert!(fs::read_link(state.join("SingletonLock")).is_ok());
    fs::remove_dir_all(last.parent().unwrap()).unwrap();
}

/// A packaged 1.0.x asks for this lock before anything else.
#[test]
#[ignore = "starts Electron, which a computer without a graphic session cannot"]
fn a_real_electron_ends_over_a_folder_that_is_held() {
    let scratch = Scratch::new();
    let (state, home) = (scratch.0.join("state"), scratch.0.join("home"));
    fs::create_dir_all(&home).unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let counts = asked.clone();
    hold(&state, move |arguments| {
        assert!(arguments.iter().any(|argument| argument == "--hidden"));
        counts.fetch_add(1, Ordering::SeqCst);
        true
    })
    .unwrap();
    let script = scratch.0.join("probe.js");
    fs::write(
        &script,
        "const { app } = require('electron')\n\
         app.setPath('userData', process.argv[2])\n\
         app.dock?.hide()\n\
         app.exit(app.requestSingleInstanceLock() ? 4 : 3)\n",
    )
    .unwrap();
    let electron =
        repository().join("node_modules/electron/dist/Electron.app/Contents/MacOS/Electron");
    let mut app = start(
        Command::new(electron)
            .arg(&script)
            .arg(&state)
            .arg("--use-mock-keychain")
            .arg("--hidden")
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin"),
    );
    let limit = Instant::now() + Duration::from_secs(60);
    let mut ended = None;
    while ended.is_none() && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(100));
        ended = app.0.try_wait().unwrap();
    }
    assert_eq!(ended.and_then(|status| status.code()), Some(3));
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let socket = fs::read_link(state.join("SingletonSocket")).unwrap();
    fs::remove_dir_all(socket.parent().unwrap()).unwrap();
}

#[test]
fn removes_only_the_caches_of_a_folder_that_electron_used() {
    let scratch = Scratch::new();
    let (state, outside) = (scratch.0.join("state"), scratch.0.join("outside"));
    for folder in [
        "Cache/Cache_Data",
        "Code Cache/js",
        "Local Storage",
        "memory",
        "backups",
        "runtime",
    ] {
        fs::create_dir_all(state.join(folder)).unwrap();
    }
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("theirs"), "x").unwrap();
    fs::write(state.join("Cache/Cache_Data/index"), "x").unwrap();
    // A link and a file with the name of a cache are not one.
    symlink(&outside, state.join("GPUCache")).unwrap();
    fs::write(state.join("DawnCache"), "x").unwrap();
    symlink(&outside, state.join("Code Cache/out")).unwrap();

    assert_eq!(remove_leftovers(&state).unwrap(), Vec::<&str>::new());
    symlink(outside.join("theirs"), state.join("Local State")).unwrap();
    assert_eq!(remove_leftovers(&state).unwrap(), Vec::<&str>::new());
    fs::remove_file(state.join("Local State")).unwrap();
    fs::write(state.join("Local State"), "{}").unwrap();

    assert_eq!(remove_leftovers(&state).unwrap(), ["Cache", "Code Cache"]);
    let mut left: Vec<String> = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "DawnCache",
            "GPUCache",
            "Local State",
            "Local Storage",
            "backups",
            "memory",
            "runtime"
        ]
    );
    assert!(outside.join("theirs").exists());
}

#[cfg(target_os = "macos")]
/// A copy of a version as `ensure` leaves it, of the Electron app or not.
fn copy(versions: &Path, version: &str, electron: bool, own: bool) {
    use std::os::unix::fs::MetadataExt as _;

    let folder = versions.join(version);
    let contents = folder.join("Agent Hub.app/Contents");
    fs::create_dir_all(contents.join("MacOS")).unwrap();
    if electron {
        fs::create_dir_all(contents.join("Frameworks/Electron Framework.framework")).unwrap();
    }
    if own {
        let found = fs::symlink_metadata(&folder).unwrap();
        let owner = format!(
            r#"{{"dev":"{}","ino":"{}","version":"{version}"}}"#,
            found.dev(),
            found.ino()
        );
        fs::write(folder.join(".runtime-owner"), owner).unwrap();
    }
}

/// Only macOS has copies of the runtime.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn drops_the_copies_of_electron_that_nothing_uses() {
    use hub_desktop::command::System;
    use hub_desktop::gateway_runtime::{Collect, collect, collect_without_electron};

    let scratch = Scratch::new();
    let root = scratch.0.join("runtime");
    let versions = root.join("versions");
    fs::create_dir_all(&versions).unwrap();
    for (version, electron, own) in [
        ("1.0.1", true, false),
        ("1.0.2", true, true),
        ("1.0.3", true, true),
        ("1.0.4", true, true),
        ("1.1.0", false, true),
        ("1.1.5", false, true),
        ("1.2.0", false, true),
    ] {
        copy(&versions, version, electron, own);
    }
    // A link to a copy of Electron that is not under the runtime.
    copy(&scratch.0, "outside", true, false);
    symlink(scratch.0.join("outside"), versions.join("1.0.0")).unwrap();
    fs::write(
        root.join("state.json"),
        r#"{"current":"1.2.0","previous":"1.0.3"}"#,
    )
    .unwrap();
    symlink(versions.join("1.2.0"), root.join("current")).unwrap();
    // One in use: a process has a file of it open.
    let held = versions.join("1.0.4/Agent Hub.app/Contents/MacOS/held");
    fs::write(&held, "x").unwrap();
    let holder = start(Command::new("/usr/bin/tail").arg("-f").arg(&held));
    tokio::time::sleep(Duration::from_millis(500)).await;

    let keep = vec!["1.0.2".to_owned(), "1.1.5".to_owned()];
    let wanted = || Collect {
        state_dir: &scratch.0,
        startup: true,
        keep: &keep,
        runner: &System,
    };
    // Without the cleanup the kept and the previous one stay.
    assert_eq!(collect(wanted()).await.unwrap(), ["1.1.0"]);
    assert_eq!(
        collect_without_electron(wanted()).await.unwrap(),
        ["1.0.2", "1.0.3"]
    );
    drop(holder);
    assert_eq!(collect_without_electron(wanted()).await.unwrap(), ["1.0.4"]);
    for stays in ["1.0.0", "1.0.1", "1.1.5", "1.2.0"] {
        assert!(versions.join(stays).exists(), "{stays}");
    }
    assert!(scratch.0.join("outside/Agent Hub.app").exists());

    // The copy in force is never dropped, of Electron as it is.
    copy(&versions, "1.3.0", true, true);
    fs::write(
        root.join("state.json"),
        r#"{"current":"1.3.0","previous":"1.2.0"}"#,
    )
    .unwrap();
    fs::remove_file(root.join("current")).unwrap();
    symlink(versions.join("1.3.0"), root.join("current")).unwrap();
    let none = Vec::<String>::new();
    assert_eq!(collect_without_electron(wanted()).await.unwrap(), none);
    assert!(versions.join("1.3.0").exists());
}

/// The lock of a real Electron, the one of the repository, over a folder of the test.
#[test]
#[ignore = "starts Electron, which a computer without a graphic session cannot"]
fn sees_the_lock_of_a_real_electron() {
    let scratch = Scratch::new();
    let (state, home) = (scratch.0.join("state"), scratch.0.join("home"));
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&home).unwrap();
    let script = scratch.0.join("probe.js");
    fs::write(
        &script,
        "const { app } = require('electron')\n\
         app.setPath('userData', process.argv[2])\n\
         app.dock?.hide()\n\
         if (!app.requestSingleInstanceLock()) app.exit(3)\n",
    )
    .unwrap();
    let electron =
        repository().join("node_modules/electron/dist/Electron.app/Contents/MacOS/Electron");
    let app = start(
        Command::new(&electron)
            .arg(&script)
            .arg(&state)
            .arg("--use-mock-keychain")
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin"),
    );
    let limit = Instant::now() + Duration::from_secs(30);
    while !running(&state, &electron) && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(100));
    }
    let seen = running(&state, &electron);
    drop(app);
    assert!(seen);
    // Killed, it leaves its links behind.
    assert!(fs::read_link(state.join("SingletonLock")).is_ok());
    assert!(!running(&state, &electron));
}
