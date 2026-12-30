//! The projects shared with other people.

pub mod archive;
pub mod events;
pub mod network;
pub mod operations;
pub(crate) mod policy;
mod processing;
pub mod projects;
pub mod publications;
mod routes;
mod services;
pub mod update_hint;

use crate::ai::AiConfig;
use crate::caller::AgentContext;
use crate::module::Reply;

/// What the module offers to whoever writes something the other people of a project may want.
pub trait Forum: Send + Sync {
    /// `false` while what was restored has not been compared with the other copies.
    fn open(&self) -> bool;
    /// Publishes for a day what an agent is doing in a shared project.
    fn tell<'a>(&'a self, project: &'a str, text: String, agent: &'a AgentContext)
    -> Reply<'a, ()>;
}

/// The work on a source of a shared project, which its people split among them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub project: String,
    pub key: String,
    pub entity: String,
}

/// Who takes the facts from a version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Turn {
    /// This hub. Without claims when nobody else has the source.
    Ours(Vec<Claim>),
    /// Somebody did it already, or this hub may not write in the project.
    Done,
    /// Another hub is at it.
    Theirs,
}

/// What the module offers to whoever takes facts from a source.
pub trait Shift: Send + Sync {
    fn turn<'a>(&'a self, version: &'a str, config: &'a AiConfig) -> Reply<'a, Turn>;
    /// Publishes what was taken for `claims`.
    fn publish(&self, claims: Vec<Claim>) -> Reply<'_, ()>;
}
