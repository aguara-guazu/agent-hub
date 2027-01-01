//! The adapters against those of 1.0.2, over synthetic homes. Needs `node` and
//! `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]

#[path = "../../hub-memory/tests/common/files.rs"]
mod files;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hub_daemon::adapters::{
    Endpoint, account_cache_stamp, apply_changes, hook_command, plan, plan_memory_hooks,
    plan_usage_statusline, read_account_skills, read_drift,
};
use hub_daemon::config::System;
use hub_js::JsValue;
use serde_json::{Map, Value, json};

fn reference(request: &Value) -> Value {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut child = Command::new("node")
        .arg(manifest.join("tests/fixtures/adapters-reference.mjs"))
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .env("HOME", "/nonexistent")
        .env("USERPROFILE", "/nonexistent")
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let request = request.to_string();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| unreachable!("{}", String::from_utf8_lossy(&output.stderr)))
}

fn fresh(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("hub-adapters-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    hub_js::path::realpath_sync(&root).unwrap()
}

fn tree(root: &Path) -> Value {
    let mut found = Map::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let info = std::fs::symlink_metadata(&path).unwrap();
            if info.file_type().is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                found.insert(name, json!({ "link": target }));
            } else if info.is_dir() {
                // The write history is only of the Rust daemon.
                if name != ".agenthub/history" {
                    pending.push(path);
                }
            } else {
                let mode = files::mode(&path);
                let content = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
                found.insert(name, json!({ "mode": mode, "text": content }));
            }
        }
    }
    Value::Object(found)
}

fn endpoint(value: &Value) -> Endpoint {
    let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
    let list = value["args"].as_array().cloned().unwrap_or_default();
    Endpoint {
        command: text("command"),
        args: list
            .iter()
            .map(|arg| arg.as_str().unwrap().to_owned())
            .collect(),
        env: value["env"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_owned()))
            .collect(),
        ..Endpoint::default()
    }
}

fn person_writes(home: &Path, relative: &str, content: &str) {
    let path = home.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let created = !path.exists();
    std::fs::write(&path, content).unwrap();
    if created {
        files::permit(&path, 0o600);
    }
}

