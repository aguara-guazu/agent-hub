//! Removes what the hub put in the files of the clients that are no longer connected; with no
//! client left, everything. A file nobody else wrote to goes back to its first content byte for
//! byte; otherwise only the region of the hub is taken out. What the person edited inside an
//! entry or a skill of the hub is reported and left.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use hub_js::{JsString, KeyOrder};

use super::apply::{Applied, delete, is_stale};
use super::base::CLI_KINDS;
use super::clients::{config_path, same_path, skills_roots};
use super::document::Document;
use super::files::{self, History};
use super::hooks::{hook_paths, written_by_hub};
use super::manifest::Manifest;
use super::plan::{Action, DriftItem, Edit, FileChange, of_the_person};
use super::region::{
    Region, RegionKind, Unreadable, config_bytes, config_file, decode, read_region, region_digest,
};
use super::skills::store_root;
use super::toml;
use crate::config::System;
use crate::naming::SERVER_ALIAS;

/// Key of the hooks of Antigravity.
const ANTIGRAVITY_HOOKS: &str = "agenthub-memory";
const HOOK_MARK: &str = "--agenthub-memory-hook";

/// A managed region and the manifest key that records it, when one does.
type Managed = (Option<String>, Region);

/// Where the connected clients keep what is of the hub.
struct Kept {
    files: Vec<PathBuf>,
    roots: Vec<PathBuf>,
}

impl Kept {
    fn of(system: &System<'_>, home: &Path, connected: &[&str], windows: bool) -> Self {
        let mut files = Vec::new();
        let mut roots = Vec::new();
        for kind in connected {
            files.push(config_path(system, kind, home));
            files.extend(hook_paths(system, kind, home, windows));
            roots.extend(skills_roots(system, kind, home));
        }
        Self { files, roots }
    }

    fn holds(&self, path: &Path) -> bool {
        self.files.iter().any(|kept| same_path(kept, path))
            || self.roots.iter().any(|root| path.starts_with(root))
    }
}

/// Whether `path` is a configuration, hook or skill file of a client.
pub fn belongs_to(
    system: &System<'_>,
    home: &Path,
    cli_kind: &str,
    windows: bool,
    path: &Path,
) -> bool {
    Kept::of(system, home, &[cli_kind], windows).holds(path)
}

/// `path#kind:keys:prefix`.
fn parse_key(key: &str) -> Option<(PathBuf, Region)> {
    let (path, region) = key.rsplit_once('#')?;
    let mut parts = region.splitn(3, ':');
    let kind = match parts.next()? {
        "json_value" => RegionKind::JsonValue,
        "json_prefixed_list" => RegionKind::JsonPrefixedList,
        "json_hooks" => RegionKind::JsonHooks,
        "toml_table" => RegionKind::TomlTable,
        "tree" => RegionKind::Tree,
        _ => return None,
    };
    let keys: Vec<&str> = parts
        .next()?
        .split('.')
        .filter(|key| !key.is_empty())
        .collect();
    Some((PathBuf::from(path), Region::new(kind, &keys, parts.next()?)))
}

/// Regions of a client that 1.0.x left without a record, recognised by what they hold. Deny
/// rules are removed only when recorded: the person may write their own.
fn marked(system: &System<'_>, home: &Path, windows: bool) -> Vec<(PathBuf, Region)> {
    let mut found = Vec::new();
    for kind in CLI_KINDS {
        let table = match kind {
            "codex_cli" => ("mcp_servers", RegionKind::TomlTable),
            "opencode" => ("mcp", RegionKind::JsonValue),
            _ => ("mcpServers", RegionKind::JsonValue),
        };
        let server = Region::new(table.1, &[table.0, SERVER_ALIAS], "");
        let config = config_path(system, kind, home);
        let launches_the_gateway = read_region(&config, &server).is_ok_and(|entry| {
            entry.is_some_and(|entry| {
                let text = hub_js::stringify(&entry);
                ["\"gateway\"", "\"--agent\"", "\"--state-dir\""]
                    .iter()
                    .all(|word| text.contains(word))
            })
        });
        if launches_the_gateway {
            found.push((config, server));
        }
        let hooks = Region::new(RegionKind::JsonHooks, &["hooks"], "");
        let antigravity = Region::new(RegionKind::JsonValue, &[ANTIGRAVITY_HOOKS], "");
        for path in hook_paths(system, kind, home, windows) {
            let json = path
                .extension()
                .is_some_and(|extension| extension == "json");
            // The files of Kiro and OpenCode are whole files of the hub.
            let whole = path
                .file_stem()
                .is_some_and(|stem| stem == ANTIGRAVITY_HOOKS);
            let present = |region: &Region| matches!(read_region(&path, region), Ok(Some(_)));
            if whole {
                let ours =
                    std::fs::read_to_string(&path).is_ok_and(|text| text.contains(HOOK_MARK));
                if ours {
                    found.push((path, Region::tree()));
                }
            } else if json && present(&hooks) {
                found.push((path, hooks.clone()));
            } else if json && kind == "antigravity" && present(&antigravity) {
                found.push((path, antigravity.clone()));
            }
        }
    }
    found
}

