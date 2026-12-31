//! Failures of the work on the memory.

use std::fmt;

use hub_contracts::ContractError;
use hub_js::JsValue;

use crate::data::{Data, js, object};

/// A refusal reaches whoever asked; a failure of the database keeps its text for the job queue and
/// the log, and turns into [`ContractError`] at the edge of the module.
#[derive(Debug)]
pub enum Error {
    Refused(ContractError),
    Store(hub_store::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn code(&self) -> Option<String> {
        match self {
            Self::Refused(error) => error.code.clone(),
            Self::Store(error) => error.code(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(error) => error.fmt(formatter),
            Self::Store(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for Error {}

impl From<ContractError> for Error {
    fn from(error: ContractError) -> Self {
        Self::Refused(error)
    }
}

impl From<hub_contracts::schema::Failure> for Error {
    fn from(error: hub_contracts::schema::Failure) -> Self {
        Self::Refused(error.into())
    }
}

impl From<hub_store::Error> for Error {
    fn from(error: hub_store::Error) -> Self {
        Self::Store(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Store(error.into())
    }
}

impl From<hub_js::Error> for Error {
    fn from(error: hub_js::Error) -> Self {
        Self::Store(error.into())
    }
}

/// What the routes answer. MCP hides the text of a failure of the database behind its own.
impl From<Error> for ContractError {
    fn from(error: Error) -> Self {
        const CODES: [&str; 3] = [
            "restart_required",
            "database_admission_closed",
            "restore_diagnostics_busy",
        ];
        let error = match error {
            Error::Refused(error) => return error,
            Error::Store(error) => error,
        };
        match error.code() {
            Some(code) if error.status() == 503 && CODES.contains(&code.as_str()) => {
                Self::coded(503, code.as_str(), &code)
            }
            _ => Self::internal(),
        }
    }
}

/// What a refusal answers.
pub fn refusal(error: &ContractError) -> JsValue {
    let mut answer = Data::new(Some(&object([("detail", js(error.message.as_str()))])));
    let details = [
        ("code", &error.code),
        ("field", &error.field),
        ("reason", &error.reason),
    ];
    for (name, detail) in details {
        if let Some(detail) = detail.as_deref().filter(|detail| !detail.is_empty()) {
            answer.set(name, detail);
        }
    }
    answer.into_value()
}
