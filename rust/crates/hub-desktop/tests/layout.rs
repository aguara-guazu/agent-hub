//! Paths, autostart, the texts of the upgrade and the variables of the processes.

#![allow(clippy::unwrap_used)]

mod common;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use common::{Scratch, reference, repository};
use hub_contracts::Secret;
use hub_contracts::core::UpgradeStatus;
use hub_desktop::Error;
use hub_desktop::autostart::{Autostart, LoginItem, Target, linux_entry, linux_path};
use hub_desktop::environment::{
    Environment, Runtime, core_port, persistent_secret, prepare_state_dir,
};
use hub_desktop::login_item::{Entry, RUN_VALUE, approved, migration, quoted, run_command, starts};
use hub_desktop::paths::resolve;
use hub_desktop::upgrade_text::{percent, time_line};
use serde_json::json;

#[test]
fn places_things_as_the_reference() {
    let resources = Path::new("/x/Agent Hub.app/Contents/Resources");
    let expected = reference(&json!({ "mode": "layout", "configHome": "/home/a/.config",
        "appName": "Agent Hub", "executable": "/opt/Agent Hub.AppImage", "resources": resources }));
    assert_eq!(
        linux_entry("Agent Hub", Path::new("/opt/Agent Hub.AppImage")),
        expected["desktop"]
    );
    assert_eq!(
        linux_path(Path::new("/home/a/.config")),
        Path::new(expected["autostart"].as_str().unwrap())
    );
    let binaries = Path::new("/x/Agent Hub.app/Contents/MacOS");
    let paths = resolve(binaries, resources, "macos");
    // `node` writes the paths of this system with its own bar.
    let bars = |path: &str| path.replace('\\', "/");
    let written: Vec<String> = serde_json::from_value(expected["icons"].clone()).unwrap();
    assert_eq!(
        bars(paths.console.join("index.html").to_str().unwrap()),
        bars(expected["console"].as_str().unwrap())
    );
    let icons = ["macos", "windows", "linux"].map(|system| {
        resolve(binaries, resources, system)
            .icon
            .display()
            .to_string()
    });
    assert_eq!(
        icons.map(|icon| bars(&icon)).to_vec(),
        written.iter().map(|icon| bars(icon)).collect::<Vec<_>>()
    );
    assert_eq!(paths.core_command, binaries.join("agenthub-core"));
    assert_eq!(
        resolve(binaries, resources, "windows").daemon_command,
        binaries.join("agenthub-daemon.exe")
    );
}

#[derive(Default)]
struct Item(Mutex<Vec<bool>>);

impl LoginItem for Item {
    fn open_at_login(&self) -> Result<bool, Error> {
        Ok(self.0.lock().unwrap().last() == Some(&true))
    }

    fn set_open_at_login(&self, enabled: bool) -> Result<(), Error> {
        self.0.lock().unwrap().push(enabled);
        Ok(())
    }
}

#[test]
fn registers_the_start_at_login() {
    let scratch = Scratch::new();
    let logged = Arc::new(Mutex::new(Vec::new()));
    let log = || -> hub_desktop::Log {
        let logged = logged.clone();
        Arc::new(move |line| logged.lock().unwrap().push(line.to_owned()))
    };
    let linux = || Target::Linux {
        config_home: scratch.0.join("config"),
        app_name: "Agent Hub".to_owned(),
        executable: "/opt/hub".into(),
    };
    let autostart = Autostart::new(linux(), false, log());
    assert!(!autostart.is_enabled().unwrap());
    autostart.set_enabled(false).unwrap();
    autostart.set_enabled(true).unwrap();
    assert!(autostart.is_enabled().unwrap());
    assert_eq!(
        fs::read_to_string(scratch.0.join("config/autostart/agent-hub.desktop")).unwrap(),
        linux_entry("Agent Hub", Path::new("/opt/hub"))
    );
    autostart.set_enabled(false).unwrap();
    assert!(!autostart.is_enabled().unwrap());

    let isolated = Autostart::new(linux(), true, log());
    isolated.set_enabled(true).unwrap();
    isolated.set_enabled(true).unwrap();
    assert!(!isolated.is_enabled().unwrap());
    assert_eq!(logged.lock().unwrap().len(), 1);

    let item = Arc::new(Item::default());
    let native = Autostart::new(Target::Native(item.clone()), false, log());
    native.set_enabled(true).unwrap();
    assert!(native.is_enabled().unwrap());
    Autostart::new(Target::Native(item.clone()), true, log())
        .set_enabled(false)
        .unwrap();
    assert!(native.is_enabled().unwrap());
}

