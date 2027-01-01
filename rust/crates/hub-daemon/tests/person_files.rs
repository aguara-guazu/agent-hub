//! Where the Rust daemon keeps more of the files of the person than 1.0.2 does.

#![allow(clippy::unwrap_used)]

#[path = "../../hub-memory/tests/common/files.rs"]
mod files;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hub_daemon::adapters::{
    Applied, Edit, Endpoint, Manifest, Region, RegionKind, apply_changes, cleanup, plan,
    plan_memory_hooks, read_drift, sweep_stale_temporaries,
};
use hub_daemon::config::System;
use hub_js::JsValue;
use serde_json::{Value, json};

fn fresh(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("hub-person-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    hub_js::path::realpath_sync(&root).unwrap()
}

fn write(home: &Path, relative: &str, content: &str, mode: u32) -> PathBuf {
    let path = home.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    files::permit(&path, mode);
    path
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn mode(path: &Path) -> u32 {
    files::mode(path)
}

fn value(json: &Value) -> JsValue {
    hub_js::parse(&json.to_string()).unwrap()
}

fn endpoint(command: &str) -> Endpoint {
    Endpoint {
        command: command.into(),
        args: vec!["gateway".into()],
        ..Endpoint::default()
    }
}

fn planned(home: &Path, kind: &str, skills: &[&str], command: &str) -> hub_daemon::adapters::Plan {
    let none = |_: &str| None;
    let system = System {
        env: &none,
        home: "/nonexistent".into(),
    };
    let snapshot = value(&json!({
        "cli_kind": kind,
        "skills": skills.iter().map(|slug| json!({ "slug": slug, "body": "b" })).collect::<Vec<_>>(),
        "denied": [{ "resource_type": "mcp_tool", "slug": "a/b" }],
    }));
    plan(&system, kind, &snapshot, &endpoint(command), home, &[])
}

fn sync(home: &Path, kind: &str, skills: &[&str], command: &str) -> (Applied, Vec<String>) {
    let planned = planned(home, kind, skills, command);
    let applied = apply_changes(&planned.changes).unwrap();
    let drift = planned
        .drift
        .iter()
        .chain(&applied.drift)
        .map(|item| item.describe())
        .collect();
    (applied, drift)
}

#[test]
fn big_integers_repeated_keys_and_permissions_stay() {
    let home = fresh("json");
    let original = r#"{"id":12345678901234567890,"a":1,"a":2,"small":1.50,"mcpServers":{"mine":{},"hub":null,"mine":{"x":1}}}"#;
    let config = write(&home, ".claude.json", original, 0o640);
    let (_, drift) = sync(&home, "claude_code", &[], "/hub");
    assert!(drift.is_empty(), "{drift:?}");
    let written = read(&config);
    for kept in [
        "12345678901234567890",
        "\"a\":1,",
        "\"a\":2,",
        "\"small\":1.50,",
        "\"x\":1",
    ] {
        assert!(written.contains(kept), "{kept} in {written}");
    }
    assert_eq!(written.matches("\"mine\"").count(), 2);
    if cfg!(unix) {
        assert_eq!(mode(&config), 0o640);
        assert_eq!(mode(&home.join(".claude/settings.json")), 0o600);
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_unexpected_type_is_reported_and_left() {
    let home = fresh("types");
    for (servers, permissions) in [("[1]", "\"none\""), ("null", "{\"deny\":{}}")] {
        let config = format!("{{\"mcpServers\":{servers}}}");
        let settings = format!("{{\"permissions\":{permissions}}}");
        let paths = [
            write(&home, ".claude.json", &config, 0o600),
            write(&home, ".claude/settings.json", &settings, 0o600),
        ];
        let (applied, drift) = sync(&home, "claude_code", &[], "/hub");
        assert_eq!(drift.len(), 2, "{drift:?}");
        assert!(applied.written.is_empty());
        assert_eq!([read(&paths[0]), read(&paths[1])], [config, settings]);
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_read_only_file_and_one_that_is_not_text_are_not_written() {
    let home = fresh("readonly");
    let config = write(&home, ".gemini/settings.json", "{}", 0o400);
    let (applied, drift) = sync(&home, "gemini_cli", &[], "/hub");
    assert!(
        applied.written.is_empty() && drift[0].contains("es de solo lectura"),
        "{drift:?}"
    );
    assert_eq!(read(&config), "{}");
    files::permit(&config, 0o600);
    std::fs::write(&config, [b'{', 0xff, b'}']).unwrap();
    let (applied, drift) = sync(&home, "gemini_cli", &[], "/hub");
    assert!(
        applied.written.is_empty() && drift[0].contains("EILSEQ"),
        "{drift:?}"
    );
    assert_eq!(std::fs::read(&config).unwrap(), [b'{', 0xff, b'}']);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn what_changes_between_the_plan_and_the_write_is_kept() {
    let home = fresh("between");
    let config = write(&home, ".gemini/settings.json", "{\"a\":1}", 0o600);
    let changes = planned(&home, "gemini_cli", &[], "/hub").changes;
    write(
        &home,
        ".gemini/settings.json",
        "{\"a\":2,\"new\":true}",
        0o600,
    );
    let applied = apply_changes(&changes).unwrap();
    assert!(applied.drift.is_empty(), "{:?}", applied.drift);
    let written = read(&config);
    assert!(
        written.contains("\"a\":2") && written.contains("\"new\":true") && written.contains("/hub")
    );

    // What changes under the managed key is not overwritten.
    let changes = planned(&home, "gemini_cli", &[], "/other").changes;
    let edited = written.replace("/hub", "/mine");
    write(&home, ".gemini/settings.json", &edited, 0o600);
    let applied = apply_changes(&changes).unwrap();
    assert_eq!(applied.skipped.len(), 1);
    assert_eq!(read(&config), edited);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_skill_folder_keeps_what_the_hub_did_not_write() {
    let home = fresh("skill");
    sync(&home, "claude_code", &["alpha"], "/hub");
    let notes = write(&home, ".agenthub/skills/alpha/notes/mine.md", "mine", 0o600);
    let (applied, drift) = sync(&home, "claude_code", &[], "/hub");
    assert_eq!(read(&notes), "mine");
    assert!(!home.join(".agenthub/skills/alpha/SKILL.md").exists());
    assert!(std::fs::symlink_metadata(home.join(".claude/skills/alpha")).is_err());
    assert_eq!(drift.len(), 1, "{drift:?}");
    assert!(drift[0].contains("se quita solo lo propio"));
    assert_eq!(applied.removed.len(), 2, "{:?}", applied.removed);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_write_cut_before_the_manifest_is_still_of_the_hub() {
    let home = fresh("cut");
    sync(&home, "gemini_cli", &[], "/hub");
    let managed = home.join(".agenthub/managed.json");
    let recorded: Value = serde_json::from_str(&read(&managed)).unwrap();
    let pending = serde_json::to_string(&recorded["files"]).unwrap();
    // As left by a process that died between the rename and the save of the manifest.
    write(&home, ".agenthub/pending.json", &pending, 0o600);
    std::fs::remove_file(&managed).unwrap();
    let (applied, drift) = sync(&home, "gemini_cli", &[], "/hub");
    assert!(
        drift.is_empty() && applied.adopted.len() == 1,
        "{drift:?} {applied:?}"
    );
    assert!(!home.join(".agenthub/pending.json").exists());
    let none = |_: &str| None;
    let system = System {
        env: &none,
        home: "/nonexistent".into(),
    };
    assert!(read_drift(&system, "gemini_cli", &home).is_empty());
    let (applied, drift) = sync(&home, "gemini_cli", &[], "/newer");
    assert!(drift.is_empty() && applied.written.len() == 1, "{drift:?}");
    assert_eq!(Manifest::load(&home).files.len(), 1);
    std::fs::remove_dir_all(home).unwrap();
}

fn read_by_1_0_2(texts: &[String]) -> Vec<Value> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut child = Command::new("node")
        .arg(manifest.join("tests/fixtures/toml-reference.mjs"))
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = serde_json::to_string(texts).unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap()
}

#[test]
fn the_toml_table_is_found_however_it_was_written_and_the_rest_stays() {
    let region = Region::new(RegionKind::TomlTable, &["mcp_servers", "hub"], "");
    let desired = json!({ "command": "C:\\hub \u{1b}\u{7f}\"é", "args": ["a", "b"], "env": { "K": "1", "L": "2" } });
    let edit = Edit::Toml(value(&desired));
    let cases = [
        "",
        "# top\nmodel = \"x\" # mine\n\n[other]\nwhen = 1979-05-27T07:32:00Z\nbig = 0x10\n",
        "[mcp_servers]\nmine = { command = \"m\" }\nhub = { command = \"old\", gone = true }\n",
        "[mcp_servers]\nhub.command = \"old\"\nhub.args = []\n",
        "mcp_servers.hub.command = \"old\"\nmcp_servers.mine.command = \"m\"\nz = 1\n",
        "[mcp_servers.hub.env]\nK = \"0\" # why\nGONE = \"x\"\n[z]\na=1\n[mcp_servers.hub] # ours\n# about\ncommand = \"old\" # path\n",
        "[mcp_servers.mine]\ncommand = \"m\"\n",
        "mcp_servers = { mine = { command = \"m\" } }\n",
    ];
    let written: Vec<String> = cases
        .iter()
        .map(|case| {
            edit.render(Path::new("c.toml"), &region, Some(case))
                .unwrap()
        })
        .collect();
    let read = read_by_1_0_2(&written);
    let before = read_by_1_0_2(&cases.map(str::to_owned));
    for ((case, written), (mut read, mut before)) in
        cases.iter().zip(&written).zip(read.into_iter().zip(before))
    {
        assert_eq!(
            read["mcp_servers"]["hub"], desired,
            "{case}\n---\n{written}"
        );
        // Everything outside the table of the hub is the same.
        for side in [&mut read, &mut before] {
            if let Some(servers) = side.get_mut("mcp_servers").and_then(Value::as_object_mut) {
                servers.remove("hub");
                if servers.is_empty() {
                    side.as_object_mut().unwrap().remove("mcp_servers");
                }
            }
        }
        assert_eq!(read, before, "{case}\n---\n{written}");
        for comment in ["# top", "# mine", "# why", "# ours", "# about", "# path"] {
            assert_eq!(
                case.contains(comment),
                written.contains(comment),
                "{comment}\n{written}"
            );
        }
    }
}

#[test]
fn a_broken_or_foreign_toml_is_left() {
    let home = fresh("toml");
    for content in ["mcp_servers = 3\n", "[broken\nsecret = \"s3cr3t\""] {
        let config = write(&home, ".codex/config.toml", content, 0o600);
        let (applied, drift) = sync(&home, "codex_cli", &[], "/hub");
        assert!(applied.written.is_empty() && !drift.is_empty(), "{drift:?}");
        assert!(!drift.join(" ").contains("s3cr3t"));
        assert_eq!(read(&config), content);
    }
    std::fs::remove_dir_all(home).unwrap();
}

/// What a person may write that a rewrite of the whole file would change.
const UNUSUAL: [(&str, &str); 5] = [
    (
        "tabs",
        "{\n\t\"z\": 1.50,\n\t\"7\": 1E400,\n\t\"name\": \"caf\\u00e9 \\/\",\n\t\"list\": [1,2, 3],\n\t\"mcpServers\": {\n\t\t\"mine\": {\"command\":\"x\"}\n\t}\n}\n",
    ),
    (
        "one line",
        r#"{"b":0.10000000000000000001,"a":{ },"mcpServers":{}}"#,
    ),
    ("empty", "{}\n"),
    (
        "windows",
        "\u{feff}{\r\n    \"mcpServers\": {},\r\n    \"k\": [ ]\r\n}",
    ),
    (
        "spaced",
        "\n{ \"k\" : \"v\" ,\n\n  \"other\"  :  [ { \"a\":1 } ]   }\n\n",
    ),
];

fn disconnect(home: &Path) -> Vec<String> {
    let none = |_: &str| None;
    let system = System {
        env: &none,
        home: "/nonexistent".into(),
    };
    let applied = cleanup(&system, home, &[], cfg!(windows)).unwrap();
    applied.drift.iter().map(|item| item.describe()).collect()
}

#[test]
fn only_the_entries_of_the_hub_change_in_a_json_file() {
    for (name, original) in UNUSUAL {
        let home = fresh(name);
        let config = write(&home, ".claude.json", original, 0o600);
        for turn in 0..10 {
            let (_, drift) = sync(&home, "claude_code", &[], "/hub");
            assert!(drift.is_empty(), "{name}: {drift:?}");
            let written = read(&config);
            assert!(written.contains("\"/hub\""), "{name}: {written}");
            // Every line but the ones where the entry went stays.
            let lines: Vec<&str> = original.split_inclusive('\n').collect();
            let kept = lines.iter().filter(|line| written.contains(**line));
            assert!(kept.count() + 3 >= lines.len(), "{name}: {written}");
            for token in ["1.50", "1E400", "\\u00e9 \\/", "[1,2, 3]"] {
                assert_eq!(
                    written.contains(token),
                    original.contains(token),
                    "{written}"
                );
            }
            assert!(disconnect(&home).is_empty(), "{name}");
            assert_eq!(read(&config), original, "{name}, turn {turn}");
        }
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[test]
fn what_the_person_adds_while_connected_stays_as_they_wrote_it() {
    let home = fresh("edited");
    let original = "{\n\t\"z\": 1.50,\n\t\"mcpServers\": {\n\t\t\"mine\": {}\n\t}\n}\n";
    let config = write(&home, ".claude.json", original, 0o600);
    sync(&home, "claude_code", &[], "/hub");
    let edit = |text: &str| text.replace("\t\"z\": 1.50,", "\t\"z\": 1.50,\n\t\"new\":[ 2.0 ],");
    std::fs::write(&config, edit(&read(&config))).unwrap();
    assert!(disconnect(&home).is_empty());
    assert_eq!(read(&config), edit(original));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_file_found_empty_where_the_hub_had_written_is_left() {
    for empty in ["", " \n"] {
        let home = fresh("emptied");
        let config = write(&home, ".claude.json", "{\"mine\":1}", 0o600);
        sync(&home, "claude_code", &[], "/hub");
        std::fs::write(&config, empty).unwrap();
        let (applied, drift) = sync(&home, "claude_code", &[], "/hub");
        assert_eq!(read(&config), empty);
        assert!(
            !applied.written.contains(&config.display().to_string()),
            "{applied:?}"
        );
        assert!(
            drift.iter().any(|item| item.contains("está vacío")),
            "{drift:?}"
        );
        std::fs::remove_dir_all(home).unwrap();
    }
}

fn nobody(_: &str) -> Option<String> {
    None
}

fn old(path: &Path) {
    let at = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(at).unwrap();
}

#[test]
fn the_temporaries_of_a_disconnected_client_are_swept() {
    let home = fresh("orphans");
    let system = System {
        env: &nobody,
        home: "/nonexistent".into(),
    };
    let ours = [
        write(&home, "..claude.json.41.1700000000000.tmp", "{}", 0o600),
        write(&home, ".codex/.config.toml.41.1700000000000.tmp", "", 0o600),
        write(
            &home,
            ".claude/.settings.json.41.1700000000000.tmp",
            "{}",
            0o600,
        ),
    ];
    let theirs = [
        write(&home, ".claude.json.tmp.41.1700000000000", "{}", 0o600),
        write(&home, ".claude.json.41.1700000000000.tmp", "{}", 0o600),
        write(&home, "..claude.json.bak.tmp", "{}", 0o600),
        write(&home, "..other.json.41.1700000000000.tmp", "{}", 0o600),
    ];
    let recent = write(&home, "..claude.json.42.1700000000000.tmp", "{}", 0o600);
    ours.iter().chain(&theirs).for_each(|path| old(path));
    sweep_stale_temporaries(&system, &home);
    assert!(ours.iter().all(|path| !path.exists()));
    assert!(theirs.iter().chain([&recent]).all(|path| path.exists()));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_emptied_file_is_taken_again_once_it_is_filled_or_removed() {
    for filled in [Some("{\"mine\":2}"), None] {
        let home = fresh("refilled");
        let config = write(&home, ".claude.json", "{\"mine\":1}", 0o600);
        sync(&home, "claude_code", &[], "/hub");
        std::fs::write(&config, "").unwrap();
        let (_, drift) = sync(&home, "claude_code", &[], "/hub");
        assert!(
            drift.iter().any(|item| item.contains("borralo")),
            "{drift:?}"
        );
        match filled {
            Some(content) => std::fs::write(&config, content).unwrap(),
            None => std::fs::remove_file(&config).unwrap(),
        }
        let (_, drift) = sync(&home, "claude_code", &[], "/hub");
        assert!(drift.is_empty(), "{drift:?}");
        assert!(read(&config).contains("/hub"));
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[test]
fn a_client_with_an_emptied_file_is_disconnected_without_a_record_left() {
    for empty in ["", " \n"] {
        let home = fresh("emptied-gone");
        let config = write(&home, ".claude.json", "{\"mine\":1}", 0o600);
        sync(&home, "claude_code", &[], "/hub");
        std::fs::write(&config, empty).unwrap();
        assert!(disconnect(&home).is_empty());
        assert_eq!(read(&config), empty);
        let recorded = Manifest::load(&home).files;
        assert!(
            !recorded.keys().any(|key| key.contains(".claude.json")),
            "{recorded:?}"
        );
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[test]
fn only_the_skill_folders_the_hub_made_are_removed() {
    for had_one in [false, true] {
        let home = fresh("roots");
        let root = home.join(".claude/skills");
        if had_one {
            std::fs::create_dir_all(&root).unwrap();
        }
        sync(&home, "claude_code", &["alpha"], "/hub");
        assert!(root.join("alpha").exists());
        assert!(disconnect(&home).is_empty());
        assert_eq!(root.exists(), had_one);
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// A pass with the hooks of memory, which `tools` turns on.
fn hooks(home: &Path, kind: &str, tools: &[&str]) {
    let system = System {
        env: &nobody,
        home: "/nonexistent".into(),
    };
    let tools: Vec<_> = tools.iter().map(|name| json!({ "name": name })).collect();
    let snapshot = value(&json!({
        "agent_instance_id": "a1", "cli_kind": kind, "skills": [], "denied": [],
        "servers": [{ "tools": tools }],
    }));
    let mut gateway = endpoint("/hub");
    gateway.args = ["gateway", "--agent", "a1", "--state-dir", "/state"]
        .map(str::to_owned)
        .to_vec();
    let planned = plan_memory_hooks(&system, &snapshot, &gateway, home, cfg!(windows));
    apply_changes(&planned.changes).unwrap();
}

#[test]
fn hooks_turned_off_and_disconnected_leave_the_file_as_it_was() {
    let files = [
        ("claude_code", ".claude/settings.json"),
        ("codex_cli", ".codex/hooks.json"),
        ("gemini_cli", ".gemini/settings.json"),
    ];
    let originals = [
        "{\n\t\"theme\": 1\n}\n",
        "{\"hooks\":{}}",
        "{\"hooks\":{\"Other\":[],\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"x\"}]}]}}",
    ];
    for ((kind, file), original) in files
        .iter()
        .flat_map(|it| originals.map(|text| (*it, text)))
    {
        let home = fresh("hooks-off");
        let config = write(&home, file, original, 0o600);
        for _ in 0..10 {
            hooks(&home, kind, &["chat_join", "usage_status", "finish_notes"]);
            assert_ne!(read(&config), original, "{kind}: the hooks went in");
            hooks(&home, kind, &[]);
        }
        assert!(disconnect(&home).is_empty());
        assert_eq!(read(&config), original, "{kind}");
        std::fs::remove_dir_all(home).unwrap();
    }
}
