//! Physical identity of database files, as `database-path.ts` resolves it.

use crate::{Error, Result};
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub const MEMORY_FILE: &str = "memory-v1.sqlite";
pub const PREVIOUS_MEMORY_FILE: &str = "memory.sqlite";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIdentity {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}

/// `path.resolve`: absolute and lexically normalized, without following links.
pub(crate) fn resolve(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// `(device, inode, link count)`; zero identity where the platform does not expose it.
pub(crate) fn numbers(info: &fs::Metadata) -> (u64, u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (info.dev(), info.ino(), info.nlink())
    }
    #[cfg(not(unix))]
    {
        let _ = info;
        (0, 0, 1)
    }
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
        match fs::canonicalize(&parent) {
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
    match fs::metadata(&absolute) {
        Ok(info) if numbers(&info).2 > 1 => Err(Error::rejected("database_hardlink_unsupported")),
        Ok(_) => Ok(fs::canonicalize(&absolute)?),
        Err(error) if error.kind() == ErrorKind::NotFound => resolve_new(&absolute),
        Err(error) => Err(error.into()),
    }
}

/// The lock lives beside the resolved database, where SQLite creates its WAL and SHM files.
pub fn database_lock_path(file: &Path) -> Result<PathBuf> {
    let absolute = resolve(file)?;
    let physical = match fs::canonicalize(&absolute) {
        Ok(real) => real,
        Err(error) if error.kind() == ErrorKind::NotFound => resolve_new(&absolute)?,
        Err(error) => return Err(error.into()),
    };
    Ok(physical
        .parent()
        .unwrap_or(&physical)
        .join(".agenthub.lock"))
}

fn inspect(path: &Path) -> Result<(FileIdentity, u64)> {
    let info = fs::metadata(path)?;
    if !info.is_file() {
        return Err(Error::rejected("database_identity_invalid"));
    }
    let (dev, ino, links) = numbers(&info);
    let identity = FileIdentity {
        path: path.to_path_buf(),
        dev,
        ino,
    };
    Ok((identity, links))
}

pub fn database_file_identity(file: &Path) -> Result<FileIdentity> {
    let (identity, links) = inspect(&physical_database_path(file)?)?;
    if links > 1 {
        return Err(Error::rejected("database_hardlink_unsupported"));
    }
    Ok(identity)
}

pub fn verify_database_identity(identity: &FileIdentity) -> Result<()> {
    let info = fs::metadata(&identity.path)?;
    let (dev, ino, links) = numbers(&info);
    if !info.is_file()
        || (dev, ino) != (identity.dev, identity.ino)
        || fs::canonicalize(&identity.path)? != identity.path
    {
        return Err(Error::rejected("database_identity_changed"));
    }
    if links > 1 {
        return Err(Error::rejected("database_hardlink_unsupported"));
    }
    Ok(())
}
