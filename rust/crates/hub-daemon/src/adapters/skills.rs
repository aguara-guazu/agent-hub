//! Skills on disk: each lives once in the store of the daemon, and every client sees it through a
//! link in its own root. What is removed comes from the manifest, never from listing a directory,
//! since personal skills live in those roots too.

use crate::paths::Under;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use hub_contracts::core::{SKILL_FILENAME, render_skill_md};
use hub_js::{JsString, JsValue};

use super::files::hub_dir;
use super::manifest::Manifest;
use super::plan::{DriftItem, Plan, Planner};
use super::region::{Region, region_digest, sha256};
use crate::js::{field, object, text};

/// The skills root of a client below the home. Claude Desktop loads none from disk.
fn root_of(cli_kind: &str) -> &'static str {
    match cli_kind {
        "claude_code" => ".claude/skills",
        "codex_cli" => ".codex/skills",
        "gemini_cli" => ".gemini/skills",
        "antigravity" => ".gemini/config/skills",
        "kiro" => ".kiro/skills",
        _ => ".config/opencode/skills",
    }
}

pub fn skills_root(cli_kind: &str, home: &Path) -> PathBuf {
    home.under(root_of(cli_kind))
}

pub fn store_root(home: &Path) -> PathBuf {
    hub_dir(home).join("skills")
}

pub fn store_file(home: &Path, slug: &str) -> PathBuf {
    store_root(home).join(slug).join(SKILL_FILENAME)
}

/// A slug is a directory name on every platform: Windows refuses its device names and drops a
/// trailing dot.
fn portable(slug: &str) -> bool {
    let inner = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let safe = slug.bytes().next().is_some_and(inner)
        && slug.bytes().all(|b| inner(b) || b"._-".contains(&b));
    let stem = slug.split('.').next().unwrap_or_default();
    let numbered = |name: &str| {
        stem.strip_prefix(name)
            .is_some_and(|rest| rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_digit()))
    };
    let reserved =
        ["con", "prn", "aux", "nul"].contains(&stem) || numbered("com") || numbered("lpt");
    safe && !reserved && !slug.ends_with('.')
}

/// The folder of an external skill, which is linked as it is.
fn external_source(skill: &JsValue) -> Option<String> {
    let source = skill.get("source").and_then(JsValue::as_str_units)?;
    let path = skill.get("source_path").and_then(JsValue::as_str_units)?;
    (source.to_string_lossy() == "external" && !path.units().is_empty())
        .then(|| path.to_string_lossy())
}

pub(crate) fn snapshot_skills(snapshot: &JsValue) -> &[JsValue] {
    match snapshot.get("skills") {
        Some(JsValue::Array(skills)) => skills,
        _ => &[],
    }
}

