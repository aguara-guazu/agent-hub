use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// Failure reported by SQLite, keeping its message and extended result code.
    Sqlite {
        message: String,
        errcode: Option<i32>,
    },
    Js(hub_js::Error),
    /// Refusal identified by the code 1.0.1 returns.
    Rejected {
        code: String,
        status: u16,
    },
    Io(std::io::Error),
    /// Failure carried by the two properties of the error of 1.0.1, such as one of the recovery
    /// at start or of a damaged gzip entry.
    Recovery {
        message: String,
        code: Option<String>,
    },
    /// The volume cannot hold a backup; `missing_mib` is known only before writing.
    Space {
        missing_mib: Option<u128>,
    },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn rejected(code: impl Into<String>) -> Self {
        Self::Rejected {
            code: code.into(),
            status: 500,
        }
    }

    /// Refusal of a database that is closed to new work.
    pub fn unavailable(code: impl Into<String>) -> Self {
        Self::Rejected {
            code: code.into(),
            status: 503,
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::Rejected { status, .. } => *status,
            Self::Space { .. } => 507,
            _ => 500,
        }
    }

    /// A recovery failure with `message`, keeping the code of `cause`.
    pub(crate) fn recovery(cause: &Self, message: impl Into<String>) -> Self {
        Self::Recovery {
            message: message.into(),
            code: cause.code(),
        }
    }

    /// The `code` property 1.0.1 sets on the error, which the routes and the interface read.
    pub fn code(&self) -> Option<String> {
        let code = match self {
            Self::Recovery { code, .. } => return code.clone(),
            Self::Rejected { code, .. } => match code.as_str() {
                "restart_required"
                | "database_admission_closed"
                | "restore_diagnostics_busy"
                | "restore_diagnostics_reentrant" => code,
                _ => return None,
            },
            Self::Io(cause) => system_code(cause)?,
            Self::Sqlite { .. } => "ERR_SQLITE_ERROR",
            Self::Space { .. } => "snapshot_insufficient_space",
            Self::Js(_) => return None,
        };
        Some(code.to_owned())
    }

    /// The text 1.0.1 shows for a refusal that carries one besides its code.
    pub fn message(&self) -> Option<String> {
        match self {
            Self::Space {
                missing_mib: Some(missing),
            } => Some(format!(
                "No hay espacio suficiente para el respaldo. Liberá al menos {missing} MiB y \
                 volvé a intentarlo."
            )),
            Self::Space { missing_mib: None } => Some(
                "Se agotó el espacio para el respaldo. Liberá espacio y volvé a intentarlo."
                    .to_owned(),
            ),
            _ => None,
        }
    }

    /// Primary SQLite result code.
    pub fn sqlite_code(&self) -> Option<i32> {
        match self {
            Self::Sqlite { errcode, .. } => errcode.map(|code| code & 0xff),
            _ => None,
        }
    }

    /// `SQLITE_BUSY` or `SQLITE_LOCKED`.
    pub fn is_busy(&self) -> bool {
        matches!(self.sqlite_code(), Some(5 | 6))
    }
}

/// Name Node gives a system error. Errors without a number of the system, and numbers outside the
/// table, have no name.
fn system_code(error: &std::io::Error) -> Option<&'static str> {
    let code = error.raw_os_error()?;
    #[cfg(unix)]
    return unix_name(code);
    #[cfg(windows)]
    return windows_name(code);
    #[cfg(not(any(unix, windows)))]
    None
}

#[cfg(unix)]
fn unix_name(code: i32) -> Option<&'static str> {
    Some(match code {
        libc::ENOENT => "ENOENT",
        libc::EIO => "EIO",
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::EEXIST => "EEXIST",
        libc::ENOTDIR => "ENOTDIR",
        libc::EISDIR => "EISDIR",
        libc::ENOTEMPTY => "ENOTEMPTY",
        libc::EROFS => "EROFS",
        libc::ENOSPC => "ENOSPC",
        libc::EDQUOT => "EDQUOT",
        libc::EBUSY => "EBUSY",
        libc::EXDEV => "EXDEV",
        _ => return None,
    })
}

/// `uv_translate_sys_error` of libuv 1.52.1 (`src/win/error.c`) for the names above, by the
/// numbers of `winerror.h`. libuv names no Windows error `ENOTDIR` or `EDQUOT`, and reports a
/// denied access as `EPERM`.
#[cfg(any(windows, test))]
fn windows_name(code: i32) -> Option<&'static str> {
    Some(match code {
        2 | 3 | 15 | 123 | 126 | 161 | 203 | 267 | 4392 | 11001 | 11004 => "ENOENT",
        23
        | 31
        | 110
        | 156
        | 205
        | 1101..=1104
        | 1106
        | 1111
        | 1117
        | 1129
        | 1165
        | 1166
        | 1393 => "EIO",
        740 | 1920 | 10013 => "EACCES",
        5 | 1314 => "EPERM",
        80 | 183 => "EEXIST",
        1 => "EISDIR",
        145 => "ENOTEMPTY",
        19 => "EROFS",
        39 | 82 | 112 | 277 | 1100 => "ENOSPC",
        32 | 33 | 231 => "EBUSY",
        17 => "EXDEV",
        _ => return None,
    })
}

