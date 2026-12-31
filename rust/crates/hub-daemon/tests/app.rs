//! The pass of the daemon against that of 1.0.x, with the same synthetic hub and home. Needs
//! `node` and `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]

#[path = "../../hub-memory/tests/common/files.rs"]
mod files;

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use hub_daemon::app::{DaemonApp, Pass, Surroundings, SyncReport};
use hub_daemon::config::{LoadOptions, System, load_config};
use hub_gateway::memory_outbox::{MemoryDelivery, MemoryOutbox, Operation, integration_directory};
use serde_json::{Value, json};

fn write(path: PathBuf, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn populate(root: &Path) {
    let _ = std::fs::remove_dir_all(root.join("home"));
    let _ = std::fs::remove_dir_all(root.join("state"));
    write(root.join("home/.claude.json"), "{\"mine\": 1}\n");
    write(root.join("home/.codex/config.toml"), "model = 'x'\n");
    write(root.join("home/.gemini/settings.json"), "{}");
    write(root.join("home/.gemini/antigravity/installed"), "");
    write(
        root.join("home/.agents/skills/lib/SKILL.md"),
        "---\nname: L\n---\nb",
    );
}

/// Every file and link below the home, without the folder of the daemon.
fn tree(root: &Path) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap().flatten() {
            let path = entry.path();
            let name = path
                .strip_prefix(root)
                .unwrap()
                .display()
                .to_string()
                .replace('\\', "/");
            let kind = entry.file_type().unwrap();
            if name == ".agenthub" {
                continue;
            } else if kind.is_dir() {
                pending.push(path);
            } else if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                found.insert(name, format!("-> {}", target.display()));
            } else {
                // The layout of TOML differs on purpose; the adapter tests compare it.
                let text = std::fs::read_to_string(&path).unwrap();
                // The Rust daemon keeps the final line break of the person, or its absence.
                let text = if name.ends_with(".toml") {
                    String::new()
                } else {
                    text.trim_end_matches('\n').to_owned()
                };
                found.insert(name, text);
            }
        }
    }
    found
}

/// Times differ, and concurrent fetches arrive in any order.
fn normalized(mut log: Value) -> Value {
    let entries = log.as_array_mut().unwrap();
    for entry in entries.iter_mut() {
        // 1.0.x leaves the mark of an empty query.
        if let Some(Value::String(url)) = entry.get_mut("url") {
            url.truncate(url.trim_end_matches('?').len());
        }
        if let Some(checked) = entry.pointer_mut("/body/unmanaged/checked_at") {
            *checked = json!("");
        }
    }
    entries.sort_by_key(Value::to_string);
    log
}

