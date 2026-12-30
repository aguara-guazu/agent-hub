//! The projects shared with other people.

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
