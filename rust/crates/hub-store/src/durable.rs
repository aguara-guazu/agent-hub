//! Durable publication of small state files.

use crate::Result;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::Duration;

const RENAME_ATTEMPTS: u32 = 10;

static RESTORE_NONCES: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// Names a temporary file of a restore, remembered as belonging to this process.
pub(crate) fn restore_temp_nonce() -> String {
    let nonce = uuid::Uuid::new_v4().to_string();
    crate::functions::locked(&RESTORE_NONCES).insert(nonce.clone());
    nonce
}

pub(crate) fn is_current_restore_temp_nonce(nonce: &str) -> bool {
    crate::functions::locked(&RESTORE_NONCES).contains(nonce)
}

pub(crate) fn create_new(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Kills the process at the durable step `HUB_CRASH_AT` names, counted from 1. Recovery tests
/// only: without the `crash-points` feature nothing is compiled.
#[cfg_attr(all(feature = "crash-points", unix), allow(unsafe_code))]
pub(crate) fn crash_point() {
    #[cfg(all(feature = "crash-points", unix))]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static STEPS: AtomicU64 = AtomicU64::new(0);
        let step = STEPS.fetch_add(1, Ordering::SeqCst) + 1;
        if std::env::var("HUB_CRASH_AT").is_ok_and(|at| at.parse() == Ok(step)) {
            // SAFETY: `raise` takes no pointers.
            unsafe { libc::raise(libc::SIGKILL) };
        }
    }
}

/// Directory entries are flushed where the platform allows opening a directory.
pub(crate) fn sync_directory(directory: &Path) -> Result<()> {
    crash_point();
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

/// Retries the sharing violations other processes cause on Windows.
pub(crate) fn rename(from: &Path, to: &Path) -> Result<()> {
    crash_point();
    for attempt in 1.. {
        match fs::rename(from, to) {
            Ok(()) => break,
            Err(error)
                if error.kind() == ErrorKind::PermissionDenied && attempt < RENAME_ATTEMPTS =>
            {
                thread::sleep(Duration::from_millis(u64::from(attempt) * 10));
            }
            Err(error) => return Err(error.into()),
        }
    }
    crash_point();
    Ok(())
}

/// Writes through a private temporary file and renames it over `target`.
pub(crate) fn publish(target: &Path, content: &[u8]) -> Result<()> {
    let mut name = target.as_os_str().to_owned();
    name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let temporary = Path::new(&name);
    let written = create_new(temporary)
        .and_then(|mut file| {
            file.write_all(content)?;
            file.sync_all()
        })
        .map_err(Into::into)
        .and_then(|()| rename(temporary, target));
    if written.is_err() {
        let _ = fs::remove_file(temporary);
    }
    written?;
    sync_directory(target.parent().unwrap_or(Path::new(".")))
}
