//! The files of each client. A client gets exactly one MCP server entry, the pointer to the local
//! gateway under the alias `hub`; the upstream definitions stay in the daemon.
//!
//! - Claude Code: `~/.claude.json` (`mcpServers`, not reloaded) and `~/.claude/settings.json`
//!   (`permissions.deny`, reread while running: the only way to turn a tool off at once).
//! - Codex: `~/.codex/config.toml`, table `mcp_servers.hub`; it has no deny list.
//! - Gemini CLI: `~/.gemini/settings.json`.
//! - Kiro: `~/.kiro/settings/mcp.json`, reread as soon as it is saved.
//! - Claude Desktop: stdio only, no skills from disk; documented for macOS and Windows.
//! - OpenCode: `~/.config/opencode/opencode.json`; `XDG_CONFIG_HOME` only for the real home.
//! - Antigravity: `~/.gemini/config/mcp_config.json`, plus the files of older installations.

use crate::paths::Under;
use std::path::{Path, PathBuf};

use hub_js::JsValue;

use super::apply::detect_drift;
use super::base::{Detection, Endpoint, denied_tool_names, pairs, push, stdio_entry};
use super::manifest::Manifest;
use super::plan::{DriftItem, Plan, Planner};
use super::region::{Region, RegionKind};
use super::skills::{plan_skills, skills_drift_targets, skills_root};
use crate::config::System;
use crate::js::{object, text};
use crate::naming::{SERVER_ALIAS, final_name_for};

const DESKTOP_CONFIG: &str = "claude_desktop_config.json";

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    let resolved = |path: &Path| hub_js::path::resolve(path).unwrap_or_else(|_| path.into());
    let (left, right) = (resolved(a), resolved(b));
    if cfg!(windows) {
        let lower = |path: PathBuf| path.to_string_lossy().to_lowercase();
        return lower(left) == lower(right);
    }
    left == right
}

fn trimmed(system: &System<'_>, name: &str) -> Option<String> {
    (system.env)(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn opencode_dir(system: &System<'_>, home: &Path) -> PathBuf {
    match trimmed(system, "XDG_CONFIG_HOME") {
        Some(xdg) if same_path(home, &system.home) => Path::new(&xdg).join("opencode"),
        _ => home.under(".config/opencode"),
    }
}

/// `%APPDATA%` or `%LOCALAPPDATA%` of the real user; its equivalent under another home.
fn windows_app_data(system: &System<'_>, home: &Path, scope: &str, variable: &str) -> PathBuf {
    match trimmed(system, variable) {
        Some(found) if same_path(home, &system.home) => PathBuf::from(found),
        _ => home.join("AppData").join(scope),
    }
}

/// Data directories of Claude Desktop in order of preference. An MSIX install reads the
/// `LocalCache` of its package first, and its suffix depends on the publisher:
/// <https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-behind-the-scenes>.
pub fn desktop_data_dirs(system: &System<'_>, home: &Path) -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        return vec![home.under("Library/Application Support/Claude")];
    }
    if !cfg!(windows) {
        return vec![home.under(".config/Claude")];
    }
    let packages = windows_app_data(system, home, "Local", "LOCALAPPDATA").join("Packages");
    let mut names: Vec<String> = std::fs::read_dir(&packages)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.to_ascii_lowercase().starts_with("claude_"))
        .collect();
    names.sort();
    let mut found: Vec<PathBuf> = names
        .into_iter()
        .map(|name| packages.join(name).under("LocalCache/Roaming/Claude"))
        .filter(|directory| directory.exists())
        .collect();
    found.push(windows_app_data(system, home, "Roaming", "APPDATA").join("Claude"));
    found
}

pub fn config_path(system: &System<'_>, cli_kind: &str, home: &Path) -> PathBuf {
    match cli_kind {
        "claude_code" => home.join(".claude.json"),
        "codex_cli" => home.under(".codex/config.toml"),
        "gemini_cli" => home.under(".gemini/settings.json"),
        "kiro" => home.under(".kiro/settings/mcp.json"),
        "opencode" => opencode_dir(system, home).join("opencode.json"),
        "antigravity" => home.under(".gemini/config/mcp_config.json"),
        _ => {
            let directories = desktop_data_dirs(system, home);
            let chosen = directories
                .iter()
                .find(|dir| dir.join(DESKTOP_CONFIG).exists())
                .or_else(|| directories.iter().find(|dir| dir.exists()))
                .or_else(|| directories.last());
            chosen.cloned().unwrap_or_default().join(DESKTOP_CONFIG)
        }
    }
}

/// The primary file of Antigravity and those of earlier installations that still exist.
fn antigravity_config_paths(home: &Path) -> Vec<PathBuf> {
    let legacy = ["antigravity", "antigravity-cli", "antigravity-ide"]
        .into_iter()
        .map(|name| home.join(".gemini").join(name).join("mcp_config.json"))
        .filter(|path| path.exists());
    std::iter::once(home.under(".gemini/config/mcp_config.json"))
        .chain(legacy)
        .collect()
}

