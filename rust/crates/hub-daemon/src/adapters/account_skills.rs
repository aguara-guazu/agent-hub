//! Which skills of the snapshot are in the claude.ai account, read from the cache Claude Desktop
//! keeps under `local-agent-mode-sessions/skills-plugin/<org>/<user>/`. The hub never writes
//! there.

use crate::paths::Under;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use hub_contracts::core::{SKILL_FILENAME, canonical_json};
use hub_contracts::skill_files::parse_frontmatter;
use hub_js::JsValue;
use serde_json::{Map, Value, json};

use super::clients::desktop_data_dirs;
use super::region::{files_under, is_symlink, sha256};
use super::skills::snapshot_skills;
use crate::config::System;
use crate::js::{field, object, text};

const ACCOUNT_DIR: &str = "local-agent-mode-sessions/skills-plugin";
const ACCOUNT_MANIFEST: &str = "manifest.json";

/// Visible subdirectories, links to directories included.
fn directories(path: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    found.sort();
    found
}

/// The `skills` directory of each organization and user with a session.
fn account_dirs(system: &System<'_>, home: &Path) -> Vec<PathBuf> {
    desktop_data_dirs(system, home)
        .iter()
        .flat_map(|data| directories(&data.under(ACCOUNT_DIR)))
        .flat_map(|organization| directories(&organization))
        .filter(|user| user.join(ACCOUNT_MANIFEST).exists())
        .map(|user| user.join("skills"))
        .collect()
}

fn fingerprint(name: &str, description: &str, body: &str, files: Map<String, Value>) -> String {
    let value = json!({ "name": name, "description": description, "body": body, "files": files });
    sha256(canonical_json(&value).as_bytes())
}

/// What the model reads of a skill folder. It is compared parsed and not byte by byte because
/// claude.ai rewrites the frontmatter on upload.
fn folder_fingerprint(directory: &Path) -> Option<String> {
    let content = std::fs::read(directory.join(SKILL_FILENAME)).ok()?;
    let parsed = parse_frontmatter(&String::from_utf8_lossy(&content));
    let mut files = Map::new();
    for (relative, path) in files_under(directory).unwrap_or_default() {
        let hidden = relative.split('/').any(|part| part.starts_with('.'));
        if hidden || relative == SKILL_FILENAME || is_symlink(&path) {
            continue;
        }
        if let Ok(bytes) = std::fs::read(path) {
            files.insert(relative, sha256(&bytes).into());
        }
    }
    let named = |key: &str| parsed.fields.get(key).and_then(Value::as_str).unwrap_or("");
    Some(fingerprint(
        named("name"),
        named("description"),
        parsed.body.trim(),
        files,
    ))
}

/// The fingerprint of a skill as the hub exports it in the ZIP.
fn expected_fingerprint(skill: &JsValue) -> Option<String> {
    let source = field(skill, "source_path");
    if field(skill, "source") == "external" && !source.is_empty() {
        return folder_fingerprint(Path::new(&source));
    }
    let slug = field(skill, "slug");
    let description = [field(skill, "description"), field(skill, "display_name")]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_else(|| slug.clone());
    Some(fingerprint(
        &slug,
        &description,
        field(skill, "body").trim(),
        Map::new(),
    ))
}

/// Changes when the files that decide the report do, so that fingerprints are not computed on
/// every pass.
pub fn account_cache_stamp(system: &System<'_>, home: &Path) -> String {
    let mut parts = Vec::new();
    for skills in account_dirs(system, home) {
        let manifest = skills.with_file_name(ACCOUNT_MANIFEST);
        for path in [manifest, skills] {
            let modified = std::fs::metadata(&path)
                .and_then(|info| info.modified())
                .ok()
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok());
            let stamp = modified.map_or_else(
                || "-".to_owned(),
                // `mtimeMs` rounds in two steps; one division of the nanoseconds differs.
                |at| {
                    let millis = at.as_secs() as f64 * 1e3 + f64::from(at.subsec_nanos()) / 1e6;
                    hub_js::format_number(millis)
                },
            );
            parts.push(format!("{}:{stamp}", path.display()));
        }
    }
    parts.join("|")
}

/// `{checked_at, skills: [{slug, status}]}`; `None` when the app has no account cache.
pub fn read_account_skills(
    system: &System<'_>,
    snapshot: &JsValue,
    home: &Path,
    checked_at: &str,
) -> Option<JsValue> {
    let directories = account_dirs(system, home);
    if directories.is_empty() {
        return None;
    }
    let skills = snapshot_skills(snapshot)
        .iter()
        .filter_map(|skill| {
            let slug = field(skill, "slug");
            let cached = directories
                .iter()
                .map(|directory| directory.join(&slug))
                .find(|path| path.exists())?;
            let expected = expected_fingerprint(skill);
            let synced = expected.is_some() && expected == folder_fingerprint(&cached);
            let status = if synced { "synced" } else { "stale" };
            Some(object([("slug", text(&slug)), ("status", text(status))]))
        })
        .collect();
    let mut report = object([("checked_at", text(checked_at))]);
    super::base::push(&mut report, "skills", JsValue::Array(skills));
    Some(report)
}
