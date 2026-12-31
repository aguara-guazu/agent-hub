//! What 1.0.x leaves in the data folder: the lock of a running instance, its caches and its
//! copies of the runtime.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Scratch, repository};
use hub_desktop::legacy::{remove_caches, running};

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

    assert_eq!(remove_caches(&state).unwrap(), Vec::<&str>::new());
    symlink(outside.join("theirs"), state.join("Local State")).unwrap();
    assert_eq!(remove_caches(&state).unwrap(), Vec::<&str>::new());
    fs::remove_file(state.join("Local State")).unwrap();
    fs::write(state.join("Local State"), "{}").unwrap();

    assert_eq!(remove_caches(&state).unwrap(), ["Cache", "Code Cache"]);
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
