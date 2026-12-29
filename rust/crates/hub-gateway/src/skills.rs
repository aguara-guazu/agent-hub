//! `use_skill`: skills for a client that has no skills folder (part of `server.ts`).

use std::path::{Component, Path, PathBuf};

use hub_contracts::core::{CliKind, SKILL_FILENAME, SKILL_TOOL_NAME, render_skill_md};
use hub_js::JsValue;

use crate::js::{object, string};
use crate::policy::{ExposedSkill, SkillOrigin, SnapshotView};

/// Largest auxiliary file returned.
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Auxiliary files listed with a `SKILL.md`.
const MAX_LISTED_FILES: usize = 200;

/// Whether the client gets skills through a tool instead of a folder.
pub(crate) fn delivered_by_tool(cli_kind: &str) -> bool {
    CliKind::parse(cli_kind).is_some_and(|kind| !kind.file_skills())
}

fn walk(root: &Path, directory: &Path, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    names.sort_by(|a, b| hub_js::sort_compare(a, b));
    for name in names {
        if found.len() >= MAX_LISTED_FILES {
            return;
        }
        if name.starts_with('.') {
            continue;
        }
        let child = directory.join(&name);
        let Ok(info) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        if info.is_dir() {
            walk(root, &child, found);
        } else if info.is_file()
            && let Ok(relative) = child.strip_prefix(root)
        {
            let relative: Vec<_> = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect();
            let relative = relative.join("/");
            if relative != SKILL_FILENAME {
                found.push(relative);
            }
        }
    }
}

/// Auxiliary files of an external skill, relative to its folder, without hidden files or links.
pub(crate) fn list_files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    walk(root, root, &mut found);
    found
}

fn hidden(base: &Path, path: &Path) -> bool {
    path.strip_prefix(base).is_ok_and(|relative| {
        relative.components().any(|part| match part {
            Component::Normal(name) => name.to_string_lossy().starts_with('.'),
            _ => false,
        })
    })
}

/// An auxiliary file inside the folder of the skill, checked again after resolving links.
fn resolve_file(root: &str, file: &str) -> Result<PathBuf, String> {
    let unreadable = |error: std::io::Error| format!("could not read '{file}': {error}");
    let base = hub_js::path::realpath_sync(Path::new(root)).map_err(unreadable)?;
    let outside = || format!("'{file}' is outside the skill folder");
    let unavailable = || format!("'{file}' is not available");
    let target = hub_js::path::resolve(&base.join(file)).map_err(unreadable)?;
    if !target.starts_with(&base) {
        return Err(outside());
    }
    if hidden(&base, &target) {
        return Err(unavailable());
    }
    if !target.exists() {
        return Err(format!("the skill has no file '{file}'"));
    }
    let real = hub_js::path::realpath_sync(&target).map_err(unreadable)?;
    if !real.starts_with(&base) {
        return Err(format!("'{file}' points outside the skill folder"));
    }
    if hidden(&base, &real) {
        return Err(unavailable());
    }
    let info = std::fs::metadata(&real).map_err(unreadable)?;
    if !info.is_file() {
        return Err(format!("'{file}' is not a file"));
    }
    if info.len() > MAX_FILE_BYTES {
        return Err(format!(
            "'{file}' exceeds the {} KB limit",
            MAX_FILE_BYTES / 1024
        ));
    }
    Ok(real)
}

/// The text of an auxiliary file, or why it is not delivered.
pub(crate) fn read_file(skill: &ExposedSkill, file: &str) -> Result<String, String> {
    let path = resolve_file(&skill.source_path, file)?;
    let data = std::fs::read(path).map_err(|error| format!("could not read '{file}': {error}"))?;
    if data.contains(&0) {
        return Err(format!("'{file}' is binary and cannot be shown as text."));
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

/// The full `SKILL.md`: the file of an external skill, or the body of the snapshot.
fn markdown(skill: &ExposedSkill) -> String {
    if skill.source == SkillOrigin::External
        // The folder may be gone since the snapshot: the saved body still holds.
        && let Ok(bytes) = std::fs::read(Path::new(&skill.source_path).join(SKILL_FILENAME))
    {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    render_skill_md(
        &skill.slug,
        &skill.display_name,
        &skill.description,
        &skill.body,
    )
}

/// The answer to `use_skill` without a file.
pub(crate) fn document(skill: &ExposedSkill) -> String {
    let mut text = markdown(skill);
    if skill.source == SkillOrigin::External {
        let files = list_files(Path::new(&skill.source_path));
        if !files.is_empty() {
            let listed: Vec<String> = files.iter().map(|file| format!("- {file}")).collect();
            text.push_str(&format!(
                "\n\n---\nAuxiliary skill files (request with use_skill {{slug: '{}', file: <path>}}):\n{}\n",
                skill.slug,
                listed.join("\n")
            ));
        }
    }
    text
}

/// The definition of `use_skill` for a view that needs it.
pub(crate) fn tool(view: &SnapshotView) -> Option<JsValue> {
    if !delivered_by_tool(&view.cli_kind)
        || view.skills.is_empty()
        || view.tool(SKILL_TOOL_NAME).is_some()
    {
        return None;
    }
    let lines: Vec<String> = view
        .skills
        .iter()
        .map(|skill| {
            let summary = [&skill.description, &skill.display_name, &skill.slug]
                .into_iter()
                .find(|text| !text.is_empty())
                .map_or("", String::as_str);
            format!("- {}: {summary}", skill.slug)
        })
        .collect();
    let description = format!(
        "Enabled Agent Hub skills. If the task matches one, call with its slug BEFORE starting and follow the returned SKILL.md. \
         With 'file', returns that skill's auxiliary file (scripts, references) by relative path.\n\nSkills:\n{}",
        lines.join("\n")
    );
    let slugs = view
        .skills
        .iter()
        .map(|skill| string(&skill.slug))
        .collect();
    let slug = object([
        ("type", string("string")),
        ("description", string("Skill slug")),
        ("enum", JsValue::Array(slugs)),
    ]);
    let file = object([
        ("type", string("string")),
        (
            "description",
            string("Optional relative path of an auxiliary skill file"),
        ),
    ]);
    Some(object([
        ("name", string(SKILL_TOOL_NAME)),
        ("title", string("Use a skill")),
        ("description", string(&description)),
        (
            "inputSchema",
            object([
                ("type", string("object")),
                ("properties", object([("slug", slug), ("file", file)])),
                ("required", JsValue::Array(vec![string("slug")])),
                ("additionalProperties", JsValue::Bool(false)),
            ]),
        ),
    ]))
}
