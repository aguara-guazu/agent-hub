//! SQLite engine, SQL functions, locks, migrations and local backups.

mod durable;
mod engine;
mod error;
mod functions;
pub mod gate;
mod like;
pub mod locks;
pub mod migrations;
pub mod paths;
mod process;
pub mod restore;
mod value;
pub mod vector;

pub use engine::{DEFAULT_BUSY_TIMEOUT, Engine, Role};
pub use error::{Error, Result};
pub use functions::entity_text;
pub use value::{Cell, Param, Row};