fn hub(origin: &str, path: &str) -> Value {
    let script = "const r = await fetch(process.argv[1]); process.stdout.write(await r.text())";
    let output = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .arg(format!("{origin}{path}"))
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

fn passes(report: &SyncReport) -> Value {
    let agent = |pass: &Pass| {
        // Sorted as text, which is how the reference sorts them.
        let mut changes: Vec<_> = pass
            .changes
            .iter()
            .map(|change| change.path.to_string_lossy().into_owned())
            .collect();
        changes.sort();
        changes.dedup();
        let mut written = pass
            .applied
            .as_ref()
            .map(|applied| applied.written.clone())
            .unwrap_or_default();
        written.sort();
        json!({
            "kind": pass.agent.cli_kind,
            "source": pass.outcome.source.as_str(),
            "hash": pass.snapshot_hash,
            "skipped": pass.skipped,
            "changes": changes,
            "drift": pass.drift.iter().map(|d| d.path.clone()).collect::<Vec<_>>(),
            "written": written,
        })
    };
    json!({
        "error": report.bootstrap_error,
        "scanned": report.external_scan.is_some(),
        "sent": report.external_skills.is_some(),
        "agents": report.agents.iter().map(agent).collect::<Vec<_>>(),
    })
}

/// The synthetic hub, the folders of one scenario and what it takes to run a daemon on them.
struct Stage {
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    launcher: PathBuf,
    executable: PathBuf,
    node: PathBuf,
    fixture: PathBuf,
    repository: PathBuf,
    server: Child,
    origin: String,
}

impl Stage {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("hub-app-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let root = hub_js::path::realpath_sync(&base).unwrap();
        let launcher = root.join("agenthub-node");
        write(launcher.clone(), "#!/bin/sh\n");
        let executable = root.join("bundle/app");
        write(executable.clone(), "");
        write(root.join("bundle/resources/app/package.json"), "{}");

        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let fixture = manifest.join("tests/fixtures/app-reference.mjs");
        let repository = Path::new(env!("AGENTHUB_REFERENCE"))
            .canonicalize()
            .unwrap();
        // Found before a child gets a PATH without the clients of this machine.
        let path = std::env::var_os("PATH").unwrap();
        let node = std::env::split_paths(&path)
            .map(|directory| directory.join("node"))
            .find(|candidate| candidate.is_file())
            .unwrap();
        let mut server = Command::new(&node)
            .arg(&fixture)
            .arg("serve")
            .env("REPOSITORY", &repository)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut origin = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut origin)
            .unwrap();
        Self {
            home: root.join("home"),
            state: root.join("state"),
            origin: origin.trim().to_owned(),
            root,
            launcher,
            executable,
            node,
            fixture,
            repository,
            server,
        }
    }

    fn app(&self) -> DaemonApp {
        self.app_searching("")
    }

    /// `path` is the only `PATH` the daemon sees.
    fn app_searching(&self, path: &str) -> DaemonApp {
        let path = path.to_owned();
        let stable = self.launcher.to_string_lossy().into_owned();
        let env = move |name: &str| match name {
            "AGENTHUB_GATEWAY_RUNTIME" => Some(stable.clone()),
            "PATH" if !path.is_empty() => Some(path.clone()),
            _ => None,
        };
        let mut config = load_config(
            LoadOptions {
                control_plane_url: Some(self.origin.clone()),
                state_dir: Some(self.state.clone()),
                home: Some(self.home.clone()),
                local: true,
            },
            &System {
                env: &|_| None,
                home: self.home.clone(),
            },
        )
        .unwrap();
        config.request_timeout = 3.0;
        let surroundings = Surroundings {
            env: Arc::new(env),
            home: self.home.clone(),
            executable: self.executable.clone(),
        };
        DaemonApp::new(config, surroundings, 1)
    }

    fn close(mut self) {
        drop(self.server.stdin.take());
        self.server.wait().unwrap();
        std::fs::remove_dir_all(self.root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pass_as_in_1_0_x() {
    let stage = Stage::new("reference");
    let (root, home, state) = (&stage.root, &stage.home, &stage.state);
    let origin = &stage.origin;

    populate(root);
    let output = Command::new(&stage.node)
        .arg(&stage.fixture)
        .args(["run", origin])
        .args([home, state, &stage.executable])
        .env("REPOSITORY", &stage.repository)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", "/nonexistent")
        .env("AGENTHUB_GATEWAY_RUNTIME", &stage.launcher)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
    let expected_tree = tree(home);

    hub(origin, "/__reset");
    populate(root);
    let app = stage.app();

    let enrolled = app.enroll_local("bootstrap", "host").await.unwrap();
    let registered: Vec<_> = enrolled.registered.iter().map(|a| &a.cli_kind).collect();
    assert_eq!(json!(registered), expected[0]["registered"]);
    assert_eq!(json!(enrolled.register_error), expected[0]["error"]);
    let compare = |index: usize, found: Value| {
        let mut wanted = expected[index].clone();
        let log = wanted.as_object_mut().unwrap().remove("log").unwrap();
        assert_eq!(
            normalized(hub(origin, "/__log")),
            normalized(log),
            "requests of step {index}"
        );
        if index > 0 {
            assert_eq!(found, wanted, "step {index}");
        }
    };
    compare(0, Value::Null);
    for (index, apply) in [false, true, true].into_iter().enumerate() {
        let report = app.sync_once(apply, 0).await.unwrap();
        compare(index + 1, passes(&report));
        // A client that appears after the enrollment.
        std::fs::create_dir_all(home.join(".kiro")).unwrap();
    }
    hub(origin, "/__down");
    app.external_skills_changed();
    let report = app.sync_once(true, 0).await.unwrap();
    compare(4, passes(&report));
    let explain: Vec<Vec<(String, String)>> = ["mcp__hub__a_b", "s_finish_notes", "nothing"]
        .iter()
        .map(|name| {
            app.explain_tool(name)
                .into_iter()
                .map(|(agent, text)| (agent.cli_kind, text))
                .collect()
        })
        .collect();
    assert_eq!(json!(explain), expected[5]["explain"]);
    let found = tree(home);
    let names: Vec<_> = found.keys().chain(expected_tree.keys()).collect();
    for name in names {
        assert_eq!(found.get(name), expected_tree.get(name), "{name}");
    }

    stage.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disconnected_client_gets_its_files_back() {
    let stage = Stage::new("disconnect");
    let (home, origin) = (stage.home.clone(), stage.origin.clone());
    populate(&stage.root);
    let originals = [
        ".claude.json",
        ".codex/config.toml",
        ".gemini/settings.json",
    ];
    let read = |name: &str| std::fs::read_to_string(home.join(name)).unwrap();
    let before = originals.map(read);
    let connected = |name: &str| read(name).contains("agenthub-headless");
    let app = stage.app();
    app.enroll_local("bootstrap", "host").await.unwrap();
    app.sync_once(true, 0).await.unwrap();
    assert!(originals.iter().all(|name| connected(name)));

    // A module that is off removes nothing.
    hub(&origin, "/__agents_off");
    app.sync_once(true, 0).await.unwrap();
    assert!(originals.iter().all(|name| connected(name)));

    for round in 0..2 {
        hub(&origin, "/__enable?kind=claude_code&on=0");
        hub(&origin, "/__enable?kind=codex_cli&on=0");
        // A plan that does not write does not clean either.
        let planned = app.sync_once(false, 0).await.unwrap();
        assert!(planned.cleanup.is_none() && connected(originals[0]));
        for pass in 0..2 {
            let report = app.sync_once(true, 0).await.unwrap();
            assert_eq!(read(originals[0]), before[0], "round {round} pass {pass}");
            assert_eq!(read(originals[1]), before[1], "round {round} pass {pass}");
            assert!(connected(originals[2]));
            assert!(!home.join(".claude/settings.json").exists());
            assert!(!home.join(".claude/skills/alpha").exists());
            let off: Vec<_> = report
                .agents
                .iter()
                .filter(|pass| pass.skipped == "desconectado")
                .map(|pass| pass.agent.cli_kind.as_str())
                .collect();
            assert_eq!(off, ["claude_code", "codex_cli"]);
            // Each disconnected agent reports only the files of its client.
            for agent in report
                .agents
                .iter()
                .filter(|pass| pass.skipped == "desconectado")
            {
                let applied = agent.applied.as_ref().unwrap();
                let own = match agent.agent.cli_kind.as_str() {
                    "claude_code" => ".claude",
                    _ => ".codex",
                };
                let mut touched = applied.removed.iter().chain(&applied.written).peekable();
                assert!(pass > 0 || touched.peek().is_some());
                assert!(touched.all(|path| path.contains(own)), "{:?}", applied);
            }
            assert!(report.cleanup.unwrap().drift.is_empty());
        }
        hub(&origin, "/__enable?kind=claude_code&on=1");
        hub(&origin, "/__enable?kind=codex_cli&on=1");
        app.sync_once(true, 0).await.unwrap();
        assert!(
            originals.iter().all(|name| connected(name)),
            "round {round}"
        );
        assert!(home.join(".claude/skills/alpha").exists());
    }

    // An answer without a readable list of agents disconnects nobody.
    let kept = std::fs::read_to_string(stage.state.join("agents.json")).unwrap();
    for listed in ["absent", "null", "hole", "empty", "kindless"] {
        hub(&origin, &format!("/__roster?as={listed}"));
        let report = app.sync_once(true, 0).await.unwrap();
        assert!(
            !report.bootstrap_error.is_empty() && report.cleanup.is_none(),
            "{listed}"
        );
        assert!(originals.iter().all(|name| connected(name)), "{listed}");
        let roster = std::fs::read_to_string(stage.state.join("agents.json")).unwrap();
        assert_eq!(roster, kept, "{listed}");
    }
    hub(&origin, "/__roster?as=list");
    let report = app.sync_once(true, 0).await.unwrap();
    assert!(
        report.bootstrap_error.is_empty(),
        "{}",
        report.bootstrap_error
    );

    // Without an answer of the hub the roster on disk cleans nothing.
    let roster = stage.state.join("agents.json");
    let cached = std::fs::read_to_string(&roster).unwrap();
    assert!(cached.contains("\"enabled\""));
    let cached = cached.replace("\"enabled\": true", "\"enabled\": false");
    std::fs::write(&roster, cached).unwrap();
    hub(&origin, "/__down");
    let report = app.sync_once(true, 0).await.unwrap();
    assert!(!report.bootstrap_error.is_empty() && report.cleanup.is_none());
    assert!(originals.iter().all(|name| connected(name)));
    stage.close();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_probes_the_account_quota() {
    let stage = Stage::new("quota");
    populate(&stage.root);
    // It comes first in PATH, so no client of this machine is run.
    let claude = stage.root.join("bin/claude");
    let answer = r#"read -r line; echo '{"type":"control_response","response":{"request_id":"init","subtype":"success"}}'; read -r line; echo '{"type":"control_response","response":{"request_id":"usage","subtype":"success","response":{}}}'"#;
    write(claude.clone(), &format!("#!/bin/sh\n{answer}\n"));
    files::permit(&claude, 0o755);
    let app = stage.app_searching(&claude.parent().unwrap().to_string_lossy());
    app.enroll_local("bootstrap", "host").await.unwrap();
    hub(&stage.origin, "/__usage");
    app.sync_once(true, 0).await.unwrap();
    let observed = async {
        loop {
            let url = format!("{}/__log", stage.origin);
            let log = reqwest::get(url).await.unwrap().text().await.unwrap();
            if log.contains("subscription_limits_unavailable") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), observed)
        .await
        .unwrap();
    stage.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pass_delivers_the_memory_left_pending() {
    let stage = Stage::new("pending");
    populate(&stage.root);
    let app = stage.app();
    app.enroll_local("synthetic-bootstrap", "equipo")
        .await
        .unwrap();
    app.sync_once(false, 0).await.unwrap();
    let outbox = MemoryOutbox::new(integration_directory(&stage.state, "id-claude_code"));
    let id = outbox
        .enqueue(MemoryDelivery {
            operation: Operation::FinishNotes,
            args: hub_js::parse("{}").unwrap(),
            meta: hub_js::parse("{}").unwrap(),
            site_lookup: None,
            reread: None,
        })
        .unwrap();
    let record = outbox.directory().join(format!("{id}.json"));
    let untouched = std::fs::read_to_string(&record).unwrap();

    app.sync_once(false, 0).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(std::fs::read_to_string(&record).unwrap(), untouched);

    // The snapshot of the synthetic hub reaches no memory server: the delivery is left blocked
    // under the policy that was tried.
    app.sync_once(true, 0).await.unwrap();
    let mut left = untouched;
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        left = std::fs::read_to_string(&record).unwrap_or_default();
        if left.contains("h-claude_code") {
            break;
        }
    }
    assert!(left.contains("h-claude_code"), "{left}");
    stage.close();
}
