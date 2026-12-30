//! Cases of `platform.test.ts`.

#[cfg(unix)]
use std::process::Command;

use super::*;

#[test]
fn file_paths_are_decoded_once() {
    assert_eq!(
        secret_file_path("/C:/Users/Ana%20P%C3%A9rez/secret%2520%23.txt", true).as_deref(),
        Some("C:\\Users\\Ana Pérez\\secret%20#.txt")
    );
    assert_eq!(
        secret_file_path("/tmp/secret%2520%23.txt", false).as_deref(),
        Some("/tmp/secret%20#.txt")
    );
    for raw in [
        "server/share",
        "//server/share",
        "/\\server/share",
        "/tmp/%00",
        "/tmp/%2fsecret",
        "/tmp/%zz",
    ] {
        assert_eq!(secret_file_path(raw, true), None, "{raw}");
        assert_eq!(secret_file_path(raw, false), None, "{raw}");
    }
}

#[test]
fn children_do_not_inherit_hub_variables() {
    for name in [
        "AGENTHUB_JWT_SECRET",
        "Agenthub_token",
        "ELECTRON_RUN_AS_NODE",
    ] {
        assert!(is_private(name), "{name}");
    }
    assert!(!is_private("PATH"));
    let env = child_env([
        ("HUB_TEST_VALUE".to_owned(), Some("ok".to_owned())),
        ("PATH".to_owned(), None),
    ]);
    assert_eq!(env.get(&OsString::from("HUB_TEST_VALUE")).unwrap(), "ok");
    assert!(!env.contains_key(&OsString::from("PATH")));
}

struct Install(PathBuf);

impl Install {
    fn new(label: &str, files: &[&str], name: &str) -> Self {
        let prefix = std::env::temp_dir().join(format!("hub codex-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&prefix).unwrap();
        let prefix = std::fs::canonicalize(prefix).unwrap();
        let install = Self(prefix);
        for file in ["codex/bin/codex.js"].iter().chain(files) {
            let path = install.scope().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text = if file.ends_with(".json") { "{}" } else { "" };
            std::fs::write(path, text).unwrap();
        }
        let manifest = serde_json::json!({ "name": name }).to_string();
        std::fs::write(install.scope().join("codex/package.json"), manifest).unwrap();
        install
    }

    fn scope(&self) -> PathBuf {
        self.0.join("node_modules/@openai")
    }

    fn script(&self) -> PathBuf {
        self.scope().join("codex/bin/codex.js")
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn path_of(launch: &NativeLaunch) -> Option<&str> {
    launch
        .env
        .iter()
        .find(|(name, _)| name == "PATH")
        .map(|(_, value)| value.as_str())
}

#[test]
fn codex_platform_package_replaces_the_launcher() {
    let install = Install::new(
        "platform",
        &[
            "codex-win32-x64/package.json",
            "codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe",
        ],
        "@openai/codex",
    );
    let script = install.script();
    let launch = codex_native_launch(&script, &[], "x64", true).unwrap();
    assert_eq!(
        launch.command,
        install
            .scope()
            .join("codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe")
    );
    assert_eq!(path_of(&launch), None);
    assert_eq!(codex_native_launch(&script, &[], "x64", false), None);
    assert_eq!(codex_native_launch(&script, &[], "ia32", true), None);
}

#[test]
fn codex_bundled_package_adds_its_tools_to_path() {
    let install = Install::new(
        "bundled",
        &[
            "codex/vendor/x86_64-pc-windows-msvc/codex/codex.exe",
            "codex/vendor/x86_64-pc-windows-msvc/path/rg.exe",
        ],
        "@openai/codex",
    );
    let env = [
        ("Path".to_owned(), "C:\\ignored".to_owned()),
        ("PATH".to_owned(), "C:\\bin".to_owned()),
    ];
    let launch = codex_native_launch(&install.script(), &env, "x64", true).unwrap();
    let tools = install
        .scope()
        .join("codex/vendor/x86_64-pc-windows-msvc/path");
    assert_eq!(
        path_of(&launch).unwrap(),
        format!("{};C:\\bin", tools.display())
    );
}

#[test]
fn codex_launcher_is_kept_for_unknown_installations() {
    let other = Install::new(
        "other",
        &["codex/vendor/x86_64-pc-windows-msvc/codex/codex.exe"],
        "otro-paquete",
    );
    let incomplete = Install::new("incomplete", &[], "@openai/codex");
    assert_eq!(codex_native_launch(&other.script(), &[], "x64", true), None);
    assert_eq!(
        codex_native_launch(&incomplete.script(), &[], "x64", true),
        None
    );
}

#[test]
fn rename_replaces_an_existing_file() {
    let dir = std::env::temp_dir().join(format!("hub-rename-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (from, to) = (dir.join("temp"), dir.join("target"));
    std::fs::write(&from, "new").unwrap();
    std::fs::write(&to, "old").unwrap();
    rename_retry(&from, &to).unwrap();
    assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn kill_tree_ends_a_live_child_and_refuses_group_ids() {
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    kill_tree(child.id(), Signal::Terminate).unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(kill_tree(0, Signal::Kill).is_err());
    assert!(kill_tree(u32::MAX, Signal::Kill).is_err());
}
