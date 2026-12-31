//! `process-identity.ts` and the process probes of `update-rollback.ts`.
//!
//! A process is told apart from another that reuses its pid by its start time. On macOS and Linux
//! it is the text of `ps -o lstart=`, compared as it is: the journals of the updater keep it.

use std::ffi::OsString;
use std::time::Duration;

use crate::command::Runner;

const PS_LIMIT: Duration = Duration::from_secs(5);

/// The absence of data is not an exit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Identity {
    Alive(String),
    /// Proven not to exist.
    Gone,
    /// It could not be inspected.
    Unknown,
}

fn listing(pid: u32) -> Vec<OsString> {
    ["-o", "lstart=", "-p", &pid.to_string()]
        .map(OsString::from)
        .to_vec()
}

/// `ps` ends with code 1 and prints nothing when the pid does not exist; any other failure or the
/// time running out says nothing.
pub async fn probe(runner: &dyn Runner, pid: u32) -> Identity {
    match tokio::time::timeout(PS_LIMIT, runner.run("/bin/ps", listing(pid))).await {
        Ok(Ok(output)) => match output.trim() {
            "" => Identity::Gone,
            start => Identity::Alive(start.to_owned()),
        },
        Ok(Err(failed)) if failed.code == Some(1) && failed.stdout.trim().is_empty() => {
            Identity::Gone
        }
        _ => Identity::Unknown,
    }
}

/// The start time, or `None` when `ps` gives none, whatever the reason.
pub async fn start_time(runner: &dyn Runner, pid: u32) -> Option<String> {
    let output = tokio::time::timeout(PS_LIMIT, runner.run("/bin/ps", listing(pid))).await;
    let output = output.ok()?.ok()?;
    Some(output.trim().to_owned()).filter(|start| !start.is_empty())
}

/// The identity of the core for a coordinated stop. On macOS and Linux a `ps` that fails counts
/// as gone, as in 1.0.3; on Windows the inspection tells both apart.
pub async fn core_identity(runner: &dyn Runner, pid: u32) -> Identity {
    if cfg!(windows) {
        use hub_gateway::native_process::{Inspection, inspect_native_process};
        return match inspect_native_process(pid).await {
            Inspection::Running(found) => Identity::Alive(found.started),
            Inspection::Exited => Identity::Gone,
            Inspection::Unavailable => Identity::Unknown,
        };
    }
    start_time(runner, pid)
        .await
        .map_or(Identity::Gone, Identity::Alive)
}
