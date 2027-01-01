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
    } else if fs::read(source)? != fs::read(&original)? {
        History::of(home, path).adopt()?;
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

/// `rendered`, which ends its lines with LF, written as `original` is: byte order mark, final
/// line break and line endings. With mixed endings every line that was already there keeps its
/// own, and new lines take the most frequent one.
pub(crate) fn keep_format(original: &[u8], rendered: &str) -> Vec<u8> {
    const MARK: &[u8] = "\u{feff}".as_bytes();
    let (mark, original) = match original.strip_prefix(MARK) {
        Some(rest) => (MARK, rest),
        None => (&[] as &[u8], original),
    };
    let split = |line: &[u8]| -> (Vec<u8>, &'static [u8]) {
        match line.strip_suffix(b"\r\n") {
            Some(text) => (text.to_vec(), b"\r\n"),
            None => match line.strip_suffix(b"\n") {
                Some(text) => (text.to_vec(), b"\n"),
                None => (line.to_vec(), b""),
            },
        }
    };
    let lines: Vec<_> = original
        .split_inclusive(|byte| *byte == b'\n')
        .map(split)
        .collect();
    let windows = lines.iter().filter(|(_, end)| *end == b"\r\n").count();
    let unix = lines.iter().filter(|(_, end)| *end == b"\n").count();
    let usual: &[u8] = if windows > unix { b"\r\n" } else { b"\n" };
    let mut content = mark.to_vec();
    let mut next = 0;
    for line in rendered.as_bytes().split_inclusive(|byte| *byte == b'\n') {
        let (text, end) = split(line);
        content.extend_from_slice(&text);
        let found = lines
            .get(next..)
            .and_then(|rest| rest.iter().position(|(known, _)| *known == text));
        let ending = match found.and_then(|at| lines.get(next + at).map(|line| (at, line.1))) {
            Some((at, ending)) => {
                next += at + 1;
                ending
            }
            None => usual,
        };
        if !end.is_empty() {
            content.extend_from_slice(if ending.is_empty() { usual } else { ending });
        }
    }
    // A file without a final line break keeps none.
    if lines.last().is_some_and(|(_, end)| end.is_empty()) {
        while content.ends_with(b"\n") || content.ends_with(b"\r") {
            content.pop();
        }
    }
    content
}

/// The file a temporary of [`replace`] was written for.
pub(crate) fn temporary_target(path: &Path) -> Option<PathBuf> {
    let name = name_of(path);
    temporary_owner(&name).map(|owner| path.with_file_name(owner))
}

/// What is kept about the first and latest writes of one path.
pub(crate) struct History {
    base: PathBuf,
}

impl History {
    pub(crate) fn of(home: &Path, path: &Path) -> Self {
        let stamp = sha256(path.to_string_lossy().as_bytes());
        let base = format!("{}.{}", name_of(path), stamp.get(..8).unwrap_or_default());
        Self {
            // Apart from the backups, whose content 1.0.x also writes.
            base: hub_dir(home).join("history").join(base),
        }
    }

    fn backup(&self) -> PathBuf {
        let mut name = self.base.file_name().unwrap_or_default().to_os_string();
        name.push(".bak");
        let hub = self
            .base
            .parent()
            .and_then(Path::parent)
            .unwrap_or(Path::new("."));
        hub.join("backups").join(name)
    }

    fn file(&self, suffix: &str) -> PathBuf {
        let mut name = self.base.clone().into_os_string();
        name.push(suffix);
        name.into()
    }

    pub(crate) fn mark_created(&self) -> io::Result<()> {
        if let Some(parent) = self.base.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(self.file(".created"), "")
    }

    /// Whether the hub wrote the file since the history began.
    pub(crate) fn written(&self) -> bool {
        self.file(".left").exists()
    }

    /// Whether the hub created the file or folder.
    pub(crate) fn created(&self) -> bool {
        self.file(".created").exists()
    }

    /// The content the hub first found.
    pub(crate) fn original(&self) -> Option<Vec<u8>> {
        (!self.created()).then(|| fs::read(self.backup()).ok())?
    }

    /// Whether `current` is what the hub left and nobody else wrote between two of its writes.
    pub(crate) fn untouched(&self, current: &[u8]) -> bool {
        !self.file(".edited").exists()
            && fs::read_to_string(self.file(".left")).is_ok_and(|left| left == sha256(current))
    }

    /// A first copy that this history did not follow is of 1.0.x or of a cut run. A file that
    /// differs from it counts as edited, since whatever happened after that copy is unknown.
    fn adopt(&self) -> io::Result<()> {
        if self.created() || self.file(".left").exists() {
            return Ok(());
        }
        if let Some(parent) = self.base.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(self.file(".edited"), "")
    }

    /// Ends the history once nothing of the hub is left; the first copy is kept aside.
    pub(crate) fn close(&self) -> io::Result<()> {
        for suffix in [".created", ".edited", ".left"] {
            remove_path(&self.file(suffix))?;
        }
        let original = self.backup();
        if original.exists() {
            let mut aside = original.clone().into_os_string();
            aside.push(".previous");
            fs::rename(original, aside)?;
        }
        Ok(())
    }
}

/// Records the outcome of a write of `path` over `before`.
pub(crate) fn remember(
    home: &Path,
    path: &Path,
    before: Option<&[u8]>,
    after: &[u8],
) -> io::Result<()> {
    let history = History::of(home, path);
    fs::create_dir_all(hub_dir(home).join("history"))?;
    set_mode(&hub_dir(home), 0o700)?;
    match before {
        None => fs::write(history.file(".created"), "")?,
        Some(before) => {
            let left = fs::read_to_string(history.file(".left"));
            if left.is_ok_and(|left| left != sha256(before)) {
                fs::write(history.file(".edited"), "")?;
            }
        }
    }
    fs::write(history.file(".left"), sha256(after))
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_target_that_changed_before_the_rename_is_kept() {
        let root = std::env::temp_dir().join(format!("hub-replace-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let target = root.join("config.json");
        fs::write(&target, "theirs").unwrap();
        assert!(!replace(&target, b"ours", 0o600, || false).unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
