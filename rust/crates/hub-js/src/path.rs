//! Path resolution of `node:path` and `node:fs`.
//!
//! Recorded paths and lock keys are built from these results, so every crate that compares or
//! stores a path resolves it here.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

const MAX_LINKS: u32 = 40;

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

/// `fs.realpathSync`: follows links component by component and keeps the given letter case.
///
/// `fs::canonicalize` returns the case stored on disk and, on Windows, a verbatim prefix; both
/// would change the paths that are recorded or hashed.
pub fn realpath(path: &Path) -> io::Result<PathBuf> {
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
