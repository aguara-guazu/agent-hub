//! The app that opens: its page, the bridge with it, the restart of the core and the end. With the
//! programs of the core and of the daemon next to it, data of its own and no network but loopback.

#![allow(clippy::unwrap_used)]

use std::ffi::OsString;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        // What a run that did not end left is read afterwards.
        if !self.0.join(STALLED).exists() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// What a run kept, for a computer that is thrown away. Of each stack, its first lines.
fn stalled_told(kept: &Path) -> String {
    let mut names: Vec<PathBuf> = std::fs::read_dir(kept)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    names.sort();
    let told = names.iter().map(|path| {
        let text = String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
        let lines: Vec<&str> = text.lines().take(120).collect();
        format!("== {}\n{}", path.display(), lines.join("\n"))
    });
    told.collect::<Vec<_>>().join("\n")
}

/// Where a run that did not end in time keeps what it was doing.
const STALLED: &str = "stalled";

/// The stacks of the programs of a run, their processes, the log of the app and the steps of the
/// page, taken while they still run.
fn keep_stalled(folder: &Path, app: u32) {
    let kept = folder.join(STALLED);
    std::fs::create_dir_all(&kept).unwrap();
    let moment = || {
        let gone = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        gone.unwrap_or_default().as_millis()
    };
    // Before the stacks, which take long on a loaded computer and while the run goes on.
    let began = moment();
    let _ = std::fs::copy(
        folder.join("data/logs/core.log"),
        kept.join("app-before.log"),
    );
    let _ = std::fs::copy(folder.join("probe.stage"), kept.join("page-before.txt"));
    let _ = std::fs::copy(folder.join("probe.json"), kept.join("answers-before.json"));
    let listed = Command::new("ps")
        .args(["-axo", "pid=,ppid=,stat=,etime=,%cpu=,command="])
        .output();
    let listed = listed.map(|it| String::from_utf8_lossy(&it.stdout).into_owned());
    let listed = listed.unwrap_or_default();
    let own = folder.to_string_lossy();
    let ours: Vec<&str> = listed
        .lines()
        .filter(|line| {
            let mut ids = line.split_whitespace().map(str::parse::<u32>);
            let (pid, parent) = (ids.next(), ids.next());
            line.contains(own.as_ref()) || pid == Some(Ok(app)) || parent == Some(Ok(app))
        })
        .collect();
    std::fs::write(kept.join("ps.txt"), ours.join("\n")).unwrap();
    #[cfg(target_os = "macos")]
    for line in &ours {
        let Some(pid) = line.split_whitespace().next() else {
            continue;
        };
        let file = kept.join(format!("sample-{pid}.txt"));
        let _ = Command::new("/usr/bin/sample")
            .args([pid, "3", "-file"])
            .arg(file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = std::fs::copy(folder.join("data/logs/core.log"), kept.join("app.log"));
    let _ = std::fs::copy(folder.join("probe.stage"), kept.join("page.txt"));
    let _ = std::fs::copy(folder.join("probe.json"), kept.join("answers.json"));
    let moments = format!("began {began}\nended {}\n", moment());
    std::fs::write(kept.join("when.txt"), moments).unwrap();
}

/// On the computer of a person nothing of its home nor of its programs is reached. `ps` changes of
/// user, which no process in a sandbox may do, and the end of the app asks it about the core.
#[cfg(target_os = "macos")]
fn shut(program: &Path, repository: &Path) -> Command {
    let home = std::env::var("HOME").unwrap();
    let readable = ["frontend/dist", "packaging/assets"]
        .map(|folder| format!("(subpath \"{}\")", repository.join(folder).display()));
    let profile = format!(
        "(version 1)(allow default)(deny network*)\
         (allow network* (local ip \"localhost:*\") (local unix-socket) (remote unix-socket))\
         (allow network-outbound (remote ip \"localhost:*\"))\
         (deny file-read* file-write* (subpath \"{home}\"))\
         (allow file-read* {})\
         (deny process-exec* (subpath \"/opt/homebrew\") (subpath \"/usr/local\"))\
         (allow process-exec (with no-sandbox) (literal \"/bin/ps\"))",
        readable.join(" ")
    );
    let mut shut = Command::new("/usr/bin/sandbox-exec");
    shut.arg("-p").arg(profile).arg(program);
    shut
}

#[cfg(not(target_os = "macos"))]
fn shut(program: &Path, _: &Path) -> Command {
    Command::new(program)
}

#[cfg(unix)]
fn stand_in(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::write(path, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The listener is closed on return: the core takes the port.
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// The app with the arguments, and how it ended.
fn run(folder: &Path, probe: &Path, arguments: &[&str]) -> Option<i32> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let repository = std::fs::canonicalize(repository).unwrap();
    let app = Path::new(env!("CARGO_BIN_EXE_agent-hub"));
    let programs = folder.join("programs");
    let temporary = folder.join("tmp");
    let tools = folder.join("tools");
    for folder in [&programs, &temporary, &tools] {
        std::fs::create_dir_all(folder).unwrap();
    }
    let suffix = std::env::consts::EXE_SUFFIX;
    for name in ["agent-hub", "agenthub-core", "agenthub-daemon"] {
        let name = format!("{name}{suffix}");
        std::fs::copy(app.with_file_name(&name), programs.join(&name)).unwrap();
    }
    #[cfg(unix)]
    for name in [
        "agy", "claude", "codex", "gemini", "kiro-cli", "opencode", "security",
    ] {
        stand_in(&tools.join(name));
    }
    let port = free_port();
    let mut command = shut(&programs.join(format!("agent-hub{suffix}")), &repository);
    let kept: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy().to_uppercase();
            // What Windows and the screen of Linux need.
            [
                "DBUS_SESSION_BUS_ADDRESS",
                "DISPLAY",
                "LC_ALL",
                "PROGRAMDATA",
                "PROGRAMFILES(X86)",
                "SYSTEMDRIVE",
                "SYSTEMROOT",
                "TZ",
                "USER",
                "WINDIR",
                "XAUTHORITY",
                "XDG_RUNTIME_DIR",
            ]
            .contains(&name.as_str())
        })
        .collect();
    let mut path = vec![tools];
    if cfg!(unix) {
        path.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
    } else {
        // The identity of a process is asked to PowerShell.
        let system = PathBuf::from(std::env::var_os("SYSTEMROOT").unwrap()).join("System32");
        path.extend([system.join("WindowsPowerShell/v1.0"), system]);
    }
    command.env_clear().envs(kept).args(arguments);
    for name in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
        command.env(name, folder);
    }
    for name in ["TMPDIR", "TEMP", "TMP"] {
        command.env(name, &temporary);
    }
    let mut app = command
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("AGENTHUB_DESKTOP_STATE_DIR", folder.join("data"))
        .env("AGENTHUB_HUB_PORT", port.to_string())
        .env("AGENTHUB_MEMORY_WORKER", "0")
        .env("AGENTHUB_STARTER_CATALOG", "0")
        .env("AGENTHUB_PROBE_RETRY_SECONDS", "0")
        .env("AGENTHUB_NO_AUTO_UPDATE", "1")
        .env("AGENTHUB_UPDATE_API", "http://127.0.0.1:9")
        .env("AGENTHUB_APP_PROBE", probe)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(240) {
        if let Some(status) = app.try_wait().unwrap() {
            return status.code();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // On a loaded computer the last wait lasts long, and the app may have ended during it.
    if let Some(status) = app.try_wait().unwrap() {
        return status.code();
    }
    keep_stalled(folder, app.id());
    app.kill().unwrap();
    app.wait().unwrap();
    None
}

#[test]
#[ignore = "opens the app: it needs a screen, frontend/dist, and agenthub-core and agenthub-daemon built"]
fn the_app_opens_its_page_and_ends_in_order() {
    let folder = std::env::temp_dir().join(format!("hub-app-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    let scratch = Scratch(std::fs::canonicalize(&folder).unwrap());
    let probe = scratch.0.join("probe.js");
    std::fs::write(&probe, include_str!("fixtures/probe.js")).unwrap();
    std::fs::write(probe.with_extension("saved"), "lo que había").unwrap();
    // A download that the person declines has where to be left.
    std::fs::create_dir_all(scratch.0.join("Downloads")).unwrap();
    let ended = run(&scratch.0, &probe, &["--updated", "--hidden"]);
    let stalled = scratch.0.join(STALLED);
    assert!(
        !stalled.exists(),
        "the app did not end in time: {}",
        stalled_told(&stalled)
    );
    let log = std::fs::read_to_string(scratch.0.join("data/logs/core.log")).unwrap_or_default();
    let found = std::fs::read_to_string(probe.with_extension("json"));
    let found: Value = serde_json::from_str(&found.unwrap_or_else(|_| format!("{log:?}"))).unwrap();
    let updates = json!({ "enabled": true, "phase": "disabled" });
    assert_eq!(found["error"], Value::Null, "\n{log}");
    let same = json!({
        "drawn": true,
        "origin": true,
        "core": "running",
        "session": true,
        "language": ["auto", "en", "en", "en"],
        "seen": false,
        "autostart": false,
        "refused": true,
        "outside": { "value": null },
        "saved": ["primero", "segundo"],
        "declined": "segundo",
        "shown": false,
        "opens": null,
        "api": 200,
        "restarted": true,
        "question": {
            "seen": {
                "focused": false,
                "visible": true,
                "decorated": false,
                "onTop": true,
                "resizable": false,
                "minimizable": false,
                "maximizable": false,
                "closable": false,
            },
            "text": ["¿Seguimos?", "<b>Faro</b> & más", "Keep recording", "Stop and save"],
            "stopped": true,
            "closed": [false, true],
            "dropped": true,
        },
        "picker": {
            "told": [[8, true], [7, false], "without", "nothing", [25, 20, 25, 20], "nothing"],
            "left": 0,
            "under": false,
        },
        "reopen": [0, 1, true],
        "recording": [
            {
                "supported": true,
                "enabled": true,
                "phase": "idle",
                "title": null,
                "startedAt": null,
                "error": null,
                "offers": [],
            },
            false,
            "idle",
            "idle",
            [],
            true,
            "Invalid recording setting",
            false,
        ],
    });
    for (name, value) in same.as_object().unwrap() {
        assert_eq!(&found[name], value, "{name}\n{found:#}\n{log}");
    }
    assert_eq!(found["updates"][0], updates, "{found:#}");
    assert_eq!(found["published"][2], "unknown");
    assert_eq!(found["pdf"]["ok"], false);
    assert_eq!(found["client"]["ok"], false);
    assert_eq!(found["unknown"]["message"], Value::Null);
    let heard = found["heard"].as_array().unwrap();
    assert!(heard.iter().any(|state| state == "stopping"), "{heard:?}");
    assert_eq!(ended, Some(0), "{log}");
    // Where the web view leaves a download whose place nobody changes.
    assert!(!scratch.0.join("Downloads/rechazado.txt").exists());
    for failure in [
        "core_identity_unavailable",
        "se cierra igual",
        "sin ventana",
        "sin bandeja",
    ] {
        assert!(!log.contains(failure), "{failure}\n{log}");
    }
}

#[test]
#[ignore = "opens the app: it needs a screen, frontend/dist, and agenthub-core and agenthub-daemon built"]
fn the_app_opens_its_settings_with_every_module_off() {
    const MODULES: [&str; 9] = [
        "connections",
        "agents",
        "memory",
        "mcp",
        "skills",
        "transcriptions",
        "schedules",
        "sharing",
        "assistants",
    ];
    let folder = std::env::temp_dir().join(format!("hub-app-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    let scratch = Scratch(std::fs::canonicalize(&folder).unwrap());
    let probe = scratch.0.join("probe.js");
    std::fs::write(&probe, include_str!("fixtures/modules.js")).unwrap();
    let result = probe.with_extension("json");
    let life = || {
        let ended = run(&scratch.0, &probe, &["--hidden"]);
        let log = std::fs::read_to_string(scratch.0.join("data/logs/core.log")).unwrap_or_default();
        let found = std::fs::read_to_string(&result);
        let found = found.unwrap_or_else(|_| panic!("no answer, ended {ended:?}\n{log}"));
        let found: Value = serde_json::from_str(&found).unwrap();
        std::fs::remove_file(&result).unwrap();
        assert_eq!(found["error"], Value::Null, "{found:#}\n{log}");
        assert_eq!(ended, Some(0), "{log}");
        assert_eq!(found["core"], "running", "{found:#}");
        assert_eq!(found["session"], true, "{found:#}");
        found
    };
    let every = |on: bool| {
        let states = MODULES.map(|module| (module.to_owned(), Value::Bool(on)));
        Value::Object(states.into_iter().collect())
    };
    let first = life();
    assert_eq!(first["switched"], json!(MODULES.map(|_| 200)), "{first:#}");
    assert_eq!(first["recording"], json!([true, false]), "{first:#}");
    assert_eq!(first["modules"], every(false), "{first:#}");

    // It starts with all of them off.
    let second = life();
    assert_eq!(second["modules"], every(false), "{second:#}");
    for module in MODULES {
        let section = json!({ "checked": "false", "switches": 1 });
        assert_eq!(second["sections"][module], section, "{module}\n{second:#}");
    }
    assert_eq!(second["on"], every(true), "{second:#}");
    assert_eq!(second["off"], every(false), "{second:#}");
    assert_eq!(second["recording"], json!([false, true, false]));
    let core = json!(["#/home", "#/activity", "#/settings"]);
    assert_eq!(second["sidebar"][0], core, "{second:#}");
    assert_eq!(second["sidebar"][2], core, "{second:#}");
    let all = second["sidebar"][1].as_array().unwrap();
    for destination in [
        "#/projects",
        "#/memory",
        "#/assistants",
        "#/automations",
        "#/servers",
        "#/skills",
        "#/clients",
    ] {
        assert!(
            all.iter().any(|link| link == destination),
            "{destination}\n{all:?}"
        );
    }
    assert_eq!(second["status"], 200);
}