fn at<'a>(document: Option<&'a Document>, keys: &[JsString]) -> Option<&'a Document> {
    keys.iter()
        .try_fold(document?, |found, key| found.get(&key.to_string_lossy()))
}

fn empty(document: &Document) -> bool {
    match document {
        Document::Object(entries) => entries.is_empty(),
        Document::Array(items) => items.is_empty(),
        Document::Scalar(_) => false,
    }
}

/// Drops the containers that the removal left empty and that the file did not have at first.
fn prune(
    before: &Document,
    after: &mut Document,
    original: Option<&Document>,
    keys: &mut Vec<JsString>,
) {
    let Document::Object(entries) = after else {
        return;
    };
    entries.retain_mut(|(key, value)| {
        let Some(previous) = before.get(&key.to_string_lossy()) else {
            return true;
        };
        keys.push(key.clone());
        prune(previous, value, original, keys);
        let emptied = empty(value) && !empty(previous) && at(original, keys).is_none();
        keys.pop();
        !emptied
    });
}

/// `current` without the given regions.
fn without(
    path: &Path,
    regions: &[Region],
    current: &str,
    original: Option<&str>,
) -> Result<String, Unreadable> {
    if regions
        .iter()
        .any(|region| region.kind == RegionKind::TomlTable)
    {
        let mut document = toml::parse(path, current)?;
        let first = original.and_then(|text| toml::parse(path, text).ok());
        for region in regions {
            toml::remove(&mut document, &region.key_path, &|keys| {
                first
                    .as_ref()
                    .is_some_and(|first| toml::lookup(first, keys).is_some())
            });
        }
        return Ok(document.to_string());
    }
    let mut content = current.to_owned();
    for region in regions {
        let edit = match region.kind {
            RegionKind::JsonValue => Edit::JsonValue(None),
            RegionKind::JsonPrefixedList => Edit::JsonList(Vec::new()),
            RegionKind::JsonHooks => Edit::JsonHooks(Vec::new()),
            RegionKind::TomlTable | RegionKind::Tree => continue,
        };
        content = edit.render(path, region, Some(&content))?;
    }
    let parse = |text: &str| Document::parse(text).ok();
    let (Some(before), Some(mut after)) = (parse(current), parse(&content)) else {
        return Ok(content);
    };
    let original = original.and_then(parse);
    prune(&before, &mut after, original.as_ref(), &mut Vec::new());
    Ok(after.to_text_over(&content))
}

/// What of `original` is of the person: without the hook groups of the hub, nor what only held
/// them.
fn of_the_original(original: &str) -> Option<Document> {
    let mut document = Document::parse(original).ok()?;
    let mut only_ours = false;
    if let Some(events) = document.get_mut("hooks").and_then(Document::as_object_mut)
        && !events.is_empty()
    {
        events.retain_mut(|(_, groups)| {
            let Document::Array(groups) = groups else {
                return true;
            };
            let had = !groups.is_empty();
            *groups = groups.iter().filter_map(of_the_person).collect();
            !had || !groups.is_empty()
        });
        only_ours = events.is_empty();
    }
    if only_ours {
        document.remove("hooks");
    }
    Some(document)
}

