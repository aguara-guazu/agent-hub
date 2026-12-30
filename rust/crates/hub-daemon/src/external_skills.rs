//! The library of skills of the person, `~/.agents/skills/<slug>/SKILL.md` (`external_skills.ts`).
//! It is the folder `npx skills add -g` keeps the single copy in; nothing is copied from it.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use hub_contracts::core::{SKILL_FILENAME, canonical_js, sha256};
use hub_contracts::skill_files::parse_frontmatter;
use hub_js::{JsString, JsValue};

use crate::adapters::{Region, Unreadable, region_digest};
use crate::js::{object, text};
use crate::paths::Under;

const EXTERNAL_SKILLS_DIR: &str = ".agents/skills";
const SKILL_LOCK_FILE: &str = ".agents/.skill-lock.json";
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
pub struct ExternalSkill {
    pub slug: String,
    pub display_name: String,
    pub description: String,
    pub body: String,
    pub tree_hash: String,
    pub source_path: String,
    pub source_ref: String,
}

impl ExternalSkill {
    /// The record the hub receives.
    pub fn to_value(&self) -> JsValue {
        object([
            ("slug", text(&self.slug)),
            ("display_name", text(&self.display_name)),
            ("description", text(&self.description)),
            ("body", text(&self.body)),
            ("tree_hash", text(&self.tree_hash)),
            ("source_path", text(&self.source_path)),
            ("source_ref", text(&self.source_ref)),
        ])
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExternalScan {
    pub root: PathBuf,
    pub skills: Vec<ExternalSkill>,
    /// Folders that are not reported: name and reason.
    pub ignored: Vec<(String, String)>,
}

pub fn external_skills_root(home: &Path) -> PathBuf {
    home.under(EXTERNAL_SKILLS_DIR)
}

/// Origin of each skill, as the lock file of `npx skills` records it.
fn read_lock(home: &Path) -> JsValue {
    fs::read(home.under(SKILL_LOCK_FILE))
        .ok()
        .and_then(|bytes| hub_js::parse(&String::from_utf8_lossy(&bytes)).ok())
        .unwrap_or(JsValue::Null)
}

fn source_of(lock: &JsValue, slug: &str) -> String {
    lock.get("skills")
        .and_then(|skills| skills.get(slug))
        .and_then(|entry| entry.get("source"))
        .and_then(JsValue::as_str_units)
        .map(JsString::to_string_lossy)
        .unwrap_or_default()
}

/// A folder without `SKILL.md`, hidden or linked is not a skill.
pub fn scan_external_skills(home: &Path) -> io::Result<ExternalScan> {
    let root = external_skills_root(home);
    let mut scan = ExternalScan {
        root: root.clone(),
        ..ExternalScan::default()
    };
    if !root.exists() {
        return Ok(scan);
    }
    let lock = read_lock(home);
    let mut names = Vec::new();
    for entry in fs::read_dir(&root)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort_by_key(|name| JsString::from(name.as_str()));
    for name in names {
        if name.starts_with('.') {
            continue;
        }
        let directory = root.join(&name);
        let Ok(info) = fs::symlink_metadata(&directory) else {
            continue;
        };
        if info.file_type().is_symlink() {
            scan.ignored
                .push((name, "es un enlace, no una carpeta propia".into()));
            continue;
        }
        if !info.is_dir() {
            continue;
        }
        let file = directory.join(SKILL_FILENAME);
        if !file.exists() {
            scan.ignored
                .push((name, format!("no tiene {SKILL_FILENAME}")));
            continue;
        }
        let content = match fs::read(&file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => {
                let reason = format!("no se pudo leer {SKILL_FILENAME}: {error}");
                scan.ignored.push((name, reason));
                continue;
            }
        };
        let digest = region_digest(&directory, &Region::tree())
            .map_err(|Unreadable(reason)| io::Error::other(reason))?;
        let Some(tree_hash) = digest else {
            continue;
        };
        let parsed = parse_frontmatter(&content);
        let field = |key: &str| {
            parsed
                .fields
                .get(key)
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let display_name = [field("title"), field("name")]
            .into_iter()
            .find(|found| !found.is_empty())
            .unwrap_or_else(|| name.clone());
        scan.skills.push(ExternalSkill {
            display_name,
            description: field("description"),
            body: parsed.body.trim_start_matches(['\r', '\n']).to_owned(),
            tree_hash,
            source_path: directory.to_string_lossy().into_owned(),
            source_ref: source_of(&lock, &name),
            slug: name,
        });
    }
    Ok(scan)
}

/// Fingerprint of a scan, so that an identical report is not sent twice.
pub fn scan_digest(scan: &ExternalScan) -> String {
    let skills = scan
        .skills
        .iter()
        .map(|skill| {
            JsValue::Array(vec![
                text(&skill.slug),
                text(&skill.tree_hash),
                text(&skill.source_ref),
            ])
        })
        .collect();
    sha256(canonical_js(&JsValue::Array(skills)).as_bytes())
}

/// Modification times of the library: its folder, each skill folder and each `SKILL.md`. Empty
/// while the folder does not exist.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LibraryStamp(BTreeMap<PathBuf, SystemTime>);

pub fn library_stamp(home: &Path) -> LibraryStamp {
    let mut stamp = LibraryStamp::default();
    let root = external_skills_root(home);
    let skills = fs::read_dir(&root)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|entry| {
            let folder = entry.path();
            let file = folder.join(SKILL_FILENAME);
            [folder, file]
        });
    for path in std::iter::once(root.clone()).chain(skills) {
        if let Ok(modified) = fs::metadata(&path).and_then(|info| info.modified()) {
            stamp.0.insert(path, modified);
        }
    }
    stamp
}

/// Calls `on_change` when the library changes, until `stop` is true. Other files of a skill are
/// left to the periodic read.
pub async fn watch_external_skills(
    home: &Path,
    stop: &tokio::sync::watch::Receiver<bool>,
    mut on_change: impl FnMut(),
) {
    let mut known = library_stamp(home);
    while !*stop.borrow() {
        tokio::time::sleep(WATCH_INTERVAL).await;
        let found = library_stamp(home);
        if found != known {
            known = found;
            on_change();
        }
    }
}
