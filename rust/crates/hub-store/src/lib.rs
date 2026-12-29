//! SQLite engine, SQL functions, locks, migrations and local backups.

mod engine;
mod error;
mod functions;
mod like;
mod value;
pub mod vector;

pub use engine::{DEFAULT_BUSY_TIMEOUT, Engine, Role};
pub use error::{Error, Result};
pub use functions::entity_text;
pub use value::{Cell, Param, Row};
