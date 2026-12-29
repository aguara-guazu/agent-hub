use std::fmt;

use crate::runtime::UpstreamError;
use crate::secrets::SecretError;

/// Failure of a gateway operation. 1.0.1 has no dedicated HTTP mapping for these, so the status is 500.
#[derive(Debug)]
pub enum Error {
    Secret(SecretError),
    Upstream(UpstreamError),
}

impl Error {
    pub fn status(&self) -> u16 {
        500
    }

    pub fn code(&self) -> Option<&str> {
        None
    }

    /// The JavaScript class name, which upstream failure messages carry as a prefix.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Secret(_) => "SecretError",
            Self::Upstream(error) => error.name(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Secret(error) => error.fmt(formatter),
            Self::Upstream(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for Error {}

impl From<SecretError> for Error {
    fn from(error: SecretError) -> Self {
        Self::Secret(error)
    }
}

impl From<UpstreamError> for Error {
    fn from(error: UpstreamError) -> Self {
        Self::Upstream(error)
    }
}
