//! `packages/gateway`: the MCP gateway between a client and its upstream servers.

pub mod audit;
pub mod error;
pub mod memory_bridge;
pub mod platform;
pub mod policy;
pub mod runtime;
pub mod secrets;
pub mod spec;

pub use error::Error;
