//! What is left of the files of the person once clients are disconnected.

#![allow(clippy::unwrap_used)]

#[path = "../../hub-memory/tests/common/files.rs"]
mod files;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hub_daemon::adapters::{
    CLI_KINDS, Endpoint, apply_changes, cleanup, plan, plan_memory_hooks, plan_usage_statusline,
};
use hub_daemon::config::System;
use hub_js::JsValue;
use serde_json::json;

fn fresh(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("hub-cleanup-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    hub_js::path::realpath_sync(&root).unwrap()
}

fn write(home: &Path, relative: &str, content: &str) -> PathBuf {
    let path = home.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    path
}

fn snapshot(kind: &str, skills: &[&str]) -> JsValue {
    let tools = ["finish_notes", "chat_join", "usage_status"].map(|name| json!({ "name": name }));
    let snapshot = json!({
        "cli_kind": kind,
        "servers": [{ "tools": tools }],
        "skills": skills.iter().map(|slug| json!({ "slug": slug, "body": "b" })).collect::<Vec<_>>(),
        "denied": [{ "resource_type": "mcp_tool", "slug": "a/b" }],
    });
    hub_js::parse(&snapshot.to_string()).unwrap()
}

fn endpoint() -> Endpoint {
    Endpoint {
        command: "/hub".into(),
        args: ["gateway", "--agent", "a", "--state-dir", "/state"]
            .map(str::to_owned)
            .to_vec(),
        ..Endpoint::default()
    }
}

fn none(_: &str) -> Option<String> {
    None
}

fn system() -> System<'static> {
    System {
        env: &none,
        home: "/nonexistent".into(),
    }
}

/// One pass over a client in the order of the daemon; returns the reported drift.
fn sync(home: &Path, kind: &str, skills: &[&str]) -> Vec<String> {
    sync_with(home, kind, skills, &endpoint())
}

fn sync_with(home: &Path, kind: &str, skills: &[&str], endpoint: &Endpoint) -> Vec<String> {
    let snapshot = snapshot(kind, skills);
    let mut drift = Vec::new();
    for step in 0..3 {
        let planned = match step {
            0 => plan(&system(), kind, &snapshot, endpoint, home, &[]),
            1 => plan_memory_hooks(&system(), &snapshot, endpoint, home, cfg!(windows)),
            _ => plan_usage_statusline(&snapshot, endpoint, home, cfg!(windows)),
        };
        let applied = apply_changes(&planned.changes).unwrap();
        drift.extend(
            planned
                .drift
                .iter()
                .chain(&applied.drift)
                .map(|item| item.describe()),
        );
    }
    drift
}

fn remove_all(home: &Path, connected: &[&str]) -> Vec<String> {
    let applied = cleanup(&system(), home, connected, cfg!(windows)).unwrap();
    applied.drift.iter().map(|item| item.describe()).collect()
}

/// The paths of a text as they are written in the tests.
fn with_slashes(text: &str) -> String {
    text.replace('\\', "/")
}

/// Every file and link outside the folder of the daemon.
fn files(home: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![home.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap().flatten() {
            let path = entry.path();
            let name = path
                .strip_prefix(home)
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
                found.insert(name, b"link".to_vec());
            } else {
                found.insert(name, std::fs::read(path).unwrap());
            }
        }
    }
    found
}

const ORIGINALS: [(&str, &str); 8] = [
    (".claude.json", "{\"mine\": 1,\n\"mcpServers\": {}}"),
    (
        ".claude/settings.json",
        "\u{feff}{\r\n    \"model\": \"x\",\r\n    \"hooks\": {\"Stop\": []}\r\n}\r\n",
    ),
    (
        ".codex/config.toml",
        "# mine\r\nmodel = 'x'\r\n\r\n[mcp_servers.other]\r\ncommand = 'o'\r\n",
    ),
    (
        ".gemini/settings.json",
        "{\"mcpServers\": {\"other\": {\"command\": \"o\"}},\n \"a\": 1,\r\n \"b\": 2}\n",
    ),
    (".kiro/settings/mcp.json", "{}"),
    (".config/opencode/opencode.json", "{\n  \"theme\": \"x\"\n}"),
    (".gemini/config/mcp_config.json", ""),
    (".claude/skills/mine/SKILL.md", "mine"),
];

