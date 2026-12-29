//! `packages/gateway`: the MCP gateway between a client and its upstream servers.

pub mod error;
pub mod platform;
pub mod policy;
pub mod secrets;
pub mod spec;

pub use error::Error;
