//! The programs that the hub asks about a workspace or about themselves. Each one ends soon or is
//! ended, and none gets the variables of the hub.

use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_fleet::launch::Environment;
use hub_fleet::programs::{environment, executable};
use tokio::process::Command;
use tokio::time::timeout;

pub(super) const LIMIT: Duration = Duration::from_secs(15);
const TO_LEAVE: Duration = Duration::from_secs(2);
const LONGEST: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Commands {
    pub(super) environment: Environment,
}

#[derive(Debug, Default)]
pub(super) struct Answer {
    pub code: Option<i32>,
    pub output: String,
    pub errors: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mute {
    /// It is not here, or it could not be started.
    Absent,
    /// It did not end in time.
    Late,
}

fn is(name: &OsStr, expected: &str) -> bool {
    match cfg!(windows) {
        true => name.eq_ignore_ascii_case(expected),
        false => name == expected,
    }
}

impl Commands {
    /// What the hub itself has, with the folders where the programs of the agents are installed.
    pub fn new(source: impl IntoIterator<Item = (OsString, OsString)>, home: &Path) -> Self {
        let mut environment = environment(source);
        let of_git = |name: &OsStr| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            name.starts_with("GIT_")
        };
        environment.retain(|name, _| !of_git(name));
        let named = environment.keys().find(|name| is(name, "PATH")).cloned();
        let named = named.unwrap_or_else(|| "PATH".into());
        let own = environment.get(&named).cloned().unwrap_or_default();
        let mut folders: Vec<PathBuf> = env::split_paths(&own)
            .filter(|folder| !folder.as_os_str().is_empty())
            .collect();
        folders.push(home.join(".local").join("bin"));
        if !cfg!(windows) {
            folders.extend(["/usr/local/bin", "/opt/homebrew/bin"].map(PathBuf::from));
        }
        if let Ok(path) = env::join_paths(folders) {
            environment.insert(named, path);
        }
        Self { environment }
    }

    pub(super) async fn run(
        &self,
        program: &str,
        arguments: &[&OsStr],
        limit: Duration,
    ) -> Result<Answer, Mute> {
        let path = executable(program, &self.environment).ok_or(Mute::Absent)?;
        let mut command = Command::new(path);
        command
            .args(arguments)
            .env_clear()
            .envs(&self.environment)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let child = command.spawn().map_err(|_| Mute::Absent)?;
        let id = child.id();
        let ended = child.wait_with_output();
        tokio::pin!(ended);
        let ended = match timeout(limit, &mut ended).await {
            Ok(ended) => ended.map_err(|_| Mute::Absent)?,
            Err(_) => {
                // Git takes away what it left halfway when it is asked to leave.
                ask_to_leave(id);
                let _ = timeout(TO_LEAVE, ended).await;
                return Err(Mute::Late);
            }
        };
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        Ok(Answer {
            code: ended.status.code(),
            output: text(&ended.stdout),
            errors: text(&ended.stderr),
        })
    }

    /// What it answers, when it ends well.
    pub(super) async fn ask(
        &self,
        program: &str,
        arguments: &[&str],
    ) -> Result<String, ContractError> {
        self.ask_within(program, arguments, LIMIT).await
    }

    pub(super) async fn ask_within(
        &self,
        program: &str,
        arguments: &[&str],
        limit: Duration,
    ) -> Result<String, ContractError> {
        let arguments: Vec<&OsStr> = arguments.iter().map(OsStr::new).collect();
        let told = self.run(program, &arguments, limit).await.ok();
        let told = told.filter(|told| told.code == Some(0) && told.output.len() <= LONGEST);
        let told = told.ok_or_else(|| {
            ContractError::new(
                503,
                "No se pudo verificar la operación local del Hub. No se reintentó ni se eliminaron \
                 recursos.",
            )
        })?;
        Ok(told.output.trim().to_owned())
    }
}

#[cfg(unix)]
fn ask_to_leave(id: Option<u32>) {
    use rustix::process::{Pid, Signal, kill_process};
    let id = id.and_then(|id| i32::try_from(id).ok());
    // Nobody waited for it yet: the number is still its own.
    if let Some(id) = id.and_then(Pid::from_raw) {
        let _ = kill_process(id, Signal::TERM);
    }
}

#[cfg(windows)]
fn ask_to_leave(_: Option<u32>) {}
