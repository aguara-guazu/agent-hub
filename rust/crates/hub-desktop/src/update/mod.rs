//! The updater of `desktop/src`: the journal of an update, the state that survives it and the trust
//! of what is downloaded. The files are the ones of 1.0.3, which reads and writes them too when an
//! update goes from it or back to it.

pub mod apply;
pub mod bookkeeping;
pub mod contract;
pub mod feed;
pub mod health;
pub mod hint;
pub mod journal;
pub mod lease;
pub mod probe;
#[cfg(unix)]
pub mod recovery;
pub mod report;
pub mod silent;
pub mod store;
pub mod text;
pub mod trust;
pub mod updater;
#[cfg(unix)]
pub mod watchdog;
