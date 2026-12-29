//! `packages/gateway`: the MCP gateway between a client and its upstream servers.

pub mod audit;
pub mod error;
mod files;
mod js;
pub mod memory_bridge;
pub mod memory_outbox;
pub mod orca_workspace;
pub mod platform;
pub mod policy;
pub mod runtime;
pub mod secrets;
pub mod spec;
pub mod tool_schema;
pub mod tui_session;

pub use error::Error;
