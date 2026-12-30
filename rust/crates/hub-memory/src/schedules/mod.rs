//! What runs at a given time.

pub mod activation;
pub mod admin;
pub mod archive;
pub mod artifacts;
pub mod automation;
mod automation_routes;
pub mod contract;
pub mod daily;
pub mod git;
pub mod hours;
pub mod operations;
pub mod ports;
pub mod push_policy;
pub mod quota;
pub mod runtime;
pub mod status;
pub mod store;
pub mod synthesizer;
pub mod templates;
pub mod time;

use hub_js::JsValue;
use hub_store::Transaction;

use crate::error::Result;

/// What the module offers to whoever starts a work session.
pub trait Agenda: Send + Sync {
    /// The runs that were cut and the results nobody read, of a project or of all of them. `None`
    /// when there is nothing to attend to.
    fn attention(&self, sql: &Transaction<'_>, project: Option<&str>) -> Result<Option<JsValue>>;
}
