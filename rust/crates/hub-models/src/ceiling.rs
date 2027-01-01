//! The most memory a reader of files may take. What it opens comes from anyone, and a small file
//! can ask for all the memory of the computer.

#![allow(unsafe_code)]

use std::io;
use std::thread;
use std::time::Duration;

/// Above the 2 GiB of the PDFium of 1.0.3 plus the file and its pages, so that what it opened
/// still opens.
pub const MOST: u64 = 3 << 30;
const EACH: Duration = Duration::from_millis(100);
const OVER: u8 = 3;

/// Ends the process once it takes more than `most` bytes.
pub fn watch(most: u64) -> io::Result<()> {
    let look = move || {
        loop {
            if taken().is_some_and(|taken| taken > most) {
                end();
            }
            thread::sleep(EACH);
        }
    };
    thread::Builder::new().spawn(look).map(drop)
}

/// The footprint, that also counts what the system compressed.
#[cfg(target_os = "macos")]
fn taken() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    let own = libc::c_int::try_from(std::process::id()).ok()?;
    // SAFETY: the place is the one of the flavor that is asked.
    let code =
        unsafe { libc::proc_pid_rusage(own, libc::RUSAGE_INFO_V2, usage.as_mut_ptr().cast()) };
    // SAFETY: zeros are a value of every field, written or not.
    (code == 0).then(|| unsafe { usage.assume_init() }.ri_phys_footprint)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn taken() -> Option<u64> {
    let told = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = told.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: it only reads a setting of the system.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    pages.checked_mul(u64::try_from(page).ok()?)
}

#[cfg(windows)]
fn taken() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = u32::try_from(size_of_val(&counters)).ok()?;
    // SAFETY: the structure begins with the shorter one, and the call gets its whole size.
    let done =
        unsafe { GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut counters).cast(), size) };
    (done != 0).then(|| u64::try_from(counters.PrivateUsage).ok())?
}

/// Without what the libraries run when a process ends: another thread is inside them.
#[cfg(unix)]
fn end() -> ! {
    // SAFETY: it only ends the process.
    unsafe { libc::_exit(OVER.into()) }
}

#[cfg(windows)]
fn end() -> ! {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

    // SAFETY: the handle is the one of the process itself.
    unsafe { TerminateProcess(GetCurrentProcess(), OVER.into()) };
    std::process::abort()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::process::Command;
    use std::time::Duration;

    const INSIDE: &str = "HUB_MODELS_MOST_MEMORY";
    const PIECE: usize = 16 << 20;
    const PIECES: usize = 32;

    /// Runs again as the program that takes the memory.
    #[test]
    fn a_process_that_takes_too_much_memory_ends() {
        if let Ok(most) = std::env::var(INSIDE) {
            super::watch(most.parse().unwrap()).unwrap();
            let mut taken = Vec::new();
            for _ in 0..PIECES {
                taken.push(vec![1_u8; PIECE]);
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_secs(1));
            std::hint::black_box(&taken);
            return;
        }
        let name = "ceiling::tests::a_process_that_takes_too_much_memory_ends";
        let left_with = |most: u64| {
            Command::new(std::env::current_exe().unwrap())
                .args([name, "--exact"])
                .env(INSIDE, most.to_string())
                .output()
                .unwrap()
                .status
                .code()
        };
        assert_eq!(left_with(128 << 20), Some(super::OVER.into()));
        assert_eq!(left_with(super::MOST), Some(0));
    }
}
