//! The tools of the system that the desktop runs, behind a trait so that they can be replaced.

use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use hub_gateway::platform::{Signal, kill_group};
use tokio::time::Instant;

use crate::BoxFuture;

/// Limit of what a tool may print, the one of the original.
const MAX_OUTPUT: usize = 8 * 1024 * 1024;

/// A tool that did not end well.
#[derive(Debug, Default)]
pub struct Failed {
    /// `None` when it did not start or a signal ended it.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub message: String,
}

pub trait Runner: Send + Sync {
    /// Gives what the tool printed when it ends with code zero.
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: Vec<OsString>,
    ) -> BoxFuture<'a, Result<String, Failed>>;
}

/// The tools of this computer.
pub struct System;

/// The program, and the command line that names it in a failure.
fn program(command: &str, args: &[OsString]) -> (tokio::process::Command, String) {
    let line = args.iter().fold(command.to_owned(), |line, argument| {
        format!("{line} {}", argument.to_string_lossy())
    });
    let mut program = tokio::process::Command::new(command);
    crate::appimage::clean(program.as_std_mut());
    // Without it a console window shows for a moment.
    #[cfg(windows)]
    program.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    program.args(args).stdin(Stdio::null()).kill_on_drop(true);
    (program, line)
}

fn told(output: std::io::Result<std::process::Output>, line: &str) -> Result<String, Failed> {
    let output = output.map_err(|error| Failed {
        message: format!("Command failed: {line}\n{error}"),
        ..Failed::default()
    })?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let fits = output.stdout.len() <= MAX_OUTPUT && output.stderr.len() <= MAX_OUTPUT;
    if output.status.success() && fits {
        return Ok(text(&output.stdout));
    }
    let stderr = text(&output.stderr);
    Err(Failed {
        code: output.status.code().filter(|_| fits),
        stdout: text(&output.stdout),
        message: format!("Command failed: {line}\n{stderr}"),
        stderr,
    })
}

impl Runner for System {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: Vec<OsString>,
    ) -> BoxFuture<'a, Result<String, Failed>> {
        Box::pin(async move {
            let (mut program, line) = program(command, &args);
            told(program.output().await, &line)
        })
    }
}

/// Time for the versioned copy, all its commands together.
pub const COPY_LIMIT: Duration = Duration::from_secs(3 * 60);
/// Time for one command that only reads.
pub const QUERY_LIMIT: Duration = Duration::from_secs(15);
const QUERIES: [&str; 2] = ["/usr/libexec/PlistBuddy", "/bin/ps"];

/// [`System`] for what the start waits for: a command whose time is over is killed with its group,
/// and fails. The queries have their own time; the rest share the one that starts with this.
pub struct Limited {
    until: Instant,
    query: Duration,
}

impl Limited {
    pub fn new(copy: Duration, query: Duration) -> Self {
        Self {
            until: Instant::now() + copy,
            query,
        }
    }
}

impl Runner for Limited {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: Vec<OsString>,
    ) -> BoxFuture<'a, Result<String, Failed>> {
        Box::pin(async move {
            let limit = if QUERIES.contains(&command) {
                self.query
            } else {
                self.until.saturating_duration_since(Instant::now())
            };
            let (mut program, line) = program(command, &args);
            #[cfg(unix)]
            program.process_group(0);
            let child = program
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            let child = match child {
                Ok(child) => child,
                Err(error) => return told(Err(error), &line),
            };
            let pid = child.id();
            let output = child.wait_with_output();
            tokio::pin!(output);
            if let Ok(output) = tokio::time::timeout(limit, &mut output).await {
                return told(output, &line);
            }
            // The child is not reaped yet, so its pid still names its group.
            if let Some(pid) = pid {
                let _ = kill_group(pid, Signal::Kill);
            }
            Err(Failed {
                message: format!("Command failed: {line}\nETIMEDOUT"),
                ..Failed::default()
            })
        })
    }
}

/// Starts a program that outlives the app.
pub trait Spawner: Send + Sync {
    /// Fails when the program could not be started.
    fn spawn(&self, command: &std::path::Path, args: &[&str]) -> Result<(), String>;
}

impl Spawner for System {
    fn spawn(&self, command: &std::path::Path, args: &[&str]) -> Result<(), String> {
        let mut program = std::process::Command::new(command);
        crate::appimage::clean(&mut program);
        program
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut program, 0);
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{
                CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
            };
            std::os::windows::process::CommandExt::creation_flags(
                &mut program,
                DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            );
        }
        let mut child = program
            .spawn()
            .map_err(|error| format!("spawn {} {error}", command.display()))?;
        // Reaped if it ends while the app still runs.
        std::thread::spawn(move || child.wait());
        Ok(())
    }
}
