use std::fmt;
use std::io;
use std::path::PathBuf;

/// What fails in the desktop. `Display` gives the text of 1.0.3.
#[derive(Debug)]
pub enum Error {
    /// The copy of the runtime that the app runs from does not pass the check.
    RuntimeCopyInvalid(PathBuf),
    /// The state of the runtime exists but cannot be read for sure: nothing is removed meanwhile.
    RuntimeState(String),
    /// Why the start of the core gave no session.
    Startup(String),
    Command(String),
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeCopyInvalid(path) => write!(
                formatter,
                "La copia del runtime en {} no pasa la verificación",
                path.display()
            ),
            Self::RuntimeState(message) | Self::Startup(message) | Self::Command(message) => {
                formatter.write_str(message)
            }
            Self::Io(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
