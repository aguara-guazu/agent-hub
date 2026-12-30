//! The library scan and the unmanaged inventory against those of 1.0.x, over a synthetic home.
//! Needs `node` and `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]
#![cfg(unix)]

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use hub_daemon::adapters::CLI_KINDS;
use hub_daemon::config::System;
use hub_daemon::external_skills::{scan_digest, scan_external_skills};
use hub_daemon::unmanaged::read_unmanaged;
use serde_json::{Value, json};

fn write(home: &Path, relative: &str, content: &str) -> PathBuf {
    let path = home.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    path
}

fn populate(home: &Path) {
    write(
        home,
        ".agents/skills/alpha/SKILL.md",
        "---\nname: Alpha\ndescription: >\n  two\n  lines\n---\n\n\nbody\n",
    );
    write(home, ".agents/skills/alpha/scripts/run.sh", "echo");
    write(home, ".agents/skills/Zeta/SKILL.md", "no header\r\n");
    write(
        home,
        ".agents/skills/titled/SKILL.md",
        "---\ntitle: 'T'\nname: n\n---\nx",
    );
    write(home, ".agents/skills/empty/readme", "x");
    write(home, ".agents/skills/.hidden/SKILL.md", "x");
    write(home, ".agents/skills/loose", "x");
    symlink(
        home.join(".agents/skills/alpha"),
        home.join(".agents/skills/linked"),
    )
    .unwrap();
    write(
        home,
        ".agents/.skill-lock.json",
        r#"{"skills":{"alpha":{"source":"owner/repo"},"Zeta":{"source":3}}}"#,
    );
    write(
        home,
        ".claude.json",
        r#"{"mcpServers":{"hub":{},"zed":{"env":{"T":"s"}},"Abc":{}}}"#,
    );
    write(
        home,
        ".codex/config.toml",
        "[mcp_servers.hub]\ncommand='h'\n[mcp_servers.mine]\ncommand='m'\n",
    );
    write(home, ".gemini/settings.json", "{\"mcpServers\":\n  {");
    write(
        home,
        ".gemini/config/mcp_config.json",
        r#"{"mcpServers":{"a":{}}}"#,
    );
    write(
        home,
        ".gemini/antigravity/mcp_config.json",
        r#"{"mcpServers":{"old":{}}}"#,
    );
    write(
        home,
        ".config/opencode/opencode.json",
        r#"{"mcp":{"o":{}}}"#,
    );
    let locked = write(home, ".kiro/settings/mcp.json", "{}");
    std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    write(home, ".claude/skills/personal/SKILL.md", "x");
    write(home, ".claude/skills/file", "x");
    write(home, ".agenthub/skills/kept/SKILL.md", "x");
    symlink(
        home.join(".agenthub/skills/kept"),
        home.join(".claude/skills/kept"),
    )
    .unwrap();
    symlink(
        "../../.agents/skills/alpha",
        home.join(".claude/skills/alpha"),
    )
    .unwrap();
    write(home, ".codex/skills", "not a folder");
    // A copy the hub made where it could not link.
    write(home, ".claude/skills/copied/SKILL.md", "x");
    let roots = json!({ home.join(".claude/skills").to_string_lossy(): ["copied"] });
    let manifest = json!({ "files": {}, "skills": roots });
    write(home, ".agenthub/managed.json", &manifest.to_string());
}

#[test]
fn inventories_as_in_1_0_x() {
    let root = std::env::temp_dir().join(format!("hub-inventory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let home = hub_js::path::realpath_sync(&root).unwrap();
    populate(&home);
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let output = Command::new("node")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inventory-reference.mjs"))
        .arg(&home)
        .env("REPOSITORY", repository.canonicalize().unwrap())
        .env("HOME", &home)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();

    let none = |_: &str| None;
    let system = System {
        env: &none,
        home: home.clone(),
    };
    let value = |found: &hub_js::JsValue| -> Value {
        serde_json::from_str(&hub_js::stringify(found)).unwrap()
    };
    let scan = scan_external_skills(&home).unwrap();
    let skills: Vec<Value> = scan.skills.iter().map(|s| value(&s.to_value())).collect();
    let ignored: Vec<Value> = scan
        .ignored
        .iter()
        .map(|(name, reason)| json!({ "name": name, "reason": reason }))
        .collect();
    assert_eq!(
        json!({ "root": scan.root, "skills": skills, "ignored": ignored }),
        expected["scan"]
    );
    assert_eq!(json!(scan_digest(&scan)), expected["digest"]);
    for (index, kind) in CLI_KINDS.iter().enumerate() {
        let found = read_unmanaged(&system, kind, &home, "1970-01-01T00:00:00.000Z");
        assert_eq!(value(&found), expected["inventories"][index], "{kind}");
    }
    std::fs::remove_dir_all(home).unwrap();
}
