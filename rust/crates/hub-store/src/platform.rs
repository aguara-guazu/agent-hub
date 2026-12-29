//! File identity and path resolution as Node reports them.
//!
//! On Windows libuv 1.52.1 fills `st_dev` with the low 32 bits of the volume serial number and
//! `st_ino` with the 64 bit file index (`src/win/fs.c`, `fs__stat_assign_statbuf`).

use crate::paths::resolve;
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};

const MAX_LINKS: u32 = 40;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Stat {
    pub is_file: bool,
    pub dev: u64,
    pub ino: u64,
    pub links: u64,
}

#[cfg(unix)]
pub(crate) fn stat_file(file: &File) -> io::Result<Stat> {
    Ok(from_metadata(&file.metadata()?))
}

#[cfg(unix)]
pub(crate) fn stat_path(path: &Path) -> io::Result<Stat> {
    Ok(from_metadata(&fs::metadata(path)?))
}

#[cfg(unix)]
fn from_metadata(info: &fs::Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt;
    Stat {
        is_file: info.is_file(),
        dev: info.dev(),
        ino: info.ino(),
        links: info.nlink(),
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn stat_file(file: &File) -> io::Result<Stat> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let is_file = file.metadata()?.is_file();
    // SAFETY: the structure is plain data for which all zeroes is a valid value.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the whole call and `info` is a valid destination.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Stat {
        is_file,
        dev: u64::from(info.dwVolumeSerialNumber),
        ino: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        links: u64::from(info.nNumberOfLinks),
    })
}

#[cfg(windows)]
pub(crate) fn stat_path(path: &Path) -> io::Result<Stat> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    stat_file(&file)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn stat_file(_file: &File) -> io::Result<Stat> {
    Err(unsupported())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn stat_path(_path: &Path) -> io::Result<Stat> {
    Err(unsupported())
}

#[cfg(not(any(unix, windows)))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity is not implemented on this platform",
    )
}

/// `fs.realpathSync`: follows links component by component and keeps the given letter case.
///
/// `fs::canonicalize` returns the case stored on disk and, on Windows, a verbatim prefix; both
/// would change the paths that are recorded or hashed.
pub(crate) fn realpath(path: &Path) -> io::Result<PathBuf> {
    let mut pending = absolute(path)?;
    let mut links = 0;
    'restart: loop {
        let mut current = PathBuf::new();
        let mut parts = pending.components();
        while let Some(part) = parts.next() {
            current.push(part);
            if !matches!(part, Component::Normal(_)) {
                continue;
            }
            if !fs::symlink_metadata(&current)?.is_symlink() {
                continue;
            }
            links += 1;
            if links > MAX_LINKS {
                return Err(io::Error::other("too many symbolic links"));
            }
            fs::metadata(&current)?;
            let target = fs::read_link(&current)?;
            current.pop();
            let mut next = current.join(target);
            next.extend(parts);
            pending = absolute(&next)?;
            continue 'restart;
        }
        if current.as_os_str().is_empty() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        return Ok(current);
    }
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    resolve(path).map_err(|error| io::Error::other(error.to_string()))
}
