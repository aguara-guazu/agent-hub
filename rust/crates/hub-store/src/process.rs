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

/// `process.kill(pid, 0)` as libuv 1.52.1 answers it (`src/win/process.c`, `uv_kill`): access
/// denied counts as alive.
#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn alive(pid: u32) -> Option<bool> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, GetLastError, STILL_ACTIVE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE, WaitForSingleObject,
    };
    if pid == 0 {
        return None;
    }
    let access = PROCESS_TERMINATE | PROCESS_QUERY_INFORMATION | PROCESS_SYNCHRONIZE;
    // SAFETY: no memory is passed; a null handle is checked before use.
    let process = unsafe { OpenProcess(access, 0, pid) };
    if process.is_null() {
        // SAFETY: reads the error of the call above on this thread.
        return match unsafe { GetLastError() } {
            ERROR_INVALID_PARAMETER => Some(false),
            ERROR_ACCESS_DENIED => Some(true),
            _ => None,
        };
    }
    let mut status = 0;
    // SAFETY: `process` is open and `status` is a valid destination.
    let answer = if unsafe { GetExitCodeProcess(process, &raw mut status) } == 0 {
        None
    } else if status != STILL_ACTIVE.cast_unsigned() {
        Some(false)
    } else {
        // SAFETY: `process` is open; a zero timeout does not block.
        match unsafe { WaitForSingleObject(process, 0) } {
            WAIT_OBJECT_0 => Some(false),
            WAIT_TIMEOUT => Some(true),
            _ => None,
        }
    };
    // SAFETY: the handle was opened here and is not used afterwards.
    unsafe { CloseHandle(process) };
    answer
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn alive(_pid: u32) -> Option<bool> {
    None
}
