//! What 1.0.x, the Electron app, has in the data folder: the lock of an instance that runs and,
//! once this one is confirmed, its caches.

use std::fs;
use std::io;
use std::path::Path;

/// The caches of Chromium. The rest of what it writes holds state and stays.
const CACHES: [&str; 7] = [
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "blob_storage",
];

/// Whether the Electron app runs over this folder. The lock is Chromium's
/// (`process_singleton_posix.cc`): a link `SingletonLock -> <host>-<pid>` beside the link
/// `SingletonSocket`. `executable` is that of this app, which keeps the name of the 1.0.x one.
#[cfg(unix)]
pub fn running(state_dir: &Path, executable: &Path) -> bool {
    let Ok(lock) = fs::read_link(state_dir.join("SingletonLock")) else {
        return false;
    };
    // Connecting sends nothing, so the instance that listens does not take it as a second start.
    let listening = fs::read_link(state_dir.join("SingletonSocket"))
        .is_ok_and(|socket| std::os::unix::net::UnixStream::connect(socket).is_ok());
    listening || holds(&lock.to_string_lossy(), executable)
}

/// The lock alone, for a socket that a cleaning of temporary files removed: its process is of
/// this computer, alive and runs a program of the same name.
#[cfg(unix)]
fn holds(lock: &str, executable: &Path) -> bool {
    let Some((host, pid)) = lock.rsplit_once('-') else {
        return false;
    };
    let Ok(pid) = pid.parse::<u32>() else {
        return false;
    };
    host == hub_gateway::platform::host_name()
        && pid != std::process::id()
        && crate::update::watchdog::executable_of(pid)
            .is_some_and(|found| Path::new(&found).file_name() == executable.file_name())
}

/// Whether the Electron app runs over this folder. It holds `lockfile` sharing only the reading
/// (`process_singleton_win.cc`), so opening it to write is refused while it lives.
#[cfg(windows)]
pub fn running(state_dir: &Path, _executable: &Path) -> bool {
    const SHARING_VIOLATION: i32 = 32;
    fs::OpenOptions::new()
        .write(true)
        .open(state_dir.join("lockfile"))
        .is_err_and(|error| error.raw_os_error() == Some(SHARING_VIOLATION))
}

/// Removes the caches that Chromium left in the folder and gives their names. Without the
/// `Local State` that Electron writes nothing is taken as its own; a link is never followed.
pub fn remove_caches(state_dir: &Path) -> io::Result<Vec<&'static str>> {
    let kind = |path: &Path| fs::symlink_metadata(path).map(|found| found.file_type());
    let mut removed = Vec::new();
    if !kind(&state_dir.join("Local State")).is_ok_and(|found| found.is_file()) {
        return Ok(removed);
    }
    for name in CACHES {
        let path = state_dir.join(name);
        if kind(&path).is_ok_and(|found| found.is_dir()) {
            fs::remove_dir_all(&path)?;
            removed.push(name);
        }
    }
    Ok(removed)
}