fn replay(home: &Path, kind: &str, steps: &[Value]) -> Vec<Value> {
    let none = |_: &str| None;
    let system = System {
        env: &none,
        home: "/nonexistent".into(),
    };
    let mut results = Vec::new();
    for step in steps {
        if let Some(relative) = step["write"].as_str() {
            person_writes(home, relative, step["text"].as_str().unwrap());
            continue;
        }
        if let Some(relative) = step["remove"].as_str() {
            let path = home.join(relative);
            if std::fs::remove_dir_all(&path).is_err() {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        let snapshot: JsValue = hub_js::parse(&step["snapshot"].to_string()).unwrap();
        let target = endpoint(&step["endpoint"]);
        let gemini: Vec<Endpoint> = step["gemini"]
            .as_array()
            .into_iter()
            .flatten()
            .map(endpoint)
            .collect();
        let mut outcome =
            json!({ "written": [], "removed": [], "adopted": [], "skipped": [], "drift": [] });
        for stage in 0..3 {
            let planned = match stage {
                0 => plan(&system, kind, &snapshot, &target, home, &gemini),
                1 => plan_memory_hooks(&system, &snapshot, &target, home, cfg!(windows)),
                _ => plan_usage_statusline(&snapshot, &target, home, cfg!(windows)),
            };
            let applied = apply_changes(&planned.changes).unwrap();
            let drift = planned.drift.iter().chain(&applied.drift);
            for (key, items) in [
                ("written", applied.written.clone()),
                ("removed", applied.removed.clone()),
                ("adopted", applied.adopted.clone()),
                ("skipped", applied.skipped.clone()),
                ("drift", drift.map(|item| item.describe()).collect()),
            ] {
                let list = outcome[key].as_array_mut().unwrap();
                list.extend(items.into_iter().map(Value::String));
            }
        }
        let read: Vec<String> = read_drift(&system, kind, home)
            .iter()
            .map(|item| item.describe())
            .collect();
        outcome["read"] = json!(read);
        outcome["tree"] = tree(home);
        results.push(outcome);
    }
    results
}

fn snapshot(kind: &str, skills: &[&str], denied: &[&str], tools: &[&str]) -> Value {
    json!({
        "agent_instance_id": "a1", "cli_kind": kind,
        "skills": skills.iter().map(|slug| json!({
            "slug": slug, "display_name": format!("Skill {slug}"), "description": "Cuándo: \"siempre\"",
            "body": "\n\n# Título\n\nPasos.\n\n", "source": "hub",
        })).collect::<Vec<_>>(),
        "denied": denied.iter().map(|slug| json!({ "resource_type": "mcp_tool", "slug": slug })).collect::<Vec<_>>(),
        "servers": [{ "tools": tools.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>() }],
    })
}

fn gateway(extra: &str) -> Value {
    json!({
        "transport": "stdio",
        "command": "/opt/Agent Hub/runtime/bin/agenthub-node",
        "args": ["--agenthub-headless", "gateway", "--agent", "a1", "--state-dir", format!("/state dir/it's{extra}")],
        "env": { "ELECTRON_RUN_AS_NODE": "1" },
    })
}

const ALL: [&str; 3] = ["chat_join", "usage_status", "finish_notes"];

/// Files of the person, present before the hub touches the home.
fn personal(kind: &str) -> Vec<Value> {
    let file = |path: &str, content: &str| json!({ "write": path, "text": content });
    let servers = "{\n  \"theme\": \"dark\",\n  \"n\": 1.50,\n  \"mcpServers\": { \"mine\": { \"command\": \"x\" } },\n  \"10\": [],\n  \"text\": \"á\\u2028\"\n}";
    let settings = r#"{"permissions":{"allow":["Read"],"deny":["Bash(rm)"]},"hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}],"Other":[]},"statusLine":null}"#;
    match kind {
        "claude_code" => vec![
            file(".claude.json", servers),
            file(".claude/settings.json", settings),
            file(".claude/skills/mine/SKILL.md", "personal"),
        ],
        "codex_cli" => vec![
            file(".codex/config.toml", "model = \"x\"\n"),
            file(".codex/hooks.json", settings),
        ],
        "gemini_cli" => vec![file(".gemini/settings.json", servers)],
        "kiro" => vec![file(".kiro/settings/mcp.json", "")],
        "opencode" => vec![file(".config/opencode/opencode.json", "\u{feff}{\"model\":\"m\"}")],
        "claude_desktop" => vec![file(
            "Library/Application Support/Claude/claude_desktop_config.json",
            servers,
        )],
        _ => vec![
            file(".gemini/config/mcp_config.json", "{}"),
            file(
                ".gemini/antigravity-cli/mcp_config.json",
                &json!({ "mcpServers": { "hub": {
                    "command": gateway("g")["command"], "args": gateway("g")["args"], "env": gateway("g")["env"],
                } } })
                .to_string(),
            ),
        ],
    }
}

fn scenario(kind: &str) -> Vec<Value> {
    let apply = |snapshot: Value, extra: &str| json!({ "snapshot": snapshot, "endpoint": gateway(extra), "gemini": [gateway("g")] });
    let full = snapshot(
        kind,
        &["alpha", "beta", "nul"],
        &["jira/delete_issue", "a/b"],
        &ALL,
    );
    let mut steps = personal(kind);
    steps.extend([
        apply(full.clone(), ""),
        apply(full.clone(), ""),
        apply(snapshot(kind, &["beta"], &["a/b"], &["finish_notes"]), "2"),
        apply(snapshot(kind, &[], &[], &[]), "2"),
        apply(full.clone(), ""),
        json!({ "write": ".agenthub/skills/alpha/SKILL.md", "text": "edited by hand" }),
        json!({ "remove": ".claude.json" }),
        apply(snapshot(kind, &[], &[], &ALL), ""),
        apply(full, "3"),
    ]);
    steps
}

/// The TOML writers lay the file out differently, so it is compared as `@iarna` reads it: by the
/// digests of the manifest, which both record alike. The byte order mark and the final line break
/// are left out: the Rust daemon keeps those of the person. A JSON file is compared by what it
/// says, as the Rust daemon also keeps how the person wrote it.
fn comparable(mut outcome: Value) -> Value {
    if let Some(tree) = outcome["tree"].as_object_mut() {
        for (path, entry) in tree.iter_mut() {
            if path.ends_with("config.toml") || path.contains("config.toml.") {
                entry["text"] = Value::Null;
            } else if let Some(text) = entry["text"].as_str() {
                let text = text.trim_start_matches('\u{feff}').trim_end_matches('\n');
                let said = hub_js::parse(text).ok().map(|said| {
                    Value::String(hub_js::canonical(&said, hub_js::KeyOrder::CodeUnits))
                });
                entry["text"] = said.unwrap_or_else(|| json!(text));
            }
        }
    }
    outcome
}

fn compare(kind: &str) {
    let home = fresh(kind);
    let steps = scenario(kind);
    let expected = reference(&json!({ "home": home, "kind": kind, "steps": steps }));
    std::fs::remove_dir_all(&home).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let actual = replay(&home, kind, &steps);
    let expected = expected.as_array().unwrap();
    assert_eq!(actual.len(), expected.len());
    for (step, (actual, expected)) in actual.into_iter().zip(expected).enumerate() {
        let (actual, expected) = (comparable(actual), comparable(expected.clone()));
        for key in ["written", "removed", "adopted", "skipped", "drift", "read"] {
            assert_eq!(actual[key], expected[key], "{kind} step {step}: {key}");
        }
        let (ours, theirs) = (
            actual["tree"].as_object().unwrap(),
            expected["tree"].as_object().unwrap(),
        );
        let names = |tree: &Map<String, Value>| {
            tree.keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(names(ours), names(theirs), "{kind} step {step}: files");
        for (path, entry) in theirs {
            assert_eq!(&ours[path], entry, "{kind} step {step}: {path}");
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn claude_code_as_in_1_0_2() {
    compare("claude_code");
}

#[test]
fn codex_as_in_1_0_2() {
    compare("codex_cli");
}

#[test]
fn gemini_as_in_1_0_2() {
    compare("gemini_cli");
}

#[test]
fn kiro_as_in_1_0_2() {
    compare("kiro");
}

#[test]
fn claude_desktop_as_in_1_0_2() {
    compare("claude_desktop");
}

#[test]
fn opencode_as_in_1_0_2() {
    compare("opencode");
}

#[test]
fn antigravity_as_in_1_0_2() {
    compare("antigravity");
}

#[test]
fn hook_commands_of_windows_as_in_1_0_2() {
    let cases = json!([
        { "command": "C:\\Program Files\\Hub’s\\hub.exe", "args": ["a b", "it's", "x\\", "$y"], "encoded": false },
        { "command": "C:\\hub.exe", "args": ["memory-hook", "ñ"], "encoded": true },
        { "command": "C:\\hub.exe", "args": ["a\"b"], "encoded": false },
    ]);
    let expected = reference(&json!({ "commands": cases }));
    for (case, expected) in cases
        .as_array()
        .unwrap()
        .iter()
        .zip(expected.as_array().unwrap())
    {
        let args: Vec<String> = serde_json::from_value(case["args"].clone()).unwrap();
        let command = case["command"].as_str().unwrap();
        let actual = match hook_command(true, command, &args, case["encoded"] == true) {
            Ok(command) => json!({ "command": command }),
            Err(error) => json!({ "error": error }),
        };
        assert_eq!(&actual, expected);
    }
}

#[test]
fn account_skills_of_claude_desktop_as_in_1_0_2() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let home = fresh("account");
    let cache =
        "Library/Application Support/Claude/local-agent-mode-sessions/skills-plugin/org/user";
    let put = |path: &str, content: &str| person_writes(&home, path, content);
    put(&format!("{cache}/manifest.json"), "{}");
    let same = "---\nname: alpha\ndescription: 'Uno: dos'\n---\n\nCuerpo\n";
    put(&format!("{cache}/skills/alpha/SKILL.md"), same);
    put(
        &format!("{cache}/skills/beta/SKILL.md"),
        "---\nname: beta\n---\nOtro\n",
    );
    put(&format!("{cache}/skills/gamma/SKILL.md"), same);
    put(&format!("{cache}/skills/gamma/scripts/run.sh"), "echo");
    put("library/gamma/SKILL.md", same);
    put("library/gamma/scripts/run.sh", "echo");
    put("library/gamma/.hidden", "x");
    let snapshot = json!({ "skills": [
        { "slug": "alpha", "description": "Uno: dos", "body": "Cuerpo" },
        { "slug": "beta", "display_name": "Beta", "body": "Cuerpo" },
        { "slug": "gamma", "source": "external", "source_path": home.join("library/gamma") },
        { "slug": "absent", "body": "" },
    ] });
    let expected = reference(&json!({ "home": home, "account": snapshot }));
    let none = |_: &str| None;
    let system = System {
        env: &none,
        home: "/nonexistent".into(),
    };
    let parsed = hub_js::parse(&snapshot.to_string()).unwrap();
    let report = read_account_skills(&system, &parsed, &home, "T").unwrap();
    let report: Value = serde_json::from_str(&hub_js::stringify(&report)).unwrap();
    assert_eq!(report, expected[0]);
    assert_eq!(
        account_cache_stamp(&system, &home),
        expected[1].as_str().unwrap()
    );
    std::fs::remove_dir_all(home).unwrap();
}
