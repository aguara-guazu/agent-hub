//! What a restore replaces at each destination, and how the content found there is told apart.

use super::store::{object, text};
use super::warnings::field;
use crate::locks::is_reserved_recordings_lock_name;
use crate::log::At;
use crate::{Error, Result};
use hub_js::{JsString, JsValue, locale_compare, stringify};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Journal key and database name, in the order they are applied.
pub(super) const DATABASES: [(&str, &str); 3] = [
    ("memoryDb", "memory.sqlite"),
    ("hubDb", "hub.db"),
    ("decisionsDb", "decisions.sqlite"),
];
pub(super) const DIRECTORIES: [&str; 3] = ["originals", "recordings", "desktopRecordings"];

pub(super) fn prefix(key: &str) -> &str {
    if key == "desktopRecordings" {
        "desktop-recordings"
    } else {
        key
    }
}

pub(super) fn holds_recordings(key: &str) -> bool {
    key == "recordings" || key == "desktopRecordings"
}

/// A part of a database destination. `shm` is never saved nor restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Component {
    Database,
    Wal,
    Shm,
}

impl Component {
    pub const ALL: [Self; 3] = [Self::Database, Self::Wal, Self::Shm];

    pub fn name(self) -> &'static str {
        match self {
            Self::Database => "database",
            Self::Wal => "wal",
            Self::Shm => "shm",
        }
    }

    pub fn path(self, target: &Path) -> PathBuf {
        let suffix = match self {
            Self::Database => return target.to_path_buf(),
            Self::Wal => "-wal",
            Self::Shm => "-shm",
        };
        let mut name = target.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }
}

/// SHA-256 of a regular file. A database is only hashed while the exclusive data locks are held
/// and every provider is suspended, so closing the descriptor drops no lock of this process.
pub(super) fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).at(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::rejected("restore_rollback_saved_invalid"));
    }
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(buffer.get(..read).unwrap_or_default());
    }
}

