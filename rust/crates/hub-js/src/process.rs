//! What Node does to its process before the program begins.

/// Let the process, and those it starts, open as many files as the system gives. An app opened
/// from the desktop of macOS begins with 256.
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
