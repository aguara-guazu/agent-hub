//! Carries out planned changes, and reports what on disk no longer says what the hub left.

use crate::config::System;
use crate::paths::Under;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::base::CLI_KINDS;
use super::clients::config_paths;
use super::files;
use super::hooks::hook_paths;
use super::manifest::{Manifest, manifest_path};
use super::plan::{Action, DriftItem, Edit, FileChange};
use super::region::{
    Region, RegionKind, Unreadable, config_bytes, config_file, content_digest, decode, digest,
    files_under, is_symlink, read_region, region_digest, sha256,
};
use crate::js::{object, text};

/// Times a change is computed again when the file keeps changing under it.
const ATTEMPTS: usize = 3;
const STALE_TEMPORARY: Duration = Duration::from_secs(60 * 60);
const CHANGED: &str = "el archivo cambió entre el plan y la escritura; el hub no lo pisa";

#[derive(Debug, Default, PartialEq)]
pub struct Applied {
    pub written: Vec<String>,
    pub removed: Vec<String>,
    /// Links that already had the same target and that the hub now manages.
    pub adopted: Vec<String>,
    pub skipped: Vec<String>,
    pub drift: Vec<DriftItem>,
    pub backups: Vec<(String, String)>,
}

impl Applied {
    pub fn extend(&mut self, other: Applied) {
        self.written.extend(other.written);
        self.removed.extend(other.removed);
        self.adopted.extend(other.adopted);
        self.skipped.extend(other.skipped);
        self.drift.extend(other.drift);
        self.backups.extend(other.backups);
    }
}

fn shown(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A failure of one change; it is reported and the others go on.
struct Failure(String);

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self(format!("no se pudo aplicar el cambio: {error}"))
    }
}

impl From<Unreadable> for Failure {
    fn from(error: Unreadable) -> Self {
        Self(error.0)
    }
}

/// Writes one file, computing the edit again while the content changes underneath.
fn write(
    change: &FileChange,
    edit: &Edit,
    manifest: &mut Manifest,
    applied: &mut Applied,
) -> Result<(), Failure> {
    let tree = change.region.kind == RegionKind::Tree;
    let target = match tree {
        true => change.path.clone(),
        false => config_file(&change.path)?.unwrap_or_else(|| change.path.clone()),
    };
    if files::is_read_only(&target) {
        return Err(Failure(format!(
            "{} es de solo lectura; el hub no lo escribe",
            change.path.display()
        )));
    }
    let bytes = |path: &Path| -> Result<Option<Vec<u8>>, Unreadable> {
        match tree {
            true => Ok(fs::read(path).ok()),
            false => config_bytes(path),
        }
    };
    for _ in 0..ATTEMPTS {
        let before = bytes(&change.path)?;
        if region_digest(&change.path, &change.region)? != change.expected_digest {
            return Err(Failure(CHANGED.into()));
        }
        let current = match (&before, tree) {
            (Some(found), false) => Some(decode(&change.path, found.clone())?),
            _ => None,
        };
        let content = edit.render(&change.path, &change.region, current.as_deref())?;
        let intended = content_digest(&change.path, &content, &change.region)?;
        let mode = files::mode_of(&target).unwrap_or(change.mode);
        let backup = files::backup(&change.home, &change.path, &target)?;
        let previous = manifest.intended(&change.path, &change.region);
        if let Some(digest) = &intended {
            manifest.intend(&change.path, &change.region, digest)?;
        }
        // Content of the hub alone is written as planned; an edited file keeps its format.
        let content = match (&before, edit) {
            (
                Some(found),
                Edit::JsonValue(_) | Edit::JsonList(_) | Edit::JsonHooks(_) | Edit::Toml(_),
            ) => files::keep_format(found, &content),
            _ => content.into_bytes(),
        };
        let replaced = files::replace(&target, &content, mode, || {
            bytes(&change.path).is_ok_and(|now| now == before)
        });
        if !matches!(replaced, Ok(true)) {
            manifest.withdraw(&change.path, &change.region, previous);
        }
        if replaced? {
            files::remember(&change.home, &change.path, before.as_deref(), &content)?;
            if let Some(backup) = backup {
                applied.backups.push((shown(&change.path), shown(&backup)));
            }
            applied.written.push(shown(&change.path));
            return Ok(());
        }
    }
    Err(Failure(CHANGED.into()))
}

fn link(
    change: &FileChange,
    target: &Path,
    manifest: &mut Manifest,
    applied: &mut Applied,
) -> Result<(), Failure> {
    let previous = manifest.intended(&change.path, &change.region);
    let linked = create_link(change, target, manifest, applied);
    if linked.is_err() {
        manifest.withdraw(&change.path, &change.region, previous);
    }
    linked
}

