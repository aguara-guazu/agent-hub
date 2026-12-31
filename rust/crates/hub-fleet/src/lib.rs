//! The agents that the hub starts itself: one process for each, with everything that it starts,
//! and the protocol that each program speaks.

mod activity;
mod claude;
mod codex;
pub mod fleet;
#[cfg(unix)]
pub mod host;
#[cfg(windows)]
pub mod job;
mod kiro;
pub mod launch;
pub mod login;
mod moment;
pub mod programs;
mod questions;
mod session;
pub mod status;

pub use activity::{Activity, Item, Kind};
pub use session::Later;
