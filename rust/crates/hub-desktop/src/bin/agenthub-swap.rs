//! `agenthub-swap.c`: exchanges an installed bundle and its stage with `renameatx_np(RENAME_SWAP)`.
//!
//! The only accepted arguments are `<dir>/<Name>.app` and
//! `<dir>/<Name>.app.incoming-<transaction id>`, real folders of one device, with the lock of the
//! exchange inherited in the descriptor `AGENTHUB_SWAP_LOCK_FD`, whose file is
//! `AGENTHUB_SWAP_LOCK_PATH`. Exit codes: 0 exchanged and durable, 64 refused before touching
//! anything, 1 the exchange failed, 2 exchanged but the parent folder could not be flushed.

use std::process::ExitCode;

#[cfg(target_os = "macos")]
fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match swap::run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, message)) => {
            eprintln!("agenthub-swap: {message}");
            ExitCode::from(code)
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() -> ExitCode {
    eprintln!("agenthub-swap: only macOS exchanges bundles");
    ExitCode::from(64)
}

#[cfg(target_os = "macos")]
mod swap {
    use std::ffi::{CString, OsStr, OsString};
    use std::fs;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::Path;

    const REFUSED: u8 = 64;
    const PATH_MAX: usize = 1024;
    const MARKER: &[u8] = b".incoming-";

    type Failure = (u8, String);

    fn refused<T>(message: &str) -> Result<T, Failure> {
        Err((REFUSED, message.to_owned()))
    }

    /// The device of an absolute path that is a folder and not a link to one.
    fn real_folder(path: &OsStr) -> Option<u64> {
        if !path.as_bytes().starts_with(b"/") {
            return None;
        }
        let found = fs::symlink_metadata(path).ok()?;
        found.is_dir().then(|| found.dev())
    }

    fn trimmed(mut path: &[u8]) -> &[u8] {
        while let [rest @ .., b'/'] = path {
            path = rest;
        }
        if path.is_empty() { b"/" } else { path }
    }

    /// `dirname` and `basename` of an absolute path.
    fn split(path: &[u8]) -> (&[u8], &[u8]) {
        let path = trimmed(path);
        match path.iter().rposition(|byte| *byte == b'/') {
            Some(at) => (trimmed(&path[..=at]), &path[at + 1..]),
            None => (b".", path),
        }
    }

    fn expected_pair(installed: &[u8], incoming: &[u8]) -> bool {
        let id = incoming
            .strip_prefix(installed)
            .and_then(|rest| rest.strip_prefix(MARKER));
        installed.len() > 4
            && installed.ends_with(b".app")
            && id.is_some_and(|id| {
                (8..=64).contains(&id.len())
                    && id
                        .iter()
                        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
            })
    }

    /// The descriptor of the lock, as `strtol` reads it.
    fn descriptor(value: &[u8]) -> Option<i32> {
        let start = value
            .iter()
            .position(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'))?;
        let number: i64 = std::str::from_utf8(&value[start..]).ok()?.parse().ok()?;
        i32::try_from(number).ok().filter(|fd| *fd >= 3)
    }

    /// The inherited descriptor has to be the lock file itself, and this process has to hold it.
    fn holds_lock() -> bool {
        let value = std::env::var_os("AGENTHUB_SWAP_LOCK_FD");
        let path = std::env::var_os("AGENTHUB_SWAP_LOCK_PATH");
        let (Some(value), Some(path)) = (value, path) else {
            return false;
        };
        if !path.as_bytes().starts_with(b"/") {
            return false;
        }
        let Some(fd) = descriptor(value.as_bytes()) else {
            return false;
        };
        let (Some(held), Ok(expected)) = (sys::stat(fd), fs::symlink_metadata(&path)) else {
            return false;
        };
        held.regular
            && !expected.file_type().is_symlink()
            && held.device == expected.dev()
            && held.inode == expected.ino()
            && sys::lock(fd)
    }

    fn c_path(path: &OsStr) -> Result<CString, Failure> {
        CString::new(path.as_bytes()).or_else(|_| refused("path too long"))
    }

    pub fn run(args: &[OsString]) -> Result<(), Failure> {
        let [installed, incoming] = args else {
            return refused(
                "expected exactly two paths: <installed.app> <installed.app.incoming-id>",
            );
        };
        if !holds_lock() {
            return refused("missing inherited swap lock");
        }
        let (Some(left), Some(right)) = (real_folder(installed), real_folder(incoming)) else {
            return refused("paths must be absolute, existing directories and not symlinks");
        };
        if left != right {
            return refused("paths must be on the same device");
        }
        if installed.len() >= PATH_MAX || incoming.len() >= PATH_MAX {
            return refused("path too long");
        }
        let (parent, name) = split(installed.as_bytes());
        let (other_parent, other_name) = split(incoming.as_bytes());
        if parent != other_parent {
            return refused("paths must share a parent directory");
        }
        if !expected_pair(name, other_name) {
            return refused("names must be <Name>.app and <Name>.app.incoming-<transaction id>");
        }
        sys::exchange(&c_path(installed)?, &c_path(incoming)?)
            .map_err(|error| (1, format!("renameatx_np: {error}")))?;
        let flushed = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(Path::new(OsStr::from_bytes(parent)))
            .map_err(|error| sys::worded(&error))
            .and_then(|folder| sys::flush(&folder));
        flushed.map_err(|error| (2, format!("fsync of parent failed after swap: {error}")))
    }

    /// The calls that the standard library does not offer with the semantics of the original.
    #[allow(unsafe_code)]
    mod sys {
        use std::ffi::{CStr, CString};
        use std::fs::File;
        use std::io;
        use std::mem::MaybeUninit;
        use std::os::fd::AsRawFd as _;

        pub struct Held {
            pub regular: bool,
            pub device: u64,
            pub inode: u64,
        }

        /// `strerror` of a failure of the system.
        pub fn worded(error: &io::Error) -> String {
            let number = error.raw_os_error().unwrap_or(0);
            // SAFETY: `strerror` returns a terminated text owned by the C library, copied here
            // before any other call; the program has a single thread.
            unsafe { CStr::from_ptr(libc::strerror(number)) }
                .to_string_lossy()
                .into_owned()
        }

        fn last() -> String {
            worded(&io::Error::last_os_error())
        }

        /// `fstat` of a descriptor that may not be open.
        pub fn stat(fd: i32) -> Option<Held> {
            let mut found = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: `fstat` writes only into the buffer, of the size of its type, and fails for
            // a descriptor that is not open.
            if unsafe { libc::fstat(fd, found.as_mut_ptr()) } != 0 {
                return None;
            }
            // SAFETY: a zero return means that the whole structure was written.
            let found = unsafe { found.assume_init() };
            #[allow(clippy::cast_sign_loss)]
            let device = found.st_dev as u64;
            Some(Held {
                regular: found.st_mode & libc::S_IFMT == libc::S_IFREG,
                device,
                inode: found.st_ino,
            })
        }

        pub fn lock(fd: i32) -> bool {
            // SAFETY: `flock` takes two integers and touches no memory of this process.
            unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0 }
        }

        pub fn exchange(left: &CString, right: &CString) -> Result<(), String> {
            // SAFETY: both paths end in a null and outlive the call, which only reads them.
            let exchanged = unsafe {
                libc::renameatx_np(
                    libc::AT_FDCWD,
                    left.as_ptr(),
                    libc::AT_FDCWD,
                    right.as_ptr(),
                    libc::RENAME_SWAP,
                )
            };
            if exchanged == 0 { Ok(()) } else { Err(last()) }
        }

        /// `fsync`, where `File::sync_all` asks for `F_FULLFSYNC`.
        pub fn flush(file: &File) -> Result<(), String> {
            // SAFETY: the descriptor belongs to `file`, which is borrowed for the whole call.
            if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
                Ok(())
            } else {
                Err(last())
            }
        }
    }
}