/// Every configuration file of a client.
pub fn config_paths(system: &System<'_>, cli_kind: &str, home: &Path) -> Vec<PathBuf> {
    match cli_kind {
        "antigravity" => antigravity_config_paths(home),
        _ => vec![config_path(system, cli_kind, home)],
    }
}

pub fn skills_roots(system: &System<'_>, cli_kind: &str, home: &Path) -> Vec<PathBuf> {
    match cli_kind {
        "claude_desktop" => Vec::new(),
        "opencode" => vec![opencode_dir(system, home).join("skills")],
        "antigravity" => {
            let legacy = home.under(".gemini/antigravity/skills");
            let used =
                legacy.exists() || home.under(".gemini/antigravity/mcp_config.json").exists();
            let mut roots = vec![
                skills_root(cli_kind, home),
                home.under(".gemini/antigravity-cli/skills"),
            ];
            roots.extend(used.then_some(legacy));
            roots
        }
        _ => vec![skills_root(cli_kind, home)],
    }
}

pub fn detect(system: &System<'_>, cli_kind: &str, home: &Path) -> Option<Detection> {
    let config = config_path(system, cli_kind, home);
    let candidates: Vec<PathBuf> = match cli_kind {
        "claude_code" => vec![config.clone(), home.join(".claude")],
        "codex_cli" => vec![config.clone(), home.join(".codex")],
        "gemini_cli" => vec![config.clone()],
        "kiro" => vec![config.clone(), home.join(".kiro")],
        "opencode" => vec![config.clone(), opencode_dir(system, home)],
        "claude_desktop" => {
            if !cfg!(any(target_os = "macos", windows)) {
                return None;
            }
            std::iter::once(config.clone())
                .chain(desktop_data_dirs(system, home))
                .collect()
        }
        "antigravity" => {
            let mut found = vec![config.clone()];
            found.extend(
                ["antigravity", "antigravity-cli", "antigravity-ide"]
                    .map(|name| home.join(".gemini").join(name)),
            );
            found.extend(
                [
                    ".antigravity",
                    ".antigravity-ide",
                    "Applications/Antigravity.app",
                    "AppData/Local/Programs/Antigravity",
                    "AppData/Local/agy/bin/agy.exe",
                ]
                .map(|path| home.under(path)),
            );
            if cfg!(target_os = "macos") && same_path(home, &system.home) {
                found.extend(
                    [
                        "/Applications/Antigravity.app",
                        "/Applications/Antigravity IDE.app",
                    ]
                    .map(PathBuf::from),
                );
            }
            found
        }
        _ => return None,
    };
    let evidence = candidates.into_iter().find(|path| path.exists())?;
    Some(Detection {
        cli_kind: cli_kind.to_owned(),
        home: home.to_path_buf(),
        config_path: config,
        evidence,
    })
}

/// The only MCP server entry a client gets.
pub fn server_entry(cli_kind: &str, endpoint: &Endpoint) -> JsValue {
    let stdio = endpoint.is_stdio();
    let remote = |mut entry: JsValue, headers: &str| {
        if !endpoint.headers.is_empty() {
            push(&mut entry, headers, pairs(&endpoint.headers));
        }
        entry
    };
    let url = || text(&endpoint.url);
    match cli_kind {
        "claude_code" if stdio => {
            let mut entry = object([("type", text("stdio"))]);
            if let (JsValue::Object(entries), JsValue::Object(rest)) =
                (&mut entry, stdio_entry(endpoint))
            {
                entries.extend(rest);
            }
            entry
        }
        "claude_code" => remote(object([("type", text("http")), ("url", url())]), "headers"),
        "codex_cli" if stdio => {
            let mut entry = object([
                ("command", text(&endpoint.command)),
                ("args", endpoint.args_value()),
            ]);
            if !endpoint.env.is_empty() {
                push(&mut entry, "env", pairs(&endpoint.env));
            }
            entry
        }
        "codex_cli" => remote(object([("url", url())]), "http_headers"),
        "gemini_cli" if !stdio => remote(object([("httpUrl", url())]), "headers"),
        // `disabled` is always false: the web panel decides through the snapshot.
        "kiro" if stdio => {
            let mut entry = stdio_entry(endpoint);
            push(&mut entry, "disabled", JsValue::Bool(false));
            entry
        }
        "kiro" => remote(
            object([("url", url()), ("disabled", JsValue::Bool(false))]),
            "headers",
        ),
        "opencode" if stdio => {
            let command = std::iter::once(&endpoint.command).chain(&endpoint.args);
            let mut entry = object([
                ("type", text("local")),
                (
                    "command",
                    JsValue::Array(command.map(|part| text(part)).collect()),
                ),
                ("enabled", JsValue::Bool(true)),
            ]);
            if !endpoint.env.is_empty() {
                push(&mut entry, "environment", pairs(&endpoint.env));
            }
            entry
        }
        "opencode" => remote(
            object([
                ("type", text("remote")),
                ("url", url()),
                ("enabled", JsValue::Bool(true)),
            ]),
            "headers",
        ),
        "antigravity" if !stdio => remote(object([("serverUrl", url())]), "headers"),
        _ => stdio_entry(endpoint),
    }
}

