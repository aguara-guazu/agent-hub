//! The teams of agents: the plan that the person approves, the processes of its members and what
//! each of them does.

mod commands;
#[cfg(unix)]
mod dependencies;
pub mod launch;
pub mod runtime;
pub mod stopping;
pub mod workspaces;
