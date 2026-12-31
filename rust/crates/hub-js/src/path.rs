//! Path resolution of `node:path` and `node:fs`.
//!
//! Recorded paths and lock keys are built from these results, so every crate that compares or
//! stores a path resolves it here.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

const MAX_LINKS: u32 = 40;

/// `path.isAbsolute`: on Windows it also takes a path of the current drive, which `Path` does not.
pub fn is_absolute(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    path.is_absolute() || (cfg!(windows) && path.has_root())
}

/// `path.resolve`: absolute and lexically normalized, without following links.
pub fn resolve(path: &Path) -> io::Result<PathBuf> {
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

/// `fs.realpathSync` and the callback `fs.realpath` of `node:fs`: follows links component by
/// component and keeps the given letter case.
pub fn realpath_sync(path: &Path) -> io::Result<PathBuf> {
    let mut pending = resolve(path)?;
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
            pending = resolve(&next)?;
            continue 'restart;
        }
        if current.as_os_str().is_empty() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        return Ok(current);
    }
}

/// `realpath` of `node:fs/promises`, which asks the system: the answer carries the letter case
/// stored on disk. Windows verbatim prefixes are removed as libuv 1.52.1 does
/// (`src/win/fs.c`, `fs__realpath_handle`).
pub fn realpath_promises(path: &Path) -> io::Result<PathBuf> {
    let real = fs::canonicalize(path)?;
    #[cfg(windows)]
    let real = plain(&real);
    Ok(real)
}

#[cfg(windows)]
fn plain(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    let starts = |prefix: &str| {
        units.len() >= prefix.len() && prefix.encode_utf16().zip(&units).all(|(a, b)| a == *b)
    };
    let rest = |from: usize| units.get(from..).unwrap_or_default();
    let units = if starts(r"\\?\UNC\") {
        [u16::from(b'\\')].iter().chain(rest(7)).copied().collect()
    } else if starts(r"\\?\") {
        rest(4).to_vec()
    } else {
        units
    };
    PathBuf::from(OsString::from_wide(&units))
}
