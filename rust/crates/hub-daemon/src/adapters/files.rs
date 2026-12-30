//! Writes by temporary file and rename inside the directory of the target, and backups.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hub_gateway::platform::rename_retry;

use super::region::{is_symlink, sha256};

pub const HUB_DIRNAME: &str = ".agenthub";

pub fn hub_dir(home: &Path) -> PathBuf {
    home.join(HUB_DIRNAME)
}

/// Permission bits of an existing file; `None` when it does not exist or on Windows.
pub(crate) fn mode_of(path: &Path) -> Option<u32> {
    let info = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        Some(info.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = info;
        None
    }
}

pub(crate) fn is_read_only(path: &Path) -> bool {
    let Ok(info) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        info.permissions().mode() & 0o200 == 0
    }
    #[cfg(not(unix))]
    {
        info.permissions().readonly()
    }
}

pub(crate) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Replaces `path` with `content`. `unchanged` is asked once the content is on disk and checked,
/// right before the rename; when it answers no, nothing is replaced and the result is `false`.
pub(crate) fn replace(
    path: &Path,
    content: &[u8],
    mode: u32,
    unchanged: impl FnOnce() -> bool,
) -> io::Result<bool> {
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let temporary = parent.join(format!(
        ".{}.{}.{millis}.tmp",
        name_of(path),
        std::process::id()
    ));
    let written = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        set_mode(&temporary, mode)?;
        if fs::read(&temporary)? != content {
            return Err(io::Error::other(
                "lo escrito no coincide con lo planificado",
            ));
        }
        if !unchanged() {
            return Ok(false);
        }
        rename_retry(&temporary, path)?;
        Ok(true)
    })();
    if !matches!(written, Ok(true)) {
        let _ = fs::remove_file(&temporary);
    }
    // Some systems do not allow syncing a directory.
    let _ = fs::File::open(parent).and_then(|directory| directory.sync_all());
    written
}

/// Keeps what `source` holds before it is replaced: `.bak` is the original found by the hub and
/// is never overwritten, `.last.bak` the content before the latest write. Returns the latter.
pub(crate) fn backup(home: &Path, path: &Path, source: &Path) -> io::Result<Option<PathBuf>> {
    if !fs::metadata(source).is_ok_and(|info| info.is_file()) {
        return Ok(None);
    }
    let stamp = sha256(path.to_string_lossy().as_bytes());
    let directory = hub_dir(home).join("backups");
    fs::create_dir_all(&directory)?;
    set_mode(&hub_dir(home), 0o700)?;
    let base = format!("{}.{}", name_of(path), stamp.get(..8).unwrap_or_default());
    let original = directory.join(format!("{base}.bak"));
    if fs::symlink_metadata(&original).is_err() {
        fs::copy(source, &original)?;
    }
    set_mode(&original, 0o600)?;
    let last = directory.join(format!("{base}.last.bak"));
    // A previous copy of a read-only source would not accept being written again.
    let _ = fs::remove_file(&last);
    fs::copy(source, &last)?;
    set_mode(&last, 0o600)?;
    Ok(Some(last))
}

/// Removes a link without entering its target, a file, or a whole directory.
pub(crate) fn remove_path(path: &Path) -> io::Result<()> {
    let Ok(info) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if is_symlink(path) {
        // Windows reports junctions as links; a directory link is removed as a directory.
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    } else if info.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// The name of the file a temporary of [`replace`] was written for.
fn temporary_owner(name: &str) -> Option<&str> {
    let rest = name.strip_prefix('.')?.strip_suffix(".tmp")?;
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let (rest, millis) = rest.rsplit_once('.')?;
    let (owner, pid) = rest.rsplit_once('.')?;
    (number(millis) && number(pid) && !owner.is_empty()).then_some(owner)
}

/// Removes the temporaries a dead process left next to the given files. Recent ones may be a
/// write in course of another process of the hub.
pub(crate) fn sweep(paths: &[PathBuf], max_age: Duration) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let mut directories: Vec<&Path> = paths.iter().filter_map(|path| path.parent()).collect();
    directories.sort();
    directories.dedup();
    for directory in directories {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let managed = temporary_owner(&name).is_some_and(|owner| {
                paths
                    .iter()
                    .any(|path| path.parent() == Some(directory) && name_of(path) == owner)
            });
            let stale = entry.metadata().is_ok_and(|info| {
                info.is_file()
                    && info
                        .modified()
                        .ok()
                        .and_then(|at| at.elapsed().ok())
                        .is_some_and(|age| age >= max_age)
            });
            if managed && stale && fs::remove_file(entry.path()).is_ok() {
                removed.push(entry.path());
            }
        }
    }
    removed
}
