//! What the desktop app does without showing anything.

pub mod active_tile;
pub mod appimage;
pub mod autostart;
pub mod autostart_offer;
pub mod clients;
pub mod command;
pub mod entry;
pub mod environment;
mod error;
#[cfg(unix)]
pub mod gateway_runtime;
pub mod http;
pub mod hub_stop;
pub mod i18n;
pub mod language;
pub mod legacy;
mod leveldb;
pub mod lifecycle;
pub mod login_item;
pub mod modules;
pub mod monitor;
pub mod navigation;
pub mod paths;
pub mod pending_restarts;
pub mod process_identity;
pub mod session;
pub mod stop_intent;
pub mod stored_pdf;
pub mod supervisor;
pub mod tray;
pub mod update;
pub mod upgrade_text;
pub mod version_info;
pub mod visibility;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub use error::Error;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The time in milliseconds.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Takes one line of the technical log of the updater and of the processes.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// A task that panics ends alone, and nobody reads the error output of an app opened from its icon.
/// For once in the process, before its tasks start.
pub fn record_panics(log: Log) {
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        log(&format!("[desktop] {panic}"));
        usual(panic);
    }));
}

/// A lock whose holder cannot leave the value half changed.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
