//! The tools of the system that the desktop runs, behind a trait so that they can be replaced.

use std::ffi::OsString;
use std::process::Stdio;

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

impl Runner for System {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: Vec<OsString>,
    ) -> BoxFuture<'a, Result<String, Failed>> {
        Box::pin(async move {
            let line = args.iter().fold(command.to_owned(), |line, argument| {
                format!("{line} {}", argument.to_string_lossy())
            });
            let mut program = tokio::process::Command::new(command);
            crate::appimage::clean(program.as_std_mut());
            // Without it a console window shows for a moment.
            #[cfg(windows)]
            program.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
            let output = program
                .args(&args)
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output()
                .await
                .map_err(|error| Failed {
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