pub(super) fn exists(path: &Path) -> bool {
    path.exists()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub(super) struct Inventory {
    pub files: Vec<FileEntry>,
    pub sha256: String,
}

#[allow(clippy::cast_precision_loss)]
fn number(value: u64) -> JsValue {
    JsValue::Number(value as f64)
}

fn count(value: Option<&JsValue>) -> Option<u64> {
    match value? {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        JsValue::Number(x) if *x >= 0.0 => Some(*x as u64),
        _ => None,
    }
}

fn files_value(files: &[FileEntry]) -> JsValue {
    JsValue::Array(
        files
            .iter()
            .map(|file| {
                object(vec![
                    ("path", text(&file.path)),
                    ("size", number(file.size)),
                    ("sha256", text(&file.sha256)),
                ])
            })
            .collect(),
    )
}

fn digest(files: &[FileEntry]) -> String {
    hex::encode(Sha256::digest(stringify(&files_value(files)).as_bytes()))
}

impl Inventory {
    /// Sorted, without the lock files of earlier recorders.
    pub fn of(mut files: Vec<FileEntry>) -> Self {
        files.retain(|file| {
            !is_reserved_recordings_lock_name(file.path.rsplit('/').next().unwrap_or_default())
        });
        files.sort_by(|a, b| locale_compare(&a.path, &b.path));
        let sha256 = digest(&files);
        Self { files, sha256 }
    }

    pub fn read(root: &Path) -> Result<Self> {
        fn walk(directory: &Path, prefix: &str, files: &mut Vec<FileEntry>) -> Result<()> {
            let unexpected = || Error::rejected("snapshot_restore_unexpected_entry");
            for entry in fs::read_dir(directory).at(directory)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_reserved_recordings_lock_name(&name) {
                    continue;
                }
                let path = entry.path();
                let relative = format!("{prefix}{name}");
                let info = fs::symlink_metadata(&path)?;
                if info.is_dir() {
                    walk(&path, &format!("{relative}/"), files)?;
                } else if info.is_file() {
                    files.push(FileEntry {
                        path: relative,
                        size: info.len(),
                        sha256: hash_file(&path)?,
                    });
                } else {
                    return Err(unexpected());
                }
            }
            Ok(())
        }
        let mut files = Vec::new();
        walk(root, "", &mut files)?;
        Ok(Self::of(files))
    }

    pub fn same(&self, other: &Self) -> bool {
        let (a, b) = (Self::of(self.files.clone()), Self::of(other.files.clone()));
        a.sha256 == b.sha256 && a.files.len() == b.files.len()
    }

    /// Every file of `required` is here with the same content.
    pub fn contains(&self, required: &Self) -> bool {
        required.files.iter().all(|file| self.files.contains(file))
    }

    /// Every file of this inventory has the content one of `sources` states for its path.
    pub fn covered_by(&self, sources: &[&Self]) -> bool {
        self.files
            .iter()
            .all(|file| sources.iter().any(|source| source.files.contains(file)))
    }

    pub fn value(&self) -> JsValue {
        object(vec![
            ("files", files_value(&self.files)),
            ("sha256", text(&self.sha256)),
        ])
    }

    pub fn from_value(value: &JsValue) -> Option<Self> {
        let JsValue::Array(files) = value.get("files")? else {
            return None;
        };
        let files = files
            .iter()
            .map(|file| {
                Some(FileEntry {
                    path: field(file, "path")?,
                    size: count(file.get("size"))?,
                    sha256: field(file, "sha256")?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            files,
            sha256: field(value, "sha256")?,
        })
    }
}

/// Size and content of a database file.
#[derive(Debug, Clone)]
pub(super) struct Stamp {
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Destination {
    /// The destination existed before applying; `false` is a durable absence.
    pub existed: bool,
    pub staged: bool,
    /// The snapshot records this database as absent.
    pub remove: bool,
    pub database: Option<Stamp>,
    pub wal: Option<Stamp>,
    pub staged_database: Option<Stamp>,
    /// Per component presence; absent in a directory or an older journal.
    pub components: Option<Vec<String>>,
    pub inventory: Option<Inventory>,
    pub staged_inventory: Option<Inventory>,
}

impl Destination {
    pub fn had(&self, component: Component) -> bool {
        match (&self.components, component) {
            (_, Component::Shm) => false,
            (Some(present), component) => present.iter().any(|name| name == component.name()),
            (None, _) => self.existed,
        }
    }

    pub fn stamp(&self, component: Component) -> Option<&Stamp> {
        match component {
            Component::Database => self.database.as_ref(),
            Component::Wal => self.wal.as_ref(),
            Component::Shm => None,
        }
    }

    fn components_value(names: &[(&str, bool)]) -> JsValue {
        object(
            names
                .iter()
                .map(|(name, present)| (*name, JsValue::Bool(*present)))
                .collect(),
        )
    }

    pub fn database_value(&self) -> JsValue {
        let present: Vec<_> = Component::ALL
            .iter()
            .map(|component| (component.name(), self.had(*component)))
            .collect();
        let of = |stamp: &Option<Stamp>, pick: fn(&Stamp) -> JsValue| {
            object(stamp.iter().map(|s| ("database", pick(s))).collect())
        };
        let size = |stamp: &Stamp| number(stamp.size);
        let hash = |stamp: &Stamp| text(&stamp.sha256);
        object(vec![
            ("existed", JsValue::Bool(self.existed)),
            ("staged", JsValue::Bool(self.staged)),
            ("remove", JsValue::Bool(self.remove)),
            ("components", Self::components_value(&present)),
            ("sizes", of(&self.database, size)),
            ("hashes", of(&self.database, hash)),
            ("staged_sizes", of(&self.staged_database, size)),
            ("staged_hashes", of(&self.staged_database, hash)),
        ])
    }

    pub fn directory_value(&self) -> JsValue {
        let mut fields = vec![
            ("existed", JsValue::Bool(self.existed)),
            ("staged", JsValue::Bool(self.staged)),
            (
                "components",
                Self::components_value(&[("directory", self.existed)]),
            ),
        ];
        if let Some(inventory) = &self.inventory {
            fields.push(("inventory", inventory.value()));
        }
        if let Some(inventory) = &self.staged_inventory {
            fields.push(("staged_inventory", inventory.value()));
        }
        object(fields)
    }

    pub fn from_value(value: &JsValue) -> Self {
        let flag = |key: &str| value.get(key) == Some(&JsValue::Bool(true));
        let stamp = |sizes: &str, hashes: &str, component: &str| {
            Some(Stamp {
                size: count(value.get(sizes)?.get(component))?,
                sha256: field(value.get(hashes)?, component)?,
            })
        };
        let components = match value.get("components") {
            Some(JsValue::Object(fields)) => Some(
                fields
                    .iter()
                    .filter(|(_, present)| *present == JsValue::Bool(true))
                    .map(|(name, _): &(JsString, JsValue)| name.to_string_lossy())
                    .collect(),
            ),
            _ => None,
        };
        Self {
            existed: flag("existed"),
            staged: flag("staged"),
            remove: flag("remove"),
            database: stamp("sizes", "hashes", "database"),
            wal: stamp("sizes", "hashes", "wal"),
            staged_database: stamp("staged_sizes", "staged_hashes", "database"),
            components,
            inventory: value.get("inventory").and_then(Inventory::from_value),
            staged_inventory: value
                .get("staged_inventory")
                .and_then(Inventory::from_value),
        }
    }
}

/// Which side of a restore the content of a destination belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Generation {
    Saved,
    Staged,
    Missing,
    Unknown,
}

pub(super) fn file_generation(
    path: &Path,
    destination: &Destination,
    component: Component,
) -> Generation {
    if !exists(path) {
        return Generation::Missing;
    }
    let Ok(info) = fs::symlink_metadata(path) else {
        return Generation::Unknown;
    };
    if !info.is_file() {
        return Generation::Unknown;
    }
    let matches = |stamp: Option<&Stamp>| {
        stamp.is_some_and(|stamp| {
            stamp.size == info.len() && hash_file(path).is_ok_and(|hash| hash == stamp.sha256)
        })
    };
    if matches(destination.stamp(component)) {
        Generation::Saved
    } else if component == Component::Database && matches(destination.staged_database.as_ref()) {
        Generation::Staged
    } else {
        Generation::Unknown
    }
}

pub(super) fn directory_matches(path: &Path, expected: &Inventory) -> bool {
    fs::symlink_metadata(path).is_ok_and(|info| info.is_dir())
        && Inventory::read(path).is_ok_and(|actual| actual.same(expected))
}

pub(super) fn directory_generation(
    path: &Path,
    destination: &Destination,
    key: &str,
) -> Generation {
    if !exists(path) {
        return Generation::Missing;
    }
    if !fs::symlink_metadata(path).is_ok_and(|info| info.is_dir()) {
        return Generation::Unknown;
    }
    let Ok(actual) = Inventory::read(path) else {
        return Generation::Unknown;
    };
    if destination
        .inventory
        .as_ref()
        .is_some_and(|saved| actual.same(saved))
    {
        return Generation::Saved;
    }
    let empty = Inventory::of(Vec::new());
    let staged = destination.staged_inventory.as_ref();
    let matches = if holds_recordings(key) {
        let allowed: Vec<&Inventory> = staged.into_iter().chain(&destination.inventory).collect();
        let required = staged.filter(|_| destination.staged).unwrap_or(&empty);
        actual.covered_by(&allowed) && actual.contains(required)
    } else {
        staged.is_some_and(|staged| actual.same(staged))
    };
    if matches {
        Generation::Staged
    } else {
        Generation::Unknown
    }
}
