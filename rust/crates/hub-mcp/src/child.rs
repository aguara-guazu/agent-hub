//! A server run as a child process, as `client/stdio.js`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::process::Stdio as Pipe;
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::stdio::{Stdio, stdio};
use crate::transport::Channels;

/// Grace given to each step of the shutdown.
const CLOSE_GRACE: Duration = Duration::from_millis(2000);

#[cfg(windows)]
const INHERITED: &[&str] = &[
    "APPDATA",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "PATH",
    "PROCESSOR_ARCHITECTURE",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "USERNAME",
    "USERPROFILE",
    "PROGRAMFILES",
];
#[cfg(not(windows))]
const INHERITED: &[&str] = &["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"];

/// The variables every server inherits; exported shell functions are left out.
pub fn default_environment() -> BTreeMap<OsString, OsString> {
    INHERITED
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (OsString::from(name), value)))
        .filter(|(_, value)| !value.to_string_lossy().starts_with("()"))
        .collect()
}

/// The running process. Call `close` after closing the session; dropping it kills the child.
pub struct ChildServer {
    child: Child,
    writer: JoinHandle<()>,
}

/// Starts `command` with the default environment plus `env`. Its stderr is discarded.
pub fn spawn(
    command: &str,
    args: &[String],
    env: impl IntoIterator<Item = (OsString, OsString)>,
    cwd: Option<&str>,
) -> io::Result<(Channels, ChildServer)> {
    let mut process = Command::new(command);
    process
        .args(args)
        .env_clear()
        .envs(default_environment())
        .envs(env)
        .stdin(Pipe::piped())
        .stdout(Pipe::piped())
        .stderr(Pipe::null())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        process.current_dir(cwd);
    }
    #[cfg(windows)]
    process.creation_flags(0x0800_0000);
    let mut child = process.spawn()?;
    let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(io::Error::other("el proceso no expuso su entrada y salida"));
    };
    let Stdio { channels, writer } = stdio(output, input);
    Ok((channels, ChildServer { child, writer }))
}

impl ChildServer {
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Ends the input, then terminates and finally kills a child that does not exit.
    pub async fn close(mut self) {
        // The writer owns stdin: it closes once every sender is gone.
        if tokio::time::timeout(CLOSE_GRACE, &mut self.writer)
            .await
            .is_err()
        {
            self.writer.abort();
        }
        if self.exited_within(CLOSE_GRACE).await {
            return;
        }
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            terminate(pid);
            if self.exited_within(CLOSE_GRACE).await {
                return;
            }
        }
        let _ = self.child.kill().await;
    }

    async fn exited_within(&mut self, grace: Duration) -> bool {
        tokio::time::timeout(grace, self.child.wait()).await.is_ok()
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn terminate(pid: u32) {
    if let Ok(pid @ 1..) = i32::try_from(pid) {
        // SAFETY: `kill` reads two integers. The pid is positive and belongs to a child that has
        // not been waited for, so it cannot have been reused.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}
