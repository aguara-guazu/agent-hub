//! The pass of the daemon against that of 1.0.x, with the same synthetic hub and home. Needs
//! `node` and `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]
#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use hub_daemon::app::{DaemonApp, Pass, Surroundings, SyncReport};
use hub_daemon::config::{LoadOptions, System, load_config};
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
            let name = path.strip_prefix(root).unwrap().display().to_string();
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

#[tokio::test(flavor = "multi_thread")]
async fn the_pass_as_in_1_0_x() {
    let base = std::env::temp_dir().join(format!("hub-app-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let root = hub_js::path::realpath_sync(&base).unwrap();
    let (home, state) = (root.join("home"), root.join("state"));
    let launcher = root.join("agenthub-node");
    write(launcher.clone(), "#!/bin/sh\n");
    let executable = root.join("bundle/app");
    write(executable.clone(), "");
    write(root.join("bundle/resources/app/package.json"), "{}");

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixture = manifest.join("tests/fixtures/app-reference.mjs");
    let repository = manifest.join("../../..").canonicalize().unwrap();
    // Found before the child gets a PATH without the clients of this machine.
    let path = std::env::var_os("PATH").unwrap();
    let binary = std::env::split_paths(&path)
        .map(|directory| directory.join("node"))
        .find(|candidate| candidate.is_file())
        .unwrap();
    let node = || {
        let mut command = Command::new(&binary);
        command.arg(&fixture).env("REPOSITORY", &repository);
        command
    };
    let mut server = node()
        .arg("serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut origin = String::new();
    BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut origin)
        .unwrap();
    let origin = origin.trim().to_owned();

    populate(&root);
    let output = node()
        .args(["run", &origin])
        .args([&home, &state, &executable])
        .env("HOME", &home)
        .env("PATH", "/nonexistent")
        .env("AGENTHUB_GATEWAY_RUNTIME", &launcher)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
    let expected_tree = tree(&home);

    hub(&origin, "/__reset");
    populate(&root);
    let stable = launcher.to_string_lossy().into_owned();
    let env = move |name: &str| (name == "AGENTHUB_GATEWAY_RUNTIME").then(|| stable.clone());
    let mut config = load_config(
        LoadOptions {
            control_plane_url: Some(origin.clone()),
            state_dir: Some(state.clone()),
            home: Some(home.clone()),
            local: true,
        },
        &System {
            env: &|_| None,
            home: home.clone(),
        },
    )
    .unwrap();
    config.request_timeout = 3.0;
    let surroundings = Surroundings {
        env: Arc::new(env),
        home: home.clone(),
        executable,
    };
    let app = DaemonApp::new(config, surroundings, 1);

    let enrolled = app.enroll_local("bootstrap", "host").await.unwrap();
    let registered: Vec<_> = enrolled.registered.iter().map(|a| &a.cli_kind).collect();
    assert_eq!(json!(registered), expected[0]["registered"]);
    assert_eq!(json!(enrolled.register_error), expected[0]["error"]);
    let compare = |index: usize, found: Value| {
        let mut wanted = expected[index].clone();
        let log = wanted.as_object_mut().unwrap().remove("log").unwrap();
        assert_eq!(
            normalized(hub(&origin, "/__log")),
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
    hub(&origin, "/__down");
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
    let found = tree(&home);
    let names: Vec<_> = found.keys().chain(expected_tree.keys()).collect();
    for name in names {
        assert_eq!(found.get(name), expected_tree.get(name), "{name}");
    }

    drop(server.stdin.take());
    server.wait().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
