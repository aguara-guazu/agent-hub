//! Liveness of another process.

/// `None` when the platform or the answer of the system does not settle it.
#[cfg(unix)]
#[allow(unsafe_code)]
pub(crate) fn alive(pid: u32) -> Option<bool> {
    let pid = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0)?;
    // SAFETY: signal 0 only checks for existence and permission; no memory is passed.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Some(true);
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Some(false),
        Some(libc::EPERM) => Some(true),
        _ => None,
    }
}

#[cfg(not(unix))]
pub(crate) fn alive(_pid: u32) -> Option<bool> {
    None
}