/// `content` without the empty lists and objects that turning hooks and rules off left, which
/// the person did not have.
fn without_leftovers(content: String, original: &str) -> String {
    let (Some(mut document), Some(person)) =
        (Document::parse(&content).ok(), of_the_original(original))
    else {
        return content;
    };
    let before = document.clone();
    for key in ["hooks", "permissions"] {
        let theirs = person.get(key);
        let Some(found) = document.get_mut(key) else {
            continue;
        };
        if let Some(entries) = found.as_object_mut() {
            entries.retain(|(name, value)| {
                let kept = theirs.and_then(|theirs| theirs.get(&name.to_string_lossy()));
                !empty(value) || kept.is_some()
            });
        }
        if empty(found) && theirs.is_none() {
            document.remove(key);
        }
    }
    match document == before {
        true => content,
        false => document.to_text_over(&content),
    }
}

/// The document with its keys in one order and the last value of each, as `JSON.parse` takes
/// them. Numbers keep their written form: large integers differ by their digits.
fn canonical(document: Document) -> Document {
    match document {
        Document::Scalar(raw) => Document::Scalar(raw),
        Document::Array(items) => Document::Array(items.into_iter().map(canonical).collect()),
        Document::Object(entries) => {
            let ordered: BTreeMap<Vec<u16>, (JsString, Document)> = entries
                .into_iter()
                .map(|(key, value)| (key.units().to_vec(), (key, canonical(value))))
                .collect();
            Document::Object(ordered.into_values().collect())
        }
    }
}

/// Whether two contents hold the same data.
fn same_data(path: &Path, toml_file: bool, left: &str, right: &str) -> bool {
    if toml_file {
        let data = |content: &str| {
            let parsed = toml::parse(path, content).ok()?;
            let plain = toml::plain(&parsed);
            Some(hub_js::canonical(&plain, KeyOrder::CodeUnits))
        };
        return data(left).is_some_and(|left| Some(left) == data(right));
    }
    let data = |content: &str| {
        if content.trim().is_empty() {
            return Some(Document::empty());
        }
        Document::parse(content).ok().map(canonical)
    };
    data(left).is_some_and(|left| Some(left) == data(right))
}

/// Takes the regions of the hub out of one configuration file. `true` when none is left.
fn clean_file(
    home: &Path,
    path: &Path,
    regions: &[Region],
    applied: &mut Applied,
) -> Result<bool, Unreadable> {
    let Some(bytes) = config_bytes(path)? else {
        return Ok(true);
    };
    let io_error = |error: io::Error| Unreadable(format!("no se pudo aplicar el cambio: {error}"));
    let target = config_file(path)?.unwrap_or_else(|| path.to_path_buf());
    let current = decode(path, bytes.clone())?;
    let history = History::of(home, path);
    let original_bytes = history.original();
    let original = original_bytes
        .clone()
        .and_then(|found| decode(path, found).ok());
    let next = without(path, regions, &current, original.as_deref())?;
    let toml_file = regions
        .iter()
        .any(|region| region.kind == RegionKind::TomlTable);
    let first = match history.created() {
        true => Some("{}"),
        false => original.as_deref(),
    };
    let next = match first {
        Some(first) if !toml_file => without_leftovers(next, first),
        _ => next,
    };
    let shown = path.to_string_lossy().into_owned();
    if files::is_read_only(&target) {
        return Err(Unreadable(format!(
            "{shown} es de solo lectura; el hub no lo escribe"
        )));
    }
    // A comment is of the person; a JSON file cannot hold one.
    let nothing_left = if toml_file {
        next.trim().is_empty()
    } else {
        same_data(path, toml_file, &next, "")
    };
    if history.created() && nothing_left {
        files::remove_path(path).map_err(io_error)?;
        applied.removed.push(shown);
        history.close().map_err(io_error)?;
        return Ok(true);
    }
    // Nothing of the hub is left, as after a run cut once the file was restored.
    let absent = |region: &Region| matches!(region_digest(path, region), Ok(None));
    if regions.iter().all(absent) && same_data(path, toml_file, &next, &current) {
        history.close().map_err(io_error)?;
        return Ok(true);
    }
    let restored = original_bytes.filter(|_| {
        history.untouched(&bytes)
            && original
                .as_deref()
                .is_some_and(|first| same_data(path, toml_file, &next, first))
    });
    let content = restored.unwrap_or_else(|| files::keep_format(&bytes, &next));
    if content != bytes {
        let mode = files::mode_of(&target).unwrap_or(0o600);
        files::backup(home, path, &target).map_err(io_error)?;
        let replaced = files::replace(&target, &content, mode, || {
            config_bytes(path).is_ok_and(|now| now.as_deref() == Some(bytes.as_slice()))
        })
        .map_err(io_error)?;
        if !replaced {
            return Err(Unreadable(
                "el archivo cambió entre el plan y la escritura; el hub no lo pisa".into(),
            ));
        }
        applied.written.push(shown);
    }
    history.close().map_err(io_error)?;
    Ok(true)
}

