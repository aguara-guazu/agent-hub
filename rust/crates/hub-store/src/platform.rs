//! File identity as Node reports it.
//!
//! On Windows libuv 1.52.1 fills `st_dev` with the low 32 bits of the volume serial number and
//! `st_ino` with the 64 bit file index (`src/win/fs.c`, `fs__stat_assign_statbuf`).

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Stat {
    pub is_file: bool,
    pub dev: u64,
    pub ino: u64,
    pub links: u64,
}

/// Nanoseconds since the epoch, negative before it, as `BigIntStats` reports times.
pub(crate) fn nanoseconds(time: SystemTime) -> String {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_nanos().to_string(),
        Err(before) => format!("-{}", before.duration().as_nanos()),
    }
}

#[cfg(unix)]
pub(crate) fn stat_file(file: &File) -> io::Result<Stat> {
    Ok(from_metadata(&file.metadata()?))
}

#[cfg(unix)]
pub(crate) fn stat_path(path: &Path) -> io::Result<Stat> {
    Ok(from_metadata(&fs::metadata(path)?))
}

#[cfg(unix)]
fn from_metadata(info: &fs::Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt;
    Stat {
        is_file: info.is_file(),
        dev: info.dev(),
        ino: info.ino(),
        links: info.nlink(),
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn stat_file(file: &File) -> io::Result<Stat> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let is_file = file.metadata()?.is_file();
    // SAFETY: the structure is plain data for which all zeroes is a valid value.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the whole call and `info` is a valid destination.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Stat {
        is_file,
        dev: u64::from(info.dwVolumeSerialNumber),
        ino: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        links: u64::from(info.nNumberOfLinks),
    })
}

#[cfg(windows)]
pub(crate) fn stat_path(path: &Path) -> io::Result<Stat> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    stat_file(&file)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn stat_file(_file: &File) -> io::Result<Stat> {
    Err(unsupported())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn stat_path(_path: &Path) -> io::Result<Stat> {
    Err(unsupported())
}

#[cfg(not(any(unix, windows)))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity is not implemented on this platform",
    )
}

/// Bytes a caller without privileges can still write on the volume of `directory`, or of a file.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(unsafe_code)]
pub(crate) fn available_space(directory: &Path) -> io::Result<u128> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(directory.as_os_str().as_bytes())?;
    // SAFETY: the structure is plain data for which all zeroes is a valid value.
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is NUL terminated and `info` is a valid destination.
    if unsafe { libc::statfs(path.as_ptr(), &raw mut info) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The field types differ between the supported systems.
    #[allow(clippy::unnecessary_cast, clippy::cast_sign_loss)]
    Ok(info.f_bavail as u128 * info.f_bsize as u128)
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(crate) fn available_space(directory: &Path) -> io::Result<u128> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    // The call refuses files, unlike `statfs`.
    let directory = if directory.is_file() {
        directory.parent().unwrap_or(directory)
    } else {
        directory
    };
    let path: Vec<u16> = directory.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    let none = std::ptr::null_mut();
    // SAFETY: `path` is NUL terminated; the outputs not asked for are null.
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &raw mut available, none, none) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u128::from(available))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(crate) fn available_space(_directory: &Path) -> io::Result<u128> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free space is not implemented on this platform",
    ))
}

#[cfg(unix)]
#[allow(unsafe_code)]
pub(crate) fn owned_by_caller(info: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `getuid` takes no arguments and cannot fail.
    info.uid() == unsafe { libc::getuid() }
}

/// The user whose files this process can touch.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) fn effective_user() -> u32 {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}
