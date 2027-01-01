//! Whether anybody else uses the data of a version that took no locks.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use hub_js::{JsValue, parse, parse_date};

use super::files::{AUXILIARIES, fail, look};
use crate::Result;
#[cfg(target_os = "linux")]
use crate::log::At;
use crate::snapshot::is_snapshot_id;

/// State and temporary file of the importer of 0.15.12. It recorded no process: only the dates
/// of its files tell that it is running.
const STATE: &str = "migration.json";
const TEMPORARY: &str = "memory.sqlite.migrating";
const ALIVE: Duration = Duration::from_secs(10 * 60);
const SKEW: Duration = Duration::from_secs(60);

fn field<'a>(value: &'a JsValue, name: &str) -> Option<&'a JsValue> {
    value.get(name)
}

fn text(value: Option<&JsValue>) -> Option<String> {
    match value? {
        JsValue::String(text) => Some(text.to_string_lossy()),
        _ => None,
    }
}

/// The folder that the importer of 1.0 leaves with the name of the temporary file, for the older
/// one not to import again.
fn is_reservation(path: &Path) -> bool {
    let attempt = || -> Option<()> {
        let folder = look(path)
            .ok()??
            .info
            .is_dir()
            .then(|| fs::read_dir(path).ok())??;
        let mark = path.join("reserva.json");
        let file = look(&mark).ok()??;
        if !file.is_single_file() || file.size() > 4096 {
            return None;
        }
        let mark = parse(&fs::read_to_string(&mark).ok()?).ok()?;
        let id = text(field(&mark, "attempt")).filter(|id| is_snapshot_id(id))?;
        let known = field(&mark, "version") == Some(&JsValue::Number(1.0))
            && text(field(&mark, "kind")).as_deref() == Some("agenthub-legacy-import-reservation");
        let empty = format!("empty-{id}");
        for entry in folder {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if name == "reserva.json" {
                continue;
            }
            let kept = look(&entry.path()).ok()??;
            let record = field(&mark, "empty")?;
            let recorded = |name| text(field(record, name));
            // The mark names the file that was set aside by name, device and inode.
            let place = format!("{}/{}/", recorded("dev")?, recorded("ino")?);
            if name != *empty
                || recorded("name").as_deref() != Some(empty.as_str())
                || !kept.is_single_file()
                || kept.size() != 0
                || kept.place() != place
                || kept.place().split('/').any(|part| part == "0")
            {
                return None;
            }
        }
        known.then_some(())
    };
    attempt().is_some()
}

/// Whether the importer of 0.15.12 is running, or what it left does not settle it.
pub(super) fn is_importing(directory: &Path) -> bool {
    let now = SystemTime::now();
    // What is not there, or is old and finished, is quiet. Anything unclear is not.
    let quiet = |name: &str| -> Option<bool> {
        let path = directory.join(name);
        let Some(entry) = look(&path).ok()? else {
            return Some(true);
        };
        let modified = entry.info.modified().ok()?;
        if modified > now + SKEW
            || now
                .duration_since(modified)
                .map_or(true, |since| since < ALIVE)
            || !entry.is_file()
        {
            return Some(false);
        }
        if name.starts_with(TEMPORARY) {
            return Some(true);
        }
        if entry.size() > 1024 * 1024 {
            return Some(false);
        }
        let state = parse(&fs::read_to_string(&path).ok()?).ok()?;
        match text(field(&state, "state"))?.as_str() {
            "completed" | "failed" => Some(true),
            "running" => {
                let updated = parse_date(&text(field(&state, "updated_at"))?)?;
                let updated = Duration::from_millis(u64::try_from(updated).ok()?);
                let updated = SystemTime::UNIX_EPOCH + updated;
                let since = now.duration_since(updated).ok()?;
                Some(since >= ALIVE)
            }
            _ => None,
        }
    };
    let temporary = AUXILIARIES.map(|suffix| format!("{TEMPORARY}{suffix}"));
    let state = [STATE.to_owned(), format!("{STATE}.tmp")];
    let busy = |name: &String| quiet(name) != Some(true);
    state.iter().chain(&temporary).any(busy)
        || (!is_reservation(&directory.join(TEMPORARY)) && busy(&TEMPORARY.to_owned()))
}

/// Refuses unless the system says that nobody has the file open. An answer that settles nothing
/// refuses too.
pub(super) fn require_offline(directory: &Path, file: &Path) -> Result<()> {
    if is_importing(directory) {
        return Err(fail("upgrade_legacy_busy"));
    }
    probe(file)
}

#[cfg(windows)]
fn probe(file: &Path) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    // Sharing nothing, it opens only what nobody else has.
    match fs::OpenOptions::new().read(true).share_mode(0).open(file) {
        Ok(_) => Ok(()),
        Err(error) => Err(fail(match error.raw_os_error() {
            // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
            Some(32 | 33) => "upgrade_legacy_busy",
            _ => "upgrade_runtime_unconfirmed",
        })),
    }
}

