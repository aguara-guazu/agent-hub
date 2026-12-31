//! What is done to the process before the program begins.

/// Let the process, and those it starts, open as many files as the system gives, as Node does. An
/// app opened from the desktop of macOS begins with 256.
#[cfg(unix)]
#[allow(unsafe_code)]
pub fn raise_open_files() {
    /// How far to look when the system names no limit.
    const FURTHEST: libc::rlim_t = 1 << 20;

    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` outlives the call, which writes it whole.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0
        || limit.rlim_cur == limit.rlim_max
    {
        return;
    }
    let (mut works, mut fails) = if limit.rlim_max == libc::RLIM_INFINITY {
        (limit.rlim_cur, FURTHEST)
    } else {
        (limit.rlim_max, limit.rlim_max)
    };
    // The kernel may refuse less than the limit it names, and does not tell where.
    loop {
        limit.rlim_cur = works + fails.saturating_sub(works) / 2;
        // SAFETY: `limit` outlives the call, which only reads it.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } == 0 {
            works = limit.rlim_cur;
        } else {
            fails = limit.rlim_cur;
        }
        if works + 1 >= fails {
            return;
        }
    }
}

/// Windows has no such limit.
#[cfg(not(unix))]
pub fn raise_open_files() {}

/// Take a variable out of the environment, which the programs started later would inherit. Other
/// programs of the same user can read the text that a process began with, even from inside a
/// sandbox of macOS, and taking the variable out leaves it there: it is written over.
///
/// # Safety
///
/// No other thread uses the environment meanwhile.
#[allow(unsafe_code)]
pub unsafe fn take_variable(name: &str) -> Option<String> {
    let value = std::env::var(name).ok();
    #[cfg(unix)]
    if let Ok(name) = std::ffi::CString::new(name) {
        // SAFETY: the caller gives the environment to this function alone, so the text stays where
        // it is, and what is written goes up to its end.
        unsafe {
            let mut at = libc::getenv(name.as_ptr()).cast::<u8>();
            while !at.is_null() && *at != 0 {
                at.write_volatile(b'*');
                at = at.add(1);
            }
        }
    }
    // SAFETY: the same.
    unsafe { std::env::remove_var(name) };
    value
}
