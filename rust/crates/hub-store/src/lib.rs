//! SQLite engine, SQL functions, locks, migrations and local backups.

pub mod backup_key;
pub mod database;
pub mod database_files;
mod durable;
mod engine;
mod error;
mod functions;
pub mod gate;
mod like;
pub mod locks;
mod log;
pub mod migrations;
pub mod paths;
mod pending;
mod platform;
mod process;
pub mod restore;
mod secret;
pub mod sequences;
pub mod snapshot;
pub mod upgrade;
mod value;
pub mod vault;
pub mod vector;
#[cfg(windows)]
mod wincred;

pub use database::{Database, DatabaseOptions, Transaction};
pub use durable::publish;
pub use engine::{DEFAULT_BUSY_TIMEOUT, Engine, Role};
pub use error::{Error, Result};
pub use functions::entity_text;
pub use log::{EventSink, set_event_sink, set_log_sink};
pub use pending::Pending;
pub use secret::Secret;
pub use value::{Cell, Param, Row};
