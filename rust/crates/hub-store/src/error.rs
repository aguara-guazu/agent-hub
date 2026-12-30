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
    /// Failure of the recovery at start: `message` and `code` are the two properties of the
    /// error of 1.0.1.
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

/// Name Node gives a system error.
fn system_code(error: &std::io::Error) -> Option<&'static str> {
    use std::io::ErrorKind as Kind;
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EPERM) {
        return Some("EPERM");
    }
    Some(match error.kind() {
        Kind::NotFound => "ENOENT",
        Kind::PermissionDenied => "EACCES",
        Kind::AlreadyExists => "EEXIST",
        Kind::NotADirectory => "ENOTDIR",
        Kind::IsADirectory => "EISDIR",
        Kind::DirectoryNotEmpty => "ENOTEMPTY",
        Kind::ReadOnlyFilesystem => "EROFS",
        Kind::StorageFull => "ENOSPC",
        Kind::QuotaExceeded => "EDQUOT",
        Kind::ResourceBusy => "EBUSY",
        Kind::CrossesDevices => "EXDEV",
        _ => return None,
    })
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