fn create_link(
    change: &FileChange,
    target: &Path,
    manifest: &mut Manifest,
    applied: &mut Applied,
) -> Result<(), Failure> {
    let intended = object([("symlink", text(&target.to_string_lossy()))]);
    if let Some(digest) = digest(Some(&intended)) {
        manifest.intend(&change.path, &change.region, &digest)?;
    }
    if let Some(parent) = change.path.parent() {
        fs::create_dir_all(parent)?;
    }
    files::remove_path(&change.path)?;
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(target, &change.path);
    // A symbolic link needs a privilege or the developer mode on Windows; a junction does not.
    #[cfg(windows)]
    let linked = match target.is_dir() {
        true => std::os::windows::fs::symlink_dir(target, &change.path)
            .or_else(|_| junction::create(target, &change.path)),
        false => std::os::windows::fs::symlink_file(target, &change.path),
    };
    let Err(error) = linked else {
        return Ok(());
    };
    // Where no link can be made, a copy is the fallback.
    if !cfg!(windows) {
        return Err(error.into());
    }
    applied.drift.push(DriftItem::new(
        &change.path,
        change.region.label(),
        "no se pudo crear el enlace; quedó una copia que no sigue los cambios del original",
    ));
    if target.is_dir() {
        fs::create_dir_all(&change.path)?;
        for (relative, source) in files_under(target)? {
            let copy = change.path.under(&relative);
            if let Some(parent) = copy.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(source, copy)?;
        }
    } else {
        fs::copy(target, &change.path)?;
    }
    Ok(())
}

/// Removes what the change points at. A directory with something the hub did not write keeps it:
/// only the files recorded one by one are removed.
pub(crate) fn delete(
    change: &FileChange,
    manifest: &Manifest,
    applied: &mut Applied,
) -> Result<bool, io::Error> {
    let path = &change.path;
    let whole = is_symlink(path)
        || !path.is_dir()
        || (change.expected_digest.is_some()
            && manifest.expected(path, &change.region, change.expected_digest.as_deref())
                == change.expected_digest);
    if whole {
        files::remove_path(path)?;
        applied.removed.push(shown(path));
        return Ok(true);
    }
    let mut kept = false;
    let mut in_course = false;
    let mut own_files = Vec::new();
    for (_, file) in files_under(path)? {
        let leftover = files::temporary_target(&file)
            .is_some_and(|target| manifest.knows(&target, &change.region));
        if leftover {
            if is_stale(&file) {
                fs::remove_file(&file)?;
            } else {
                in_course = true;
            }
            continue;
        }
        let found = fs::read(&file).map(|bytes| object([("file", text(&sha256(&bytes)))]));
        let found = found.ok().and_then(|value| digest(Some(&value)));
        let own = !is_symlink(&file)
            && found.is_some()
            && manifest.expected(&file, &change.region, found.as_deref()) == found;
        if own {
            fs::remove_file(&file)?;
            own_files.push(shown(&file));
        } else {
            kept = true;
        }
    }
    if !kept && !in_course && fs::remove_dir(path).is_ok() {
        applied.removed.push(shown(path));
        return Ok(true);
    }
    applied.removed.extend(own_files);
    if !kept && in_course {
        return Ok(false);
    }
    applied.drift.push(DriftItem::new(
        path,
        change.region.label(),
        "tiene contenido que el hub no escribió; se quita solo lo propio",
    ));
    Ok(true)
}

pub(crate) fn is_stale(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .and_then(|info| info.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= STALE_TEMPORARY))
}

