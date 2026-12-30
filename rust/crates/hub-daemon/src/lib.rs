//! The local daemon (`packages/daemon`): what it keeps on disk and how it follows the hub.

pub mod adapters;
pub mod app;
pub mod chat;
pub mod config;
pub mod consumption;
pub mod detection;
pub mod external_skills;
mod js;
pub mod naming;
mod paths;
pub mod quota;
pub mod state;
pub mod sync;
pub mod unmanaged;

/// A failure with the text the person sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Error {}
