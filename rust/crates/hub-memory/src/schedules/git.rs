//! Read-only probes of the repositories of this computer.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::error::Error;
use crate::module::Reply;

const TIME_LIMIT: Duration = Duration::from_secs(20);
const OUTPUT_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct Probe {
    /// `None` when git did not finish by itself.
    pub code: Option<i32>,
    /// Empty unless the code is zero.
    pub stdout: String,
}

pub trait Git: Send + Sync {
    fn run<'a>(&'a self, args: &'a [&'a str], directory: &'a Path) -> Reply<'a, Probe, Error>;
}

/// The installed git, without terminal prompts and limited to https and ssh.
pub struct InstalledGit;

/// Variables of the Hub and of git that the child must not inherit.
fn withheld(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("AGENTHUB_") || upper.starts_with("GIT_") || upper == "ELECTRON_RUN_AS_NODE"
}

impl Git for InstalledGit {
    fn run<'a>(&'a self, args: &'a [&'a str], directory: &'a Path) -> Reply<'a, Probe, Error> {
        Box::pin(async move {
            let mut command = Command::new("git");
            command
                .args(args)
                .current_dir(directory)
                .stdin(Stdio::null())
                .kill_on_drop(true);
            for (name, _) in std::env::vars_os() {
                if withheld(&name.to_string_lossy()) {
                    command.env_remove(name);
                }
            }
            command
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_ALLOW_PROTOCOL", "https:ssh");
            #[cfg(windows)]
            command.creation_flags(0x0800_0000);
            let output = tokio::time::timeout(TIME_LIMIT, command.output()).await;
            let Ok(Ok(output)) = output else {
                return Ok(Probe::default());
            };
            let code = output.status.code();
            Ok(match code {
                Some(0) if output.stdout.len() <= OUTPUT_LIMIT => Probe {
                    code,
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                },
                Some(0) => Probe::default(),
                _ => Probe {
                    code,
                    stdout: String::new(),
                },
            })
        })
    }
}
