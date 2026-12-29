//! Error carried from validation and domain checks to HTTP and MCP responses.

use std::fmt;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::schema::{Failure, Issue, Schema};

/// Counterpart of `MemoryError`: `message` is sent as `detail`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ContractError {
    #[serde(skip)]
    pub status: u16,
    #[serde(rename = "detail")]
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Provider failure that the job queue retries with backoff.
    #[serde(skip)]
    pub transient: bool,
}

impl ContractError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
            field: None,
            reason: None,
            transient: false,
        }
    }

    pub fn coded(status: u16, message: impl Into<String>, code: &str) -> Self {
        Self {
            code: Some(code.to_owned()),
            ..Self::new(status, message)
        }
    }

    /// The generic handler's answer to an exception that is not a domain error.
    pub fn internal() -> Self {
        Self::new(500, "error interno")
    }
}

impl fmt::Display for ContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ContractError {}

/// `issueField`: dotted path of the first issue below `prefix`, `None` for a root failure without one.
pub fn issue_field(issues: &[Issue], prefix: Option<&str>) -> Option<String> {
    let path = issues.first().filter(|issue| !issue.path.is_empty());
    match (prefix, path.map(Issue::dotted_path)) {
        (Some(prefix), Some(path)) => Some(format!("{prefix}.{path}")),
        (Some(prefix), None) => Some(prefix.to_owned()),
        (None, path) => path,
    }
}

impl From<Failure> for ContractError {
    /// 422 with every issue as `path: message`; `field` names the first one that is not at the root.
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Invalid(issues) => {
                let message = issues
                    .iter()
                    .map(|issue| format!("{}: {}", issue.dotted_path(), issue.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                let field = issue_field(&issues, None);
                Self {
                    field,
                    ..Self::new(422, message)
                }
            }
            Failure::Thrown(_) => Self::internal(),
        }
    }
}

pub fn check(condition: bool, message: &str, status: u16) -> Result<(), ContractError> {
    if condition {
        Ok(())
    } else {
        Err(ContractError::new(status, message))
    }
}

/// `parse` of the memory service: validates and converts to the typed contract.
pub fn parse<T: DeserializeOwned>(
    schema: &Schema,
    input: Option<&Value>,
) -> Result<T, ContractError> {
    let value = schema.parse(input)?;
    serde_json::from_value(value).map_err(|_| ContractError::internal())
}