/// The values that `AddQuoteForArg` and `FormatCommandLineString` of Electron 44.3.0 give.
#[test]
fn writes_the_run_value_as_electron() {
    assert_eq!(quoted("--hidden"), "--hidden");
    assert_eq!(quoted("a b"), r#""a b""#);
    assert_eq!(quoted(r"C:\hub.exe"), r#""C:\hub.exe""#);
    assert_eq!(quoted(r#"a"b"#), r#""a\"b""#);
    assert_eq!(quoted(r#"a\"b"#), r#""a\\\"b""#);
    assert_eq!(quoted(r"a b\"), r#""a b\\""#);
    let executable = r"C:\Program Files\Agent Hub\Agent Hub.exe";
    let written = r#""C:\Program Files\Agent Hub\Agent Hub.exe" --hidden"#;
    assert_eq!(run_command(executable), written);
    assert_eq!(run_command(&format!("\"{executable}\"")), written);
    assert!(starts(written, executable));
    assert!(starts(&written.to_uppercase(), executable));
    assert!(starts(&format!("\"{executable}\""), executable));
    assert!(starts(r"C:\hub.exe --x", r"C:\Hub.exe"));
    assert!(!starts(r#""C:\other.exe" --hidden"#, executable));
    assert!(!starts(executable, executable));
}

#[test]
fn replaces_only_the_outdated_entries() {
    let executable = r"C:\Apps\Agent Hub.exe";
    let hidden = run_command(executable);
    let visible = format!("\"{executable}\"");
    let entry = |name: &str, command: &str, user: bool, enabled: bool| Entry {
        name: name.to_owned(),
        command: command.to_owned(),
        user,
        enabled,
    };
    let ours = |command: &str, enabled| entry(RUN_VALUE, command, true, enabled);
    let old = |enabled| entry("Agent Hub", &hidden, true, enabled);
    let replaced = |entries: &[Entry]| migration(entries, executable).map(|names| names.join(","));

    assert_eq!(replaced(&[]), None);
    assert_eq!(replaced(&[ours(&hidden, true)]), None);
    let upper = entry(&RUN_VALUE.to_uppercase(), &hidden, true, true);
    assert_eq!(replaced(&[upper]), None);
    assert_eq!(replaced(&[entry("x", r"C:\x.exe", true, true)]), None);
    assert_eq!(replaced(&[ours(&visible, true)]), Some(String::new()));
    let near = format!("{visible} --hidden-mode");
    assert_eq!(replaced(&[ours(&near, true)]), Some(String::new()));
    assert_eq!(replaced(&[old(true)]), Some("Agent Hub".to_owned()));
    assert_eq!(
        replaced(&[ours(&hidden, true), old(true)]),
        Some("Agent Hub".to_owned())
    );
    // What the person disabled is neither removed nor enabled again.
    assert_eq!(replaced(&[old(false)]), None);
    assert_eq!(replaced(&[ours(&visible, false)]), None);
    assert_eq!(replaced(&[ours(&hidden, false), old(true)]), None);
    // An entry of the machine is not removed.
    let machine = entry("Agent Hub", &visible, false, true);
    assert_eq!(replaced(&[machine]), Some(String::new()));

    assert!(approved(None));
    assert!(approved(Some(&[])));
    assert!(approved(Some(&[2, 0, 0, 0])));
    assert!(approved(Some(&[0; 12])));
    assert!(!approved(Some(&[3, 0, 0, 0])));
}

#[test]
fn words_the_upgrade() {
    let status = |elapsed, remaining, progress| UpgradeStatus {
        phase: "Preparando".to_owned(),
        progress,
        revision: 1,
        elapsed,
        remaining,
        error: None,
        status: 503,
        pid: 1,
    };
    assert_eq!(
        time_line(&status(59.0, None, 1.0)),
        "Tiempo transcurrido 59 s · Calculando cuánto falta…"
    );
    assert_eq!(
        time_line(&status(125.0, Some(60.0), 40.0)),
        "Tiempo transcurrido 2 min 5 s · Faltan unos 1 min 0 s"
    );
    assert_eq!(percent(&status(1.0, None, 40.0)), "40%");
}

#[test]
fn gives_the_variables_of_main() {
    let environment = Environment {
        state: "/data".into(),
        port: 8765,
        console: "/app/frontend/dist".into(),
        libraries: "/lib".into(),
        bootstrap: Secret::new("boot"),
        drain_secret: Secret::new("drain"),
        session_secret: Secret::new("jwt"),
        previous_stop_source: String::new(),
        desktop_pid: 12,
        desktop_started: 1_767_000_000_000.5,
        runtime: Mutex::new(Some(Runtime {
            launcher: "/data/runtime/bin/agenthub-node".into(),
            root: "/data/runtime".into(),
        })),
        image: Some("/home/a/AgentHub.AppImage".to_owned()),
        transaction: Arc::new(String::new),
    };
    // Every name that `main.ts` puts in the environment of a child is put here too.
    let main = fs::read_to_string(repository().join("desktop/src/main.ts")).unwrap();
    // The libraries of the models were in the package of the core.
    let mut wanted = vec![
        "AGENTHUB_MODEL_LIBRARIES".to_owned(),
        // There the children keep `APPIMAGE`.
        "AGENTHUB_GATEWAY_IMAGE".to_owned(),
    ];
    let start = main.find("const sharedEnv").unwrap();
    let end = main.find("const daemonSupervisor").unwrap();
    let runtime = main.find("async function prepareGatewayRuntime").unwrap();
    let block = &main[start..end];
    let prepare = &main[runtime..runtime + 1200];
    let assigned = main.lines().filter(|line| {
        line.trim_start().starts_with("coreEnv.") || line.contains("defineProperty(coreEnv")
    });
    let lines = block.lines().chain(prepare.lines()).chain(assigned);
    for line in lines {
        for word in line.split(|c: char| !(c.is_ascii_uppercase() || c == '_')) {
            let ours = ["AGENTHUB_", "AGENTHUBD_", "ELECTRON_", "NODE_"];
            // The one of the data folder is read by the app, not given; the other two are for
            // Electron, which the package does not carry.
            let left_out = [
                "AGENTHUB_DESKTOP_STATE_DIR",
                "ELECTRON_RUN_AS_NODE",
                "NODE_COMPILE_CACHE",
            ];
            if ours.iter().any(|start| word.starts_with(start)) && !left_out.contains(&word) {
                wanted.push(word.to_owned());
            }
        }
    }
    let mut given: Vec<String> = environment
        .core()
        .into_iter()
        .chain(environment.daemon())
        .map(|(name, _)| name)
        .collect();
    for names in [&mut wanted, &mut given] {
        names.sort();
        names.dedup();
    }
    assert_eq!(given, wanted);
    let value = |variables: Vec<(String, Option<std::ffi::OsString>)>, name: &str| {
        variables
            .into_iter()
            .find(|(found, _)| found == name)
            .and_then(|(_, value)| value)
            .map(|value| value.into_string().unwrap())
    };
    assert_eq!(
        value(environment.core(), "AGENTHUB_OAUTH_REDIRECT_URL").unwrap(),
        "http://127.0.0.1:8765/api/oauth/callback"
    );
    assert_eq!(value(environment.core(), "AGENTHUB_UPDATE_TX").unwrap(), "");
    assert_eq!(value(environment.daemon(), "AGENTHUB_UPDATE_TX"), None);
    assert_eq!(value(environment.core(), "AGENTHUB_GATEWAY_IMAGE"), None);
    assert_eq!(
        value(environment.daemon(), "AGENTHUB_GATEWAY_IMAGE").unwrap(),
        "/home/a/AgentHub.AppImage"
    );
    assert_eq!(
        value(environment.daemon(), "AGENTHUBD_DESKTOP_STARTED").unwrap(),
        "1767000000000.5"
    );
}

#[cfg(unix)]
#[test]
fn a_damaged_secret_file_never_stops_the_start() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let scratch = Scratch::new();
    let path = scratch.0.join("jwt.secret");
    let told = std::cell::RefCell::new(Vec::new());
    let log = |line: &str| told.borrow_mut().push(line.to_owned());
    let secret = || persistent_secret(&path, &log).unwrap().expose().to_owned();

    let damaged: [&[u8]; 4] = [
        b"",
        b"0123456789abcdef",
        &[0xC3, 0x28, 0xFF, 0x80],
        &[0; 64],
    ];
    for content in damaged {
        fs::write(&path, content).unwrap();
        let made = secret();
        assert_eq!(made.len(), 43);
        assert_eq!(fs::read_to_string(&path).unwrap(), made);
        assert_eq!(secret(), made);
    }
    assert!(told.borrow().is_empty());

    let target = scratch.0.join("elsewhere");
    fs::write(&target, "").unwrap();
    fs::remove_file(&path).unwrap();
    symlink("elsewhere", &path).unwrap();
    let made = secret();
    assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&target).unwrap(), made);

    fs::remove_file(&path).unwrap();
    fs::write(&path, "x".repeat(43)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o200)).unwrap();
    assert_eq!(secret().len(), 43);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "x".repeat(43));

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    fs::write(path.join("kept"), "x").unwrap();
    assert_eq!(secret().len(), 43);
    assert!(path.join("kept").exists());
    assert_eq!(told.borrow().len(), 2);
}

#[test]
fn a_data_folder_that_cannot_be_made_is_told_with_its_path() {
    let scratch = Scratch::new();
    let folder = scratch.0.join("data");
    prepare_state_dir(&folder).unwrap();
    prepare_state_dir(&folder).unwrap();

    let file = scratch.0.join("taken");
    fs::write(&file, "kept").unwrap();
    for path in [file.clone(), file.join("data")] {
        let told = prepare_state_dir(&path).unwrap_err();
        assert!(told.contains(&path.display().to_string()), "{told}");
        assert!(told.contains("sin borrarlo"), "{told}");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "kept");
}

#[test]
fn keeps_the_secret_and_the_port() {
    let scratch = Scratch::new();
    let path = scratch.0.join("data/jwt.secret");
    let quiet = |line: &str| panic!("{line}");
    let secret = persistent_secret(&path, &quiet).unwrap();
    assert_eq!(secret.expose().len(), 43);
    assert_eq!(
        persistent_secret(&path, &quiet).unwrap().expose(),
        secret.expose()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }
    assert_eq!(core_port(&scratch.0, None), 8765);
    fs::write(scratch.0.join("hub-port"), "18765\n").unwrap();
    assert_eq!(core_port(&scratch.0, None), 18765);
    assert_eq!(core_port(&scratch.0, Some("9000x")), 9000);
    assert_eq!(core_port(&scratch.0, Some("")), 8765);
    assert_eq!(core_port(&scratch.0, Some("70000")), 8765);
}
