//! OAuth 2.1 of protected MCP servers, as `gateway/src/oauth.ts` over `client/auth.js`.
//!
//! The console authorizes in interactive mode. The probe and the gateway run in passive mode:
//! they use and refresh the saved tokens, and never register a client or produce a URL to open.

mod flow;
mod json;
mod schema;
mod store;

pub use json::pretty;

pub use flow::{Callback, Outcome, Provider, ProviderOptions};
pub use store::{OAuthStore, StoreError};

pub const AUTH_NONE: &str = "none";
pub const AUTH_OAUTH: &str = "oauth";
pub const CLIENT_NAME: &str = "Agent Hub";
pub const AUTHORIZATION_REQUIRED_MESSAGE: &str =
    "requiere autorizar la cuenta: usá «Conectar cuenta» en Agent Hub";

#[derive(Debug)]
pub enum OAuthError {
    /// Only the console can go on. `note` explains a refusal of another host.
    AuthorizationRequired {
        note: Option<String>,
    },
    /// An error response of the authorization server; `code` is its `error`.
    Refused {
        code: String,
        message: String,
        /// Set when another host answered without the configured headers.
        note: Option<String>,
    },
    Failed(String),
    /// The token or registration endpoint redirected elsewhere; holds the origin of the target.
    Redirected(String),
    Store(StoreError),
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AuthorizationRequired { note: None } => {
                formatter.write_str(AUTHORIZATION_REQUIRED_MESSAGE)
            }
            Self::AuthorizationRequired { note: Some(note) } => {
                write!(formatter, "{AUTHORIZATION_REQUIRED_MESSAGE} ({note})")
            }
            Self::Refused {
                message,
                note: Some(note),
                ..
            } => formatter.write_str(format!("{message} ({note})").trim_start()),
            Self::Refused { message, .. } | Self::Failed(message) => formatter.write_str(message),
            Self::Redirected(target) => write!(
                formatter,
                "el servidor de autorización redirigió a otra dirección, {target}, y no se envían credenciales ahí"
            ),
            Self::Store(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for OAuthError {}

impl From<StoreError> for OAuthError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}