/// Whether the person changed an entry that is wholly of the hub.
fn edited(manifest: &Manifest, path: &Path, region: &Region) -> Result<bool, Unreadable> {
    if !matches!(region.kind, RegionKind::JsonValue | RegionKind::TomlTable) {
        return Ok(false);
    }
    let found = region_digest(path, region)?;
    let expected = manifest.expected(path, region, found.as_deref());
    Ok(found.is_some() && expected.is_some() && found != expected)
}

/// Removes a file, link or skill folder of the hub. `false` when it stays.
fn clean_tree(
    home: &Path,
    manifest: &Manifest,
    path: &Path,
    recorded: bool,
    applied: &mut Applied,
) -> Result<bool, Unreadable> {
    let region = Region::tree();
    let io_error = |error: io::Error| Unreadable(format!("no se pudo aplicar el cambio: {error}"));
    let found = region_digest(path, &region)?;
    let expected = manifest.expected(path, &region, found.as_deref());
    let folder = std::fs::symlink_metadata(path).is_ok_and(|info| info.is_dir());
    // A whole file of the hub found by its mark, with no record to compare it with.
    if found.is_some()
        && expected.is_none()
        && !folder
        && path
            .file_stem()
            .is_some_and(|stem| stem == ANTIGRAVITY_HOOKS)
    {
        if !std::fs::read_to_string(path).is_ok_and(|content| written_by_hub(path, &content)) {
            applied.drift.push(DriftItem::new(
                path,
                region.label(),
                "no está registrado y no es lo que escribe el hub; se deja como está",
            ));
            return Ok(false);
        }
        files::remove_path(path).map_err(io_error)?;
        applied.removed.push(path.to_string_lossy().into_owned());
        return Ok(true);
    }
    if found.is_some() && (folder || expected == found) {
        let change = FileChange {
            home: home.to_path_buf(),
            path: path.to_path_buf(),
            action: Action::Delete,
            region,
            expected_digest: found,
            mode: 0o600,
            summary: String::new(),
            cli_kind: String::new(),
            skills_root: None,
            skill_slug: None,
        };
        if !delete(&change, manifest, applied).map_err(io_error)? {
            return Ok(false);
        }
    } else if found.is_some() && recorded {
        applied.drift.push(DriftItem::new(
            path,
            region.label(),
            "está modificado; se deja como está",
        ));
        return Ok(false);
    }
    let store = store_root(home);
    let Some(parent) = path
        .parent()
        .filter(|parent| **parent != store && parent.starts_with(&store))
    else {
        return Ok(true);
    };
    // A cut write leaves its temporary beside the file; a recent one may still be in course.
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        if files::temporary_target(&entry.path()).as_deref() == Some(path) {
            if !is_stale(&entry.path()) {
                return Ok(false);
            }
            files::remove_path(&entry.path()).map_err(io_error)?;
        }
    }
    // Not empty when the person added something.
    let _ = std::fs::remove_dir(parent);
    Ok(true)
}

