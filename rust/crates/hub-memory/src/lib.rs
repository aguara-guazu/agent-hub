//! The memory service (`packages/memory`): one folder per product module, joined by [`Registry`].

pub mod agents;
pub mod ai;
pub mod assistants;
pub mod caller;
pub mod cancel;
pub mod clis;
pub mod connectors;
pub mod context;
pub mod data;
pub mod decisions;
pub mod engines;
pub mod error;
pub mod interhub;
pub mod jobs;
pub mod log;
pub mod module;
pub mod presence;
pub mod projects;
pub mod redact;
pub mod registry;
pub mod report;
pub mod schedules;
pub mod service;
pub mod sharing;
pub mod skills;
pub mod sql;
pub mod stop;
pub mod store;
pub mod system;
pub mod transcriptions;

pub use caller::{AgentContext, Caller};
pub use cancel::{Cancel, CancelHandle};
pub use context::{Clock, Context, Host, Signals, Switches, SystemClock};
pub use error::Error;
pub use module::{
    Access, Body, Busy, Call, Job, JobEnd, JobFailure, JobRun, Module, Operation, Reply, Request,
    Response, Route, Scope,
};
pub use registry::{Doors, Records, Registry, RouteId};