#[test]
fn disconnecting_every_client_leaves_the_files_as_they_were() {
    let home = fresh("all");
    for (path, content) in ORIGINALS {
        write(&home, path, content);
    }
    let before = files(&home);
    let launcher = home.join(if cfg!(windows) {
        ".agenthub/bin/agenthub-codex.ps1"
    } else {
        ".local/bin/agenthub-codex"
    });
    for _ in 0..2 {
        for kind in CLI_KINDS {
            let drift = sync(&home, kind, &["alpha"]);
            assert!(drift.is_empty(), "{kind}: {drift:?}");
        }
        assert!(launcher.exists());
        assert!(files(&home).contains_key(".claude/skills/alpha"));
        // A second pass over the same state writes over what the hub left.
        sync(&home, "claude_code", &["alpha", "beta"]);
        let drift = remove_all(&home, &[]);
        assert!(drift.is_empty(), "{drift:?}");
        assert_eq!(files(&home), before);
        assert!(!launcher.exists());
        assert!(!home.join(".agenthub/skills/alpha").exists());
        assert!(!home.join(".agenthub/pending.json").exists());
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn mixed_line_endings_keep_the_lines_of_the_person() {
    let home = fresh("endings");
    let config = write(&home, ".codex/config.toml", "a = 1\r\nb = 2\nc = 3\r\n");
    assert!(sync(&home, "codex_cli", &[]).is_empty());
    let written = std::fs::read_to_string(&config).unwrap();
    assert!(
        written.starts_with("a = 1\r\nb = 2\nc = 3\r\n"),
        "{written:?}"
    );
    assert!(written.contains("[mcp_servers.hub]\r\n"), "{written:?}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn what_the_person_changed_stays_and_only_the_hub_goes() {
    let home = fresh("edited");
    let config = write(&home, ".claude.json", "{\"mine\": 1}\n");
    assert!(sync(&home, "claude_code", &["alpha", "beta"]).is_empty());
    let edited = std::fs::read_to_string(&config)
        .unwrap()
        .replace("\"mine\": 1", "\"mine\": 2");
    std::fs::write(&config, edited).unwrap();
    write(&home, ".agenthub/skills/alpha/SKILL.md", "changed by hand");
    write(&home, ".agenthub/skills/beta/notes.txt", "mine");
    let drift = remove_all(&home, &[]);
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(value, json!({ "mine": 2 }));
    assert!(drift.iter().any(|item| item.contains("alpha")), "{drift:?}");
    let left = home.join(".agenthub/skills");
    assert!(left.join("alpha/SKILL.md").exists() && left.join("beta/notes.txt").exists());
    assert!(!left.join("beta/SKILL.md").exists());
    assert!(!home.join(".claude/settings.json").exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn connected_clients_keep_their_files() {
    let home = fresh("some");
    for kind in ["codex_cli", "gemini_cli"] {
        assert!(sync(&home, kind, &["alpha"]).is_empty());
    }
    let before = files(&home);
    assert!(remove_all(&home, &["codex_cli"]).is_empty());
    let after = files(&home);
    for (path, content) in &before {
        let codex = path.starts_with(".codex") || path.ends_with("agenthub-codex");
        assert_eq!(after.get(path) == Some(content), codex, "{path}");
    }
    assert!(home.join(".agenthub/skills/alpha/SKILL.md").exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_cut_run_leaves_nothing_behind() {
    let home = fresh("cut");
    assert!(sync(&home, "claude_code", &["alpha"]).is_empty());
    // A run cut between making the link and saving the manifest.
    let manifest = home.join(".agenthub/managed.json");
    let saved = std::fs::read_to_string(&manifest).unwrap();
    let mut record: serde_json::Value = serde_json::from_str(&saved).unwrap();
    let pending: BTreeMap<String, serde_json::Value> = record["files"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(key, _)| with_slashes(key).contains("skills/alpha"))
        .map(|(key, digest)| (key.clone(), digest.clone()))
        .collect();
    record["files"]
        .as_object_mut()
        .unwrap()
        .retain(|key, _| !with_slashes(key).contains("skills/alpha"));
    record["skills"] = json!({});
    std::fs::write(&manifest, record.to_string()).unwrap();
    write(&home, ".agenthub/pending.json", &json!(pending).to_string());
    let temporary = write(&home, ".agenthub/skills/alpha/.SKILL.md.1.2.tmp", "half");

    // A recent temporary may be a write in course: it is neither removed nor reported.
    assert!(remove_all(&home, &[]).is_empty());
    assert!(temporary.exists());
    assert!(!files(&home).contains_key(".claude/skills/alpha"));
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(&temporary)
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert!(remove_all(&home, &[]).is_empty());
    assert!(!home.join(".agenthub/skills/alpha").exists());
    assert!(!home.join(".agenthub/pending.json").exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_link_without_record_is_of_the_person() {
    let home = fresh("theirs");
    let target = home.join(".agenthub/skills/alpha");
    let link = home.join(".claude/skills/alpha");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    files::link(&target, &link);
    assert!(sync(&home, "claude_code", &["alpha"]).is_empty());
    assert!(remove_all(&home, &[]).is_empty());
    assert!(std::fs::symlink_metadata(&link).is_ok());
    std::fs::remove_dir_all(home).unwrap();
}

// Windows writes in a folder whose attributes are of only reading.
#[cfg(unix)]
#[test]
fn a_write_that_fails_is_not_left_in_course() {
    let home = fresh("failed");
    let directory = home.join(".gemini");
    std::fs::create_dir_all(&directory).unwrap();
    files::permit(&directory, 0o500);
    let drift = sync(&home, "gemini_cli", &[]);
    assert!(!drift.is_empty());
    assert!(!home.join(".agenthub/pending.json").exists());
    files::permit(&directory, 0o700);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_written_file_keeps_its_mark_and_its_open_last_line() {
    let home = fresh("mark");
    let config = write(&home, ".codex/config.toml", "\u{feff}a = 1\r\nb = 2");
    assert!(sync(&home, "codex_cli", &[]).is_empty());
    let written = std::fs::read_to_string(&config).unwrap();
    assert!(written.starts_with("\u{feff}a = 1\r\n"), "{written:?}");
    assert!(!written.ends_with('\n'), "{written:?}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_entry_of_the_hub_edited_by_the_person_stays() {
    let home = fresh("entry");
    let config = write(&home, ".claude.json", "{\"mine\": 1}\n");
    assert!(sync(&home, "claude_code", &[]).is_empty());
    let edited = std::fs::read_to_string(&config)
        .unwrap()
        .replace("\"/hub\"", "\"/theirs\"");
    std::fs::write(&config, edited).unwrap();
    let drift = remove_all(&home, &[]);
    assert!(!drift.is_empty());
    let left = std::fs::read_to_string(&config).unwrap();
    assert!(left.contains("\"/theirs\""), "{left}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_dropped_skill_goes_with_the_temporary_of_a_cut_write() {
    let home = fresh("leftover");
    assert!(sync(&home, "claude_code", &["alpha"]).is_empty());
    let temporary = write(&home, ".agenthub/skills/alpha/.SKILL.md.1.2.tmp", "half");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(&temporary)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let drift = sync(&home, "claude_code", &[]);
    assert!(drift.is_empty(), "{drift:?}");
    assert!(!home.join(".agenthub/skills/alpha").exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_hook_of_the_person_inside_a_group_of_the_hub_stays() {
    for existing in [true, false] {
        let home = fresh(if existing { "group" } else { "group-new" });
        let settings = home.join(".claude/settings.json");
        if existing {
            write(&home, ".claude/settings.json", "{\"model\": \"x\"}\n");
        }
        assert!(sync(&home, "claude_code", &[]).is_empty());
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        let own = json!({ "type": "command", "command": "echo mio" });
        value["hooks"]["Stop"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(own.clone());
        std::fs::write(&settings, value.to_string()).unwrap();
        assert!(remove_all(&home, &[]).is_empty());
        let left = std::fs::read_to_string(&settings).unwrap();
        assert!(!left.contains("--agenthub-memory-hook"), "{left}");
        let left: serde_json::Value = serde_json::from_str(&left).unwrap();
        assert_eq!(left["hooks"]["Stop"][0]["hooks"], json!([own]), "{left}");
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[test]
fn a_comment_keeps_a_file_the_hub_created() {
    for (index, above) in [true, false].into_iter().enumerate() {
        let home = fresh(&format!("comment-{index}"));
        let config = home.join(".codex/config.toml");
        assert!(sync(&home, "codex_cli", &[]).is_empty());
        let written = std::fs::read_to_string(&config).unwrap();
        let edited = if above {
            format!("# mi nota\n{written}")
        } else {
            format!("{written}# mi nota\n")
        };
        std::fs::write(&config, edited).unwrap();
        assert!(remove_all(&home, &[]).is_empty());
        let left = std::fs::read_to_string(&config).unwrap();
        assert_eq!(left.trim(), "# mi nota", "above: {above}");
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// Without a history of its own, as when 1.0.x connected the client.
fn connected_by_1_0(home: &Path, kind: &str) {
    assert!(sync(home, kind, &[]).is_empty());
    std::fs::remove_dir_all(home.join(".agenthub/history")).unwrap();
}

#[test]
fn what_was_written_while_1_0_was_connected_stays() {
    let moved = Endpoint {
        command: "/moved/hub".into(),
        ..endpoint()
    };
    let home = fresh("previous");
    let config = write(&home, ".codex/config.toml", "model = \"m\"\n");
    let json = write(&home, ".claude.json", "{\"big\": 9007199254740992}\n");
    for kind in ["codex_cli", "claude_code"] {
        connected_by_1_0(&home, kind);
    }
    let edit = |path: &Path, from: &str, to: &str| {
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.contains(from), "{content}");
        std::fs::write(path, content.replacen(from, to, 1)).unwrap();
    };
    edit(
        &config,
        "model = \"m\"",
        "# mi nota\nmodel = \"m\" # favorito",
    );
    edit(&json, "9007199254740992", "9007199254740993");
    for kind in ["codex_cli", "claude_code"] {
        assert!(sync_with(&home, kind, &[], &moved).is_empty());
    }
    assert!(remove_all(&home, &[]).is_empty());
    let left = std::fs::read_to_string(&config).unwrap();
    assert!(
        left.contains("# mi nota") && left.contains("# favorito"),
        "{left}"
    );
    let left = std::fs::read_to_string(&json).unwrap();
    assert!(left.contains("9007199254740993"), "{left}");
    std::fs::remove_dir_all(home).unwrap();
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn a_cut_disconnection_does_not_rewrite_a_restored_file() {
    let home = fresh("restored");
    write(&home, ".claude.json", "{ \"mine\":1.0 }");
    write(&home, ".codex/config.toml", "a   =   1\n");
    let before = files(&home);
    for kind in ["claude_code", "codex_cli"] {
        assert!(sync(&home, kind, &[]).is_empty());
    }
    let (record, kept) = (home.join(".agenthub"), fresh("restored-record"));
    copy_tree(&record, &kept);
    assert!(remove_all(&home, &[]).is_empty());
    assert_eq!(files(&home), before);
    // Cut after the files were restored and before anything about them was forgotten.
    std::fs::remove_dir_all(&record).unwrap();
    copy_tree(&kept, &record);
    assert!(remove_all(&home, &[]).is_empty());
    assert_eq!(files(&home), before);
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(kept).unwrap();
}

#[test]
fn a_cut_connection_keeps_the_format_of_the_first_copy() {
    let home = fresh("cut-connection");
    write(&home, ".claude.json", "{ \"mine\":1.0 }");
    let before = files(&home);
    assert!(sync(&home, "claude_code", &[]).is_empty());
    // Cut after the first copy was kept and before the file was replaced.
    std::fs::remove_dir_all(home.join(".agenthub/history")).unwrap();
    std::fs::remove_file(home.join(".agenthub/managed.json")).unwrap();
    write(&home, ".claude.json", "{ \"mine\":1.0 }");
    assert!(sync(&home, "claude_code", &[]).is_empty());
    assert!(remove_all(&home, &[]).is_empty());
    assert_eq!(files(&home)[".claude.json"], before[".claude.json"]);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn files_of_the_hub_without_record_go_only_as_the_hub_writes_them() {
    let files_of = [
        ("kiro", ".kiro/hooks/agenthub-memory.json"),
        ("opencode", ".config/opencode/plugins/agenthub-memory.js"),
    ];
    for (index, edited) in [false, true].into_iter().enumerate() {
        let home = fresh(&format!("unrecorded-{index}"));
        for (kind, file) in files_of {
            assert!(sync(&home, kind, &[]).is_empty());
            let path = home.join(file);
            if edited {
                let content = std::fs::read_to_string(&path).unwrap();
                // Still a file of the hub by its mark, no longer what the hub writes.
                std::fs::write(&path, format!("{content}\n \n")).unwrap();
            }
        }
        std::fs::remove_file(home.join(".agenthub/managed.json")).unwrap();
        let drift = remove_all(&home, &[]);
        for (_, file) in files_of {
            assert_eq!(home.join(file).exists(), edited, "{file}");
            let told = drift.iter().any(|item| with_slashes(item).contains(file));
            assert_eq!(told, edited, "{file}: {drift:?}");
        }
        std::fs::remove_dir_all(home).unwrap();
    }
}
