//! Room needed by a backup, as `projects/backup-space.ts` estimates it.

use crate::log::At;
use crate::platform::available_space;
use crate::{Error, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const MIB: u128 = 1024 * 1024;

fn size(path: &Path, visited: &dyn Fn()) -> Result<u128> {
    let info = match fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error).at(path),
    };
    visited();
    if info.is_file() {
        return Ok(u128::from(info.len()));
    }
    if !info.is_dir() {
        return Err(Error::Rejected {
            code: "No se pudo comprobar el tamaño de los archivos del respaldo".to_owned(),
            status: 409,
        });
    }
    let mut bytes = 0;
    for entry in fs::read_dir(path).at(path)? {
        bytes += size(&entry?.path(), visited)?;
    }
    Ok(bytes)
}

/// Refuses when the volume of `directory` cannot hold the copies of a backup.
pub(crate) fn require_backup_space(
    directory: &Path,
    databases: &[PathBuf],
    roots: &[PathBuf],
    reserve: u128,
    visited: &dyn Fn(),
) -> Result<()> {
    let mut estimate = reserve;
    // The database image, compressed payload and final archive may coexist.
    for file in databases {
        let mut wal = file.clone().into_os_string();
        wal.push("-wal");
        estimate += 4 * (size(file, visited)? + size(Path::new(&wal), visited)?);
    }
    for root in roots {
        estimate += 3 * size(root, visited)?;
    }
    let needed = estimate + estimate / 10 + 128 * MIB;
    let available = available_space(directory)?;
    if available < needed {
        return Err(Error::Space {
            missing_mib: Some((needed - available).div_ceil(MIB)),
        });
    }
    Ok(())
}