/// Failure reading a gzip entry. A damaged stream is the `Z_DATA_ERROR` of the Node decoder;
/// the errors of the file beneath it keep their own name.
pub(crate) fn gzip_failure(error: Error) -> Error {
    use std::io::ErrorKind as Kind;
    match error {
        Error::Io(cause)
            if cause.raw_os_error().is_none()
                && matches!(cause.kind(), Kind::InvalidData | Kind::InvalidInput) =>
        {
            Error::Recovery {
                message: cause.to_string(),
                code: Some("Z_DATA_ERROR".to_owned()),
            }
        }
        other => other,
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite { message, .. } => f.write_str(message),
            Self::Js(error) => error.fmt(f),
            Self::Rejected { code, .. } => f.write_str(code),
            Self::Io(error) => error.fmt(f),
            Self::Recovery { message, .. } => f.write_str(message),
            Self::Space { .. } => f.write_str("snapshot_insufficient_space"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        let (message, errcode) = match error {
            rusqlite::Error::SqliteFailure(cause, message) => (
                message.unwrap_or_else(|| cause.to_string()),
                Some(cause.extended_code),
            ),
            rusqlite::Error::SqlInputError { error, msg, .. } => (msg, Some(error.extended_code)),
            other => (other.to_string(), None),
        };
        Self::Sqlite { message, errcode }
    }
}

impl From<hub_js::Error> for Error {
    fn from(error: hub_js::Error) -> Self {
        Self::Js(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// The numbers of the Windows table, as the system headers define them.
#[cfg(windows)]
const _: () = {
    use windows_sys::Win32::Foundation as win;
    assert!(win::ERROR_ACCESS_DENIED == 5 && win::ERROR_PRIVILEGE_NOT_HELD == 1314);
    assert!(win::ERROR_WRITE_PROTECT == 19 && win::ERROR_DISK_FULL == 112);
    assert!(win::ERROR_HANDLE_DISK_FULL == 39 && win::ERROR_CANNOT_MAKE == 82);
    assert!(win::ERROR_EA_TABLE_FULL == 277 && win::ERROR_END_OF_MEDIA == 1100);
    assert!(win::ERROR_FILE_NOT_FOUND == 2 && win::ERROR_PATH_NOT_FOUND == 3);
    assert!(win::ERROR_INVALID_FUNCTION == 1 && win::ERROR_DIRECTORY == 267);
    assert!(win::ERROR_SHARING_VIOLATION == 32 && win::ERROR_LOCK_VIOLATION == 33);
    assert!(win::ERROR_ALREADY_EXISTS == 183 && win::ERROR_FILE_EXISTS == 80);
    assert!(win::ERROR_DIR_NOT_EMPTY == 145 && win::ERROR_NOT_SAME_DEVICE == 17);
    assert!(win::ERROR_IO_DEVICE == 1117 && win::ERROR_CRC == 23);
    assert!(win::ERROR_CANT_ACCESS_FILE == 1920 && win::ERROR_ELEVATION_REQUIRED == 740);
};

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::io;
    use std::io::{Read, Write};

    use flate2::read::MultiGzDecoder;
    use flate2::write::GzEncoder;

    use super::{Error, gzip_failure, windows_name};

    #[cfg(unix)]
    fn code(error: std::io::Error) -> Option<String> {
        Error::Io(error).code()
    }

    #[cfg(unix)]
    #[test]
    fn a_system_error_is_named_as_by_node() {
        for (number, name) in [
            (libc::EACCES, "EACCES"),
            (libc::EPERM, "EPERM"),
            (libc::EROFS, "EROFS"),
            (libc::ENOSPC, "ENOSPC"),
            (libc::EDQUOT, "EDQUOT"),
            (libc::EISDIR, "EISDIR"),
            (libc::ENOENT, "ENOENT"),
            (libc::ENOTDIR, "ENOTDIR"),
            (libc::EIO, "EIO"),
        ] {
            assert_eq!(
                code(io::Error::from_raw_os_error(number)).as_deref(),
                Some(name)
            );
        }
        assert_eq!(code(io::Error::from_raw_os_error(libc::EMFILE)), None);
        assert_eq!(code(io::Error::from(io::ErrorKind::PermissionDenied)), None);
    }

    #[test]
    fn a_windows_error_is_named_as_by_libuv() {
        for (number, name) in [
            (1920, "EACCES"),
            (5, "EPERM"),
            (19, "EROFS"),
            (112, "ENOSPC"),
            (39, "ENOSPC"),
            (1100, "ENOSPC"),
            (1117, "EIO"),
            (1, "EISDIR"),
            (2, "ENOENT"),
            (267, "ENOENT"),
            (32, "EBUSY"),
        ] {
            assert_eq!(windows_name(number), Some(name), "{number}");
        }
        // ERROR_DISK_QUOTA_EXCEEDED, which libuv leaves unnamed.
        assert_eq!(windows_name(1295), None);
    }

    #[test]
    fn a_damaged_gzip_stream_is_a_data_error() {
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&[7; 4096]).expect("memory");
        let sound = encoder.finish().expect("memory");
        let mut wrong_checksum = sound.clone();
        let end = wrong_checksum.len() - 8;
        wrong_checksum[end] ^= 1;
        for damaged in [b"not a gzip stream".to_vec(), wrong_checksum] {
            let failure = MultiGzDecoder::new(damaged.as_slice())
                .read_to_end(&mut Vec::new())
                .expect_err("damaged");
            let failure = gzip_failure(Error::Io(failure));
            assert_eq!(failure.code().as_deref(), Some("Z_DATA_ERROR"), "{failure}");
        }
        // A stream cut short is another error of the decoder, outside the table.
        let failure = MultiGzDecoder::new(&sound[..sound.len() / 2])
            .read_to_end(&mut Vec::new())
            .expect_err("cut");
        assert_eq!(gzip_failure(Error::Io(failure)).code(), None);
    }
}