fn carry_out(
    change: &FileChange,
    manifest: &mut Manifest,
    applied: &mut Applied,
) -> Result<(), Failure> {
    match &change.action {
        Action::Adopt => {
            if region_digest(&change.path, &change.region)? != change.expected_digest {
                return Err(Failure(
                    "la región cambió durante la adopción; no se registra contenido ajeno".into(),
                ));
            }
        }
        Action::Write(_) | Action::Symlink(_) => {
            let missing = change.skills_root.as_ref().filter(|root| !root.exists());
            match &change.action {
                Action::Write(edit) => write(change, edit, manifest, applied)?,
                Action::Symlink(target) => {
                    link(change, target, manifest, applied)?;
                    applied.written.push(shown(&change.path));
                }
                Action::Delete | Action::Adopt => {}
            }
            // A root that the hub made is removed with the last of its skills.
            if let Some(root) = missing {
                files::History::of(&change.home, root).mark_created()?;
            }
        }
        Action::Delete => {
            if !delete(change, manifest, applied)? {
                return Ok(());
            }
        }
    }
    if change.action == Action::Delete {
        manifest.forget_under(&change.path);
        if let (Some(root), Some(slug)) = (&change.skills_root, &change.skill_slug) {
            manifest.drop_skill(root, slug);
        }
        return Ok(());
    }
    // Read back from disk: with the copy fallback what was left is not a link. An adopted region
    // is recorded with the digest it was planned with, so that a later edit stays drift.
    let recorded = match change.action {
        Action::Adopt => change.expected_digest.clone(),
        _ => digest(read_region(&change.path, &change.region)?.as_ref()),
    };
    manifest.record(&change.path, &change.region, recorded);
    if change.action == Action::Adopt {
        applied.adopted.push(shown(&change.path));
    }
    if let (Some(root), Some(slug)) = (&change.skills_root, &change.skill_slug) {
        manifest.add_skill(root, slug);
    }
    Ok(())
}

pub fn apply_changes(changes: &[FileChange]) -> io::Result<Applied> {
    let mut applied = Applied::default();
    // Codex and Gemini share a skills root: the same change arrives twice.
    let mut unique: Vec<&FileChange> = Vec::new();
    for change in changes {
        let repeated = unique
            .iter()
            .any(|seen| seen.path == change.path && seen.action == change.action);
        if !repeated {
            unique.push(change);
        }
    }
    let mut homes: Vec<&PathBuf> = Vec::new();
    for change in &unique {
        if !homes.contains(&&change.home) {
            homes.push(&change.home);
        }
    }
    for home in homes {
        let mut manifest = Manifest::load(home);
        let mut touched = false;
        for change in unique.iter().filter(|change| &change.home == home) {
            let found = region_digest(&change.path, &change.region);
            let failure = match &found {
                Err(error) => Some(error.0.clone()),
                Ok(found) if *found != change.expected_digest => Some(CHANGED.to_owned()),
                Ok(_) => match carry_out(change, &mut manifest, &mut applied) {
                    Ok(()) => {
                        touched = true;
                        None
                    }
                    Err(failure) => Some(failure.0),
                },
            };
            if let Some(reason) = failure {
                let found = found.ok().flatten();
                applied.drift.push(
                    DriftItem::new(&change.path, change.region.label(), reason)
                        .digests(change.expected_digest.as_deref(), found.as_deref()),
                );
                applied.skipped.push(shown(&change.path));
            }
        }
        if touched {
            manifest.save()?;
        }
    }
    Ok(applied)
}

/// Compares what the manifest says the hub left with what is on disk.
pub fn detect_drift(home: &Path, targets: &[(PathBuf, Region)]) -> Vec<DriftItem> {
    let manifest = Manifest::load(home);
    let mut items = Vec::new();
    for (path, region) in targets {
        let Some(expected) = manifest.digest_for(path, region) else {
            continue;
        };
        let item = |reason: String, found: Option<&str>| {
            DriftItem::new(path, region.label(), reason).digests(Some(expected), found)
        };
        match region_digest(path, region) {
            Err(error) => items.push(item(error.0, None)),
            Ok(None) => items.push(item(
                "la entrada que escribió el hub ya no está".into(),
                None,
            )),
            Ok(Some(found)) if found != expected => items.push(item(
                "alguien editó a mano la entrada que gestiona el hub".into(),
                Some(&found),
            )),
            Ok(Some(_)) => {}
        }
    }
    items
}

/// Removes the temporaries of a dead process next to the files of the manifest and to the
/// configuration and hook files of every client, which stay out of it once disconnected.
pub fn sweep_stale_temporaries(system: &System<'_>, home: &Path) -> Vec<PathBuf> {
    let manifest = Manifest::load(home);
    let mut paths = vec![manifest_path(home)];
    paths.extend(
        manifest
            .files
            .keys()
            .filter_map(|key| key.rsplit_once('#'))
            .map(|(path, _)| PathBuf::from(path)),
    );
    for kind in CLI_KINDS {
        paths.extend(config_paths(system, kind, home));
        paths.extend(hook_paths(system, kind, home, cfg!(windows)));
    }
    // The temporaries of a linked file are beside the one it points at.
    let linked: Vec<PathBuf> = paths
        .iter()
        .filter(|path| is_symlink(path))
        .filter_map(|path| config_file(path).ok().flatten())
        .collect();
    paths.extend(linked);
    files::sweep(&paths, STALE_TEMPORARY)
}