/// Plans the store, the links and the removals of the skills of a snapshot.
pub fn plan_skills(planner: &Planner<'_>, snapshot: &JsValue, roots: &[PathBuf]) -> Plan {
    let home = planner.home;
    let store = store_root(home);
    let mut plan = Plan::default();
    let mut wanted: BTreeMap<JsString, (String, &JsValue, Option<String>)> = BTreeMap::new();
    for skill in snapshot_skills(snapshot) {
        let slug = field(skill, "slug");
        if !portable(&slug) {
            plan.drift.push(DriftItem::new(
                &store,
                "slug",
                format!(
                    "la skill '{slug}' tiene un nombre que no puede ser carpeta; no se materializa"
                ),
            ));
            continue;
        }
        let external = external_source(skill);
        if let Some(path) = external.as_deref().filter(|path| !Path::new(path).exists()) {
            plan.drift.push(DriftItem::new(
                Path::new(path),
                "carpeta",
                format!("la skill externa '{slug}' ya no está en su carpeta; no se enlaza"),
            ));
            continue;
        }
        wanted.insert(slug.as_str().into(), (slug, skill, external));
    }

    let mut rendered = BTreeMap::new();
    for (slug, skill, external) in wanted.values() {
        if external.is_some() {
            continue;
        }
        let content = render_skill_md(
            slug,
            &field(skill, "display_name"),
            &field(skill, "description"),
            &field(skill, "body"),
        );
        let path = store_file(home, slug);
        let summary = format!("skill {slug} en el store del daemon");
        let mut written = planner.file_write(&path, content.clone(), 0o644, &summary);
        for change in &mut written.changes {
            change.skills_root = Some(store.clone());
            change.skill_slug = Some(slug.clone());
        }
        plan.extend(written);
        rendered.insert(slug.clone(), content);
    }

    for root in roots {
        for (slug, _, external) in wanted.values() {
            let path = root.join(slug);
            let (target, copy, summary) = match external {
                Some(source) => (
                    PathBuf::from(source),
                    None,
                    format!("skill {slug} (biblioteca) enlazada en {}", root.display()),
                ),
                None => {
                    let digest = rendered.get(slug).map(|c: &String| sha256(c.as_bytes()));
                    let entry = object([(SKILL_FILENAME, text(&digest.unwrap_or_default()))]);
                    (
                        store.join(slug),
                        Some(object([("tree", entry)])),
                        format!("skill {slug} disponible en {}", root.display()),
                    )
                }
            };
            let mut linked = planner.symlink(&path, &target, copy, &summary);
            for change in &mut linked.changes {
                change.skills_root = Some(root.clone());
                change.skill_slug = Some(slug.clone());
            }
            plan.extend(linked);
        }
    }

    let slugs: Vec<&String> = wanted.values().map(|(slug, ..)| slug).collect();
    plan.extend(plan_removals(planner, roots, &slugs));
    plan
}

/// Removes only what the manifest says the hub put.
fn plan_removals(planner: &Planner<'_>, roots: &[PathBuf], wanted: &[&String]) -> Plan {
    let home = planner.home;
    let store = store_root(home);
    // Links recorded by older versions in the shared root; personal skills there survive.
    let legacy: Vec<PathBuf> = match planner.cli_kind {
        "codex_cli" | "gemini_cli" => vec![home.under(".agents/skills")],
        _ => Vec::new(),
    };
    let mut plan = Plan::default();
    for root in roots.iter().chain(&legacy).chain([&store]) {
        for slug in planner.manifest.claimed_skills(root) {
            if wanted.contains(&&slug) && !legacy.contains(root) {
                continue;
            }
            if *root == store {
                // The link of another client is a live reference.
                let referenced = planner.manifest.skills.iter().any(|(other, slugs)| {
                    let other = Path::new(other);
                    other != store
                        && !roots.iter().any(|root| root == other)
                        && !legacy.iter().any(|root| root == other)
                        && slugs.contains(&slug)
                });
                if referenced {
                    continue;
                }
                let file = store_file(home, &slug);
                let region = Region::tree();
                let expected = planner.manifest.digest_for(&file, &region);
                let found = match region_digest(&file, &region) {
                    Ok(found) => found,
                    Err(error) => {
                        plan.drift
                            .push(DriftItem::new(&file, region.label(), error.0));
                        continue;
                    }
                };
                if expected.is_some() && found.is_some() && expected != found.as_deref() {
                    let reason = "salió del snapshot pero está editado a mano; no se borra";
                    plan.drift.push(
                        DriftItem::new(&file, region.label(), reason)
                            .digests(expected, found.as_deref()),
                    );
                    continue;
                }
            }
            let summary = format!("skill {slug} salió del snapshot");
            let mut removed = planner.delete(&root.join(&slug), &summary);
            for change in &mut removed.changes {
                change.skills_root = Some(root.clone());
                change.skill_slug = Some(slug.clone());
            }
            plan.extend(removed);
        }
    }
    plan
}

pub fn skills_drift_targets(
    manifest: &Manifest,
    home: &Path,
    roots: &[PathBuf],
) -> Vec<(PathBuf, Region)> {
    let store = manifest
        .skills_for(&store_root(home))
        .into_iter()
        .map(|slug| store_file(home, &slug));
    let linked = roots.iter().flat_map(|root| {
        manifest
            .skills_for(root)
            .into_iter()
            .map(|slug| root.join(slug))
    });
    store
        .chain(linked)
        .map(|path| (path, Region::tree()))
        .collect()
}