#[cfg(target_os = "linux")]
fn probe(file: &Path) -> Result<()> {
    match linux::usage(file) {
        Some(true) => Err(fail("upgrade_legacy_busy")),
        Some(false) => Ok(()),
        None => {
            // Without its header the locks of the database tell nothing.
            fs::File::open(file).at(file)?;
            // It reads the same files of the system: saying nothing does not complete them.
            let mut files = vec![file.to_path_buf()];
            for suffix in AUXILIARIES {
                let path = super::files::sibling(file, suffix);
                if look(&path)?.is_some() {
                    files.push(path);
                }
            }
            Err(fail(if lsof("lsof", &files) == Some(true) {
                "upgrade_legacy_busy"
            } else {
                "upgrade_proc_unavailable"
            }))
        }
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn probe(file: &Path) -> Result<()> {
    let program = if cfg!(target_os = "macos") {
        "/usr/sbin/lsof"
    } else {
        "lsof"
    };
    match lsof(program, &[file.to_path_buf()]) {
        Some(true) => Err(fail("upgrade_legacy_busy")),
        Some(false) => Ok(()),
        None => Err(fail("upgrade_runtime_unconfirmed")),
    }
}

/// Whether some process has one of the files open, when `lsof` settles it.
#[cfg(unix)]
fn lsof(program: &str, files: &[std::path::PathBuf]) -> Option<bool> {
    use std::process::{Command, Stdio};
    use std::time::Instant;
    let mut child = Command::new(program)
        .args(["-nP", "-Fp", "--"])
        .args(files)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let limit = Instant::now() + Duration::from_secs(5);
    // It prints a few bytes for each process: less than a pipe holds.
    while child.try_wait().ok()?.is_none() {
        if Instant::now() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().ok()?;
    let is_process = |line: &str| {
        line.strip_prefix('p')
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|digit| digit.is_ascii_digit()))
    };
    if String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(is_process)
    {
        return Some(true);
    }
    let silent = output.stdout.is_empty() && output.stderr.is_empty();
    (output.status.code() == Some(1) && silent).then_some(false)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashSet;
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use super::super::files::{AUXILIARIES, sibling};
    use crate::platform::effective_user;

    /// A connection that has read a database with a write-ahead log keeps shared locks on it and
    /// on its `-shm` until it closes, and the kernel lists them even for processes that hide their
    /// descriptors. Only the inode is compared: on btrfs the device is not that of `stat`.
    /// To be called only once this process is ruled out: closing the file drops its own locks.
    fn locked(file: &Path) -> io::Result<Option<bool>> {
        let mut header = [0; 20];
        File::open(file)?.read_exact(&mut header)?;
        if !header.starts_with(b"SQLite format 3\0") || !header.ends_with(&[2, 2]) {
            return Ok(None);
        }
        let mut inodes = HashSet::new();
        for suffix in std::iter::once("").chain(AUXILIARIES) {
            if let Ok(info) = fs::symlink_metadata(sibling(file, suffix)) {
                inodes.insert(info.ino().to_string());
            }
        }
        let locks = fs::read_to_string("/proc/locks")?;
        let held = |line: &str| {
            line.split_whitespace().any(|word| {
                let mut parts = word.split(':');
                let (Some(major), Some(minor), Some(inode), None) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                else {
                    return false;
                };
                let hexadecimal = |part: &str| {
                    !part.is_empty() && part.bytes().all(|digit| digit.is_ascii_hexdigit())
                };
                hexadecimal(major) && hexadecimal(minor) && inodes.contains(inode)
            })
        };
        Ok(Some(locks.lines().any(held)))
    }

    /// Whether a process of this user has the database open. Only what vanished while it was
    /// being listed is ignored. A process that cannot be read, as those of the session always
    /// are, does not prove that nobody uses it.
    pub fn usage(file: &Path) -> Option<bool> {
        let file = fs::canonicalize(file).ok()?;
        let paths: HashSet<_> = std::iter::once("")
            .chain(AUXILIARIES)
            .map(|suffix| sibling(&file, suffix))
            .collect();
        let own = std::process::id().to_string();
        let user = effective_user();
        let mut hidden = false;
        let mut skip = |error: &io::Error, process: &str| match error.raw_os_error() {
            Some(libc::EACCES) if process != own => {
                hidden = true;
                true
            }
            Some(libc::ENOENT | libc::ESRCH) => process != own,
            _ => false,
        };
        let mut found = false;
        for entry in fs::read_dir("/proc").ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let Some(process) = name
                .to_str()
                .filter(|name| name.bytes().all(|digit| digit.is_ascii_digit()))
            else {
                continue;
            };
            found |= process == own;
            let root = entry.path();
            let listed = fs::symlink_metadata(&root).and_then(|info| {
                if info.uid() == user {
                    fs::read_dir(root.join("fd")).map(Some)
                } else {
                    Ok(None)
                }
            });
            let descriptors = match listed {
                Ok(Some(descriptors)) => descriptors,
                Ok(None) => continue,
                Err(error) if skip(&error, process) => continue,
                Err(_) => return None,
            };
            for descriptor in descriptors {
                let target = descriptor.and_then(|entry| fs::read_link(entry.path()));
                match target {
                    Ok(target) if paths.contains(&target) => return Some(true),
                    Ok(_) => {}
                    // The one that lists the folder is gone when it is read.
                    Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {}
                    Err(error) if skip(&error, process) => {}
                    Err(_) => return None,
                }
            }
        }
        match (found, hidden) {
            (false, _) => None,
            (true, false) => Some(false),
            (true, true) => locked(&file).ok().flatten(),
        }
    }
}
