//! Physical identity of database files, as `database-path.ts` resolves it.

use crate::platform::{Stat, stat_path};
use crate::{Error, Result};
use hub_js::path::realpath_sync;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const MEMORY_FILE: &str = "memory-v1.sqlite";
pub const PREVIOUS_MEMORY_FILE: &str = "memory.sqlite";

/// The file beside `file` that has its name and `suffix`.
pub(crate) fn sibling(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIdentity {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}

impl FileIdentity {
    /// Equality with a value read from disk, where the numbers were stored as JavaScript doubles.
    pub(crate) fn matches_recorded(&self, recorded: &FileIdentity) -> bool {
        #[allow(clippy::cast_precision_loss)]
        let double = |value: u64| value as f64;
        self.path == recorded.path
            && double(self.dev) == double(recorded.dev)
            && double(self.ino) == double(recorded.ino)
    }
}

pub(crate) fn resolve(path: &Path) -> Result<PathBuf> {
    Ok(hub_js::path::resolve(path)?)
}

/// `realpath` of the longest existing prefix, so that a lock and a new file agree under symlinks.
fn resolve_new(absolute: &Path) -> Result<PathBuf> {
    let mut parent = absolute.parent().unwrap_or(absolute).to_path_buf();
    let mut suffix: Vec<OsString> = absolute
        .file_name()
        .map(OsString::from)
        .into_iter()
        .collect();
    loop {
        match realpath_sync(&parent) {
            Ok(mut real) => {
                real.extend(suffix.iter().rev());
                return Ok(real);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let (Some(name), Some(above)) = (parent.file_name(), parent.parent()) else {
                    return Err(error.into());
                };
                suffix.push(name.to_owned());
                parent = above.to_path_buf();
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Resolved path of a database; a file with several links is refused.
pub fn physical_database_path(file: &Path) -> Result<PathBuf> {
    let absolute = resolve(file)?;
    match stat_path(&absolute) {
        Ok(info) if info.links > 1 => Err(Error::rejected("database_hardlink_unsupported")),
        Ok(_) => Ok(realpath_sync(&absolute)?),
        Err(error) if error.kind() == ErrorKind::NotFound => resolve_new(&absolute),
        Err(error) => Err(error.into()),
    }
}

/// The lock lives beside the resolved database, where SQLite creates its WAL and SHM files.
pub fn database_lock_path(file: &Path) -> Result<PathBuf> {
    let absolute = resolve(file)?;
    let physical = match realpath_sync(&absolute) {
        Ok(real) => real,
        Err(error) if error.kind() == ErrorKind::NotFound => resolve_new(&absolute)?,
        Err(error) => return Err(error.into()),
    };
    Ok(physical
        .parent()
        .unwrap_or(&physical)
        .join(".agenthub.lock"))
}

fn inspect(path: &Path) -> Result<(FileIdentity, Stat)> {
    let info = stat_path(path)?;
    if !info.is_file {
        return Err(Error::rejected("database_identity_invalid"));
    }
    let identity = FileIdentity {
        path: path.to_path_buf(),
        dev: info.dev,
        ino: info.ino,
    };
    Ok((identity, info))
}

pub fn database_file_identity(file: &Path) -> Result<FileIdentity> {
    let (identity, info) = inspect(&physical_database_path(file)?)?;
    if info.links > 1 {
        return Err(Error::rejected("database_hardlink_unsupported"));
    }
    Ok(identity)
}

pub fn verify_database_identity(identity: &FileIdentity) -> Result<()> {
    let info = stat_path(&identity.path)?;
    if !info.is_file
        || (info.dev, info.ino) != (identity.dev, identity.ino)
        || realpath_sync(&identity.path)? != identity.path
    {
        return Err(Error::rejected("database_identity_changed"));
    }
    if info.links > 1 {
        return Err(Error::rejected("database_hardlink_unsupported"));
    }
    Ok(())
}

/// Paths in the order `.sort()` gives their text; `Path` compares component by component.
pub(crate) fn sort_as_text(paths: &mut [PathBuf]) {
    paths.sort_by(|a, b| hub_js::sort_compare(&a.to_string_lossy(), &b.to_string_lossy()));
}
