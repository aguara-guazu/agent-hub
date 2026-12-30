//! `packages/gateway`: the MCP gateway between a client and its upstream servers.

pub mod audit;
pub mod error;
mod files;
pub mod headless;
mod js;
pub mod legacy_gateways;
pub mod memory_bridge;
pub mod memory_lifecycle;
pub mod memory_outbox;
pub mod native_process;
pub mod orca_workspace;
pub mod platform;
pub mod policy;
pub mod reach;
pub mod runtime;
pub mod secrets;
pub mod server;
mod skills;
pub mod spec;
pub mod tool_schema;
pub mod tui_session;

pub use error::Error;
