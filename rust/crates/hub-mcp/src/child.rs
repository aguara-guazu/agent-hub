//! A server run as a child process, as `client/stdio.js`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::process::Stdio as Pipe;
use std::time::Duration;

use tokio::process::{Child, ChildStderr, Command};
use tokio::task::JoinHandle;

use crate::stdio::{Stdio, stdio};
use crate::transport::Channels;

/// Grace given to each step of the shutdown.
#[cfg(not(windows))]
const CLOSE_GRACE: Duration = Duration::from_millis(2000);
/// Windows: how long the tree has to leave on its own, while its root still links the children.
#[cfg(windows)]
const TREE_GRACE: Duration = Duration::from_millis(1500);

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

#[cfg(windows)]
const NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn windows_program(
    command: &str,
    environment: &BTreeMap<OsString, OsString>,
    cwd: Option<&str>,
) -> std::path::PathBuf {
    let variable = |wanted: &str| {
        environment
            .iter()
            .find(|(name, _)| name.to_string_lossy().eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.to_string_lossy().into_owned())
    };
    resolve_program(
        command,
        variable("PATH").as_deref(),
        variable("PATHEXT").as_deref(),
        cwd,
        std::path::Path::is_file,
    )
    .unwrap_or_else(|| command.into())
}

/// The file Windows would run for `command`, as `cross-spawn` finds it: `Command` alone only
/// finds `.exe`, and `npx` is a `.cmd`. The working directory goes before `PATH`.
#[cfg(any(windows, test))]
fn resolve_program(
    command: &str,
    path: Option<&str>,
    extensions: Option<&str>,
    cwd: Option<&str>,
    is_file: impl Fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    use std::path::Path;

    let extensions = extensions
        .filter(|list| !list.is_empty())
        .unwrap_or(".EXE;.CMD;.BAT;.COM");
    let mut suffixes: Vec<&str> = extensions.split(';').filter(|x| !x.is_empty()).collect();
    let name = command.rsplit(['/', '\\']).next().unwrap_or(command);
    if name.contains('.') {
        suffixes.insert(0, "");
    }
    let base = Path::new(cwd.unwrap_or("."));
    let directories: Vec<_> = if command.contains(['/', '\\']) {
        vec![base.to_path_buf()]
    } else {
        std::iter::once(base.to_path_buf())
            .chain(
                path.unwrap_or_default()
                    .split(';')
                    .map(|entry| entry.trim_matches('"'))
                    .filter(|entry| !entry.is_empty())
                    .map(|entry| base.join(entry)),
            )
            .collect()
    };
    directories.iter().find_map(|directory| {
        suffixes
            .iter()
            .map(|suffix| directory.join(format!("{command}{suffix}")))
            .find(|candidate| is_file(candidate))
    })
}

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

/// What becomes of the stderr of a child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Errors {
    Discarded,
    /// To be read from `ChildServer::errors`, or the child blocks once the pipe is full.
    Kept,
}

/// Starts `command` with the default environment plus `env`.
pub fn spawn(
    command: &str,
    args: &[String],
    env: impl IntoIterator<Item = (OsString, OsString)>,
    cwd: Option<&str>,
    errors: Errors,
) -> io::Result<(Channels, ChildServer)> {
    let environment: BTreeMap<OsString, OsString> =
        default_environment().into_iter().chain(env).collect();
    #[cfg(windows)]
    let command = windows_program(command, &environment, cwd);
    let mut process = Command::new(command);
    process
        .args(args)
        .env_clear()
        .envs(environment)
        .stdin(Pipe::piped())
        .stdout(Pipe::piped())
        .stderr(match errors {
            Errors::Discarded => Pipe::null(),
            Errors::Kept => Pipe::piped(),
        })
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        process.current_dir(cwd);
    }
    #[cfg(windows)]
    process.creation_flags(NO_WINDOW);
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

    /// Only once, and only of a child started with `Errors::Kept`.
    pub fn errors(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Ends the input, then terminates and finally kills a child that does not exit.
    #[cfg(not(windows))]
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

    /// Ends the input and kills the whole tree of a child that does not exit: killing only the
    /// root, often the `cmd.exe` of `npx` or `uvx`, orphans the server.
    #[cfg(windows)]
    pub async fn close(mut self) {
        let left = tokio::time::timeout(TREE_GRACE, async {
            // The writer owns stdin: it closes once every sender is gone.
            let _ = (&mut self.writer).await;
            let _ = self.child.wait().await;
        })
        .await;
        if left.is_ok() {
            return;
        }
        self.writer.abort();
        if let Some(pid) = self.child.id() {
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
            // A failure leaves the plain kill below.
            let _ = Command::new(format!("{root}\\System32\\taskkill.exe"))
                .args(["/pid", &pid.to_string(), "/T", "/F"])
                .stdin(Pipe::null())
                .stdout(Pipe::null())
                .stderr(Pipe::null())
                .creation_flags(NO_WINDOW)
                .status()
                .await;
        }
        let _ = self.child.kill().await;
    }

    #[cfg(not(windows))]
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

#[cfg(test)]
mod tests;
