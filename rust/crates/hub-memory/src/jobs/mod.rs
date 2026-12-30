//! The queue of jobs. A job runs with a lease of three minutes that its process renews, so that
//! the one of a process that died goes back to the queue.

mod claim;
mod queue;
mod retention;
mod runner;
mod worker;

pub use claim::{next_job_at, next_lease_at};
pub use queue::enqueue;
pub use retention::retain;
pub use runner::Runner;
pub use worker::{Status, Wake, Worker};
