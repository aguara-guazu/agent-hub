//! `desktop/src`: what the desktop app does without showing anything.

pub mod autostart;
pub mod command;
pub mod environment;
mod error;
#[cfg(unix)]
pub mod gateway_runtime;
pub mod http;
pub mod hub_stop;
pub mod login_item;
pub mod paths;
pub mod process_identity;
pub mod session;
pub mod stop_intent;
pub mod supervisor;
pub mod update;
pub mod upgrade_text;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub use error::Error;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Takes one line of the technical log of the updater and of the processes.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// A lock whose holder cannot leave the value half changed.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
