//! SQLite engine, SQL functions, locks, migrations and local backups.

pub mod database;
mod durable;
mod engine;
mod error;
mod functions;
pub mod gate;
mod like;
pub mod locks;
pub mod migrations;
pub mod paths;
mod pending;
mod process;
pub mod restore;
mod value;
pub mod vector;

pub use database::{Database, DatabaseOptions, Transaction};
pub use engine::{DEFAULT_BUSY_TIMEOUT, Engine, Role};
pub use error::{Error, Result};
pub use functions::entity_text;
pub use pending::Pending;
pub use value::{Cell, Param, Row};