fn mcp_keys(cli_kind: &str) -> [&'static str; 2] {
    let table = match cli_kind {
        "codex_cli" => "mcp_servers",
        "opencode" => "mcp",
        _ => "mcpServers",
    };
    [table, SERVER_ALIAS]
}

fn mcp_region(cli_kind: &str) -> Region {
    let kind = match cli_kind {
        "codex_cli" => RegionKind::TomlTable,
        _ => RegionKind::JsonValue,
    };
    Region::new(kind, &mcp_keys(cli_kind), "")
}

fn deny_prefix() -> String {
    final_name_for("claude_code", "")
}

/// What the adapter of one client wants changed. `gemini_endpoints` are those of the registered
/// Gemini clients: Antigravity recovers an exact copy of their connection, anything else there
/// stays drift.
pub fn plan(
    system: &System<'_>,
    cli_kind: &str,
    snapshot: &JsValue,
    endpoint: &Endpoint,
    home: &Path,
    gemini_endpoints: &[Endpoint],
) -> Plan {
    let manifest = Manifest::load(home);
    let planner = Planner {
        home,
        manifest: &manifest,
        cli_kind,
    };
    let keys = mcp_keys(cli_kind);
    let path = config_path(system, cli_kind, home);
    let entry = server_entry(cli_kind, endpoint);
    let mut plan = Plan::default();
    match cli_kind {
        "claude_code" => {
            let summary = "puntero al gateway en ~/.claude.json";
            plan.extend(planner.json_value(&path, &keys, Some(&entry), summary));
            plan.extend(planner.json_list(
                &home.under(".claude/settings.json"),
                &["permissions", "deny"],
                &deny_prefix(),
                &denied_tool_names(snapshot, cli_kind),
                "herramientas apagadas en ~/.claude/settings.json",
            ));
        }
        "codex_cli" => {
            let summary = "puntero al gateway en ~/.codex/config.toml";
            plan.extend(planner.toml_table(&path, &keys, &entry, summary));
        }
        "gemini_cli" => {
            let summary = "puntero al gateway en ~/.gemini/settings.json";
            plan.extend(planner.json_value(&path, &keys, Some(&entry), summary));
        }
        "kiro" => {
            let summary = "puntero al gateway en ~/.kiro/settings/mcp.json";
            plan.extend(planner.json_value(&path, &keys, Some(&entry), summary));
        }
        "opencode" => {
            let summary = "puntero al gateway en .config/opencode/opencode.json";
            plan.extend(planner.json_value(&path, &keys, Some(&entry), summary));
        }
        "claude_desktop" => {
            if endpoint.is_stdio() {
                let summary = format!("puntero al gateway en {DESKTOP_CONFIG}");
                plan.extend(planner.json_value(&path, &keys, Some(&entry), &summary));
            } else {
                let reason = format!(
                    "Claude Desktop sólo admite servers stdio en {DESKTOP_CONFIG}; el gateway http no se puede configurar ahí"
                );
                plan.drift
                    .push(DriftItem::new(&path, keys.join("."), reason));
            }
            return plan;
        }
        "antigravity" => {
            let trusted: Vec<JsValue> = gemini_endpoints
                .iter()
                .filter(|found| endpoint.is_stdio() && found.is_stdio())
                .map(stdio_entry)
                .collect();
            for path in antigravity_config_paths(home) {
                let summary = "Conexión de Antigravity al hub";
                plan.extend(planner.trusted_json_value(
                    &path,
                    &keys,
                    Some(&entry),
                    summary,
                    &trusted,
                    true,
                ));
            }
        }
        _ => return plan,
    }
    let roots = skills_roots(system, cli_kind, home);
    plan.extend(plan_skills(&planner, snapshot, &roots));
    plan
}

/// What the manifest says the hub left for one client and is no longer so.
pub fn read_drift(system: &System<'_>, cli_kind: &str, home: &Path) -> Vec<DriftItem> {
    let manifest = Manifest::load(home);
    let region = mcp_region(cli_kind);
    let mut targets: Vec<(PathBuf, Region)> = match cli_kind {
        "antigravity" => antigravity_config_paths(home)
            .into_iter()
            .map(|path| (path, region.clone()))
            .collect(),
        _ => vec![(config_path(system, cli_kind, home), region)],
    };
    if cli_kind == "claude_code" {
        let deny = Region::new(
            RegionKind::JsonPrefixedList,
            &["permissions", "deny"],
            &deny_prefix(),
        );
        targets.push((home.under(".claude/settings.json"), deny));
    }
    let roots = skills_roots(system, cli_kind, home);
    targets.extend(skills_drift_targets(&manifest, home, &roots));
    detect_drift(home, &targets)
}
