//! What every module receives when it is built.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use hub_contracts::modules::ModuleId;
use hub_store::Database;
use hub_store::vault::Vault;

use crate::log::Log;

/// The preferences of the person, read again on every request.
pub trait Switches: Send + Sync {
    fn enabled(&self, module: ModuleId) -> bool;
    /// The global collaboration switch, apart from the module of agents.
    fn collaboration(&self) -> bool;
}

/// To be called once the transaction is committed: whoever listens reads the database again.
pub trait Signals: Send + Sync {
    /// A resource the interface follows with its long poll.
    fn changed(&self, resource: &'static str);
    /// A job may have become claimable.
    fn wake_jobs(&self);
    /// Something a shared project publishes may have changed.
    fn sharing_dirty(&self);
    /// A line for the log of the service.
    fn log(&self, _line: &str) {}
}

pub trait Clock: Send + Sync {
    /// Milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
    }
}

/// The machine and the program, as a report names them.
#[derive(Clone, Debug)]
pub struct Host {
    pub version: String,
    /// Name, version and architecture of the system: `darwin 25.6.0 (arm64)`.
    pub system: String,
    /// The folder of the person.
    pub home: PathBuf,
}

/// A module that needs another one declares a trait in the module that offers it, and receives the
/// implementation apart from this.
#[derive(Clone)]
pub struct Context {
    pub db: Database,
    pub directory: PathBuf,
    pub vault: Arc<Vault>,
    pub clock: Arc<dyn Clock>,
    pub signals: Arc<dyn Signals>,
    pub switches: Arc<dyn Switches>,
    pub host: Arc<Host>,
    /// `hub.log`. The other logs are in the same folder.
    pub log: Arc<Log>,
}