/// Leaves only what the clients of `connected` use. `windows` selects the launchers.
pub fn cleanup(
    system: &System<'_>,
    home: &Path,
    connected: &[&str],
    windows: bool,
) -> io::Result<Applied> {
    let mut manifest = Manifest::load(home);
    let kept = Kept::of(system, home, connected, windows);
    let store = store_root(home);
    let slug_of = |path: &Path| {
        let rest = path.strip_prefix(&store).ok()?;
        let slug = rest.components().next()?.as_os_str();
        Some(slug.to_string_lossy().into_owned())
    };
    // A skill of the store stays while a connected client links it.
    let used: Vec<String> = kept
        .roots
        .iter()
        .flat_map(|root| manifest.claimed_skills(root))
        .collect();
    let mut groups: Vec<(PathBuf, Vec<Managed>)> = Vec::new();
    let mut add = |path: PathBuf, key: Option<String>, region: Region| {
        let stays = match slug_of(&path) {
            Some(slug) => used.contains(&slug),
            None => kept.holds(&path),
        };
        if stays {
            return;
        }
        let tree = region.kind == RegionKind::Tree;
        let found = groups.iter_mut().find(|(existing, regions)| {
            *existing == path
                && regions
                    .iter()
                    .all(|(_, r)| (r.kind == RegionKind::Tree) == tree)
        });
        match found {
            Some((_, regions)) => {
                if !regions.iter().any(|(_, existing)| *existing == region) {
                    regions.push((key, region));
                }
            }
            None => groups.push((path, vec![(key, region)])),
        }
    };
    for key in manifest.keys() {
        if let Some((path, region)) = parse_key(&key) {
            add(path, Some(key), region);
        }
    }
    for (path, region) in marked(system, home, windows) {
        add(path, None, region);
    }
    // Hooks that were turned off leave no record, and their empty lists stay in the file.
    for kind in CLI_KINDS {
        for path in hook_paths(system, kind, home, windows) {
            let is_json = path
                .extension()
                .is_some_and(|extension| extension == "json");
            let is_whole = path
                .file_stem()
                .is_some_and(|stem| stem == ANTIGRAVITY_HOOKS);
            if is_json && !is_whole && History::of(home, &path).written() {
                let hooks = Region::new(RegionKind::JsonHooks, &["hooks"], "");
                add(path, None, hooks);
            }
        }
    }
    // Links go before the store they point at.
    groups.sort_by_key(|(path, _)| path.starts_with(&store));
    let mut applied = Applied::default();
    for (path, regions) in groups {
        let tree = regions
            .iter()
            .any(|(_, region)| region.kind == RegionKind::Tree);
        let outcome = if tree {
            let recorded = regions
                .iter()
                .any(|(_, region)| manifest.digest_for(&path, region).is_some());
            clean_tree(home, &manifest, &path, recorded, &mut applied)
                .map(|gone| if gone { regions.clone() } else { Vec::new() })
        } else {
            let mut removable = Vec::new();
            for (key, region) in &regions {
                match edited(&manifest, &path, region) {
                    Ok(false) => removable.push((key.clone(), region.clone())),
                    Ok(true) => applied.drift.push(DriftItem::new(
                        &path,
                        region.label(),
                        "alguien editó a mano la entrada que gestiona el hub; se deja como está",
                    )),
                    Err(error) => {
                        applied
                            .drift
                            .push(DriftItem::new(&path, region.label(), error.0))
                    }
                }
            }
            if removable.is_empty() {
                continue;
            }
            let only: Vec<Region> = removable.iter().map(|(_, region)| region.clone()).collect();
            clean_file(home, &path, &only, &mut applied).map(|_| removable)
        };
        match outcome {
            Ok(done) => {
                for (key, _) in done {
                    if let Some(key) = key {
                        manifest.forget(&key)?;
                    }
                }
            }
            Err(error) => {
                applied
                    .drift
                    .push(DriftItem::new(&path, "<archivo>", error.0));
                applied.skipped.push(path.to_string_lossy().into_owned());
            }
        }
    }
    let gone: Vec<(PathBuf, String)> = manifest
        .skills
        .iter()
        .flat_map(|(root, slugs)| {
            slugs
                .iter()
                .map(move |slug| (PathBuf::from(root), slug.clone()))
        })
        .filter(|(root, slug)| {
            let region = Region::tree();
            if *root == store {
                !manifest.knows(&super::skills::store_file(home, slug), &region)
            } else {
                !manifest.knows(&root.join(slug), &region)
            }
        })
        .collect();
    for (root, slug) in gone {
        manifest.drop_skill(&root, &slug);
    }
    let every_root = CLI_KINDS
        .iter()
        .flat_map(|kind| skills_roots(system, kind, home));
    for root in every_root.filter(|root| !kept.roots.contains(root)) {
        let history = History::of(home, &root);
        // Only an empty folder is removed.
        if history.created() && (std::fs::remove_dir(&root).is_ok() || !root.exists()) {
            history.close()?;
        }
    }
    if manifest_exists(home) {
        manifest.save()?;
    }
    Ok(applied)
}

fn manifest_exists(home: &Path) -> bool {
    super::manifest::manifest_path(home).exists()
}
