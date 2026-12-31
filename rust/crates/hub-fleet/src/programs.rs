//! The programs of the agents: where each one is, what it inherits and which version it is.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use hub_js::path::is_absolute;
use regress::Regex;
use tokio::process::Command;

use crate::launch::Environment;

const VERSION_LIMIT: Duration = Duration::from_secs(5);

static VERSION: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?\b").ok());
static FAILURES: LazyLock<[(&str, Option<Regex>); 4]> = LazyLock::new(|| {
    let any_case = |pattern: &str| Regex::with_flags(pattern, "i").ok();
    [
        (
            "auth",
            any_case(
                r"\b(auth(?:entication|orization)?|login|log in|sign in|credential|unauthorized|token expired)\b",
            ),
        ),
        (
            "network",
            any_case("enotfound|econnrefused|econnreset|etimedout|network|dns"),
        ),
        (
            "permission",
            any_case("eacces|eperm|permission denied|operation not permitted"),
        ),
        (
            "crash",
            any_case("out of memory|sigsegv|sigtrap|segmentation fault|fatal error|abort"),
        ),
    ]
});

/// What a worker inherits: nothing of the hub, of Orca or of the session that opened the hub.
pub fn environment(source: impl IntoIterator<Item = (OsString, OsString)>) -> Environment {
    let foreign = |name: &OsStr| {
        let name = name.to_string_lossy().to_ascii_uppercase();
        let whole = [
            "ELECTRON_RUN_AS_NODE",
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CODEX_THREAD_ID",
        ];
        name.starts_with("AGENTHUB_") || name.starts_with("ORCA_") || whole.contains(&name.as_str())
    };
    let own = source.into_iter().filter(|(name, _)| !foreign(name));
    own.collect()
}

fn variable<'a>(environment: &'a Environment, name: &str) -> Option<&'a OsStr> {
    let exact = environment.get(OsStr::new(name));
    let same = || {
        let mut all = environment.iter().filter(|_| cfg!(windows));
        all.find(|(known, _)| known.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    };
    exact.or_else(same).map(OsString::as_os_str)
}

#[cfg(unix)]
fn runs(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let mode = path
        .metadata()
        .map(|file| (file.is_file(), file.permissions().mode()));
    mode.is_ok_and(|(file, mode)| file && mode & 0o111 != 0)
}

#[cfg(windows)]
fn runs(path: &Path) -> bool {
    path.is_file()
}

/// The file that runs as `command`, as the system finds it.
pub fn executable(command: &str, environment: &Environment) -> Option<PathBuf> {
    let endings: Vec<String> = if cfg!(windows) {
        let endings = variable(environment, "PATHEXT").filter(|endings| !endings.is_empty());
        let endings = endings.unwrap_or(OsStr::new(".COM;.EXE;.BAT;.CMD"));
        let endings = endings.to_string_lossy().into_owned();
        let lower = command.to_ascii_lowercase();
        let endings: Vec<String> = endings
            .split(';')
            .filter(|ending| !ending.is_empty())
            .map(str::to_owned)
            .collect();
        match endings
            .iter()
            .any(|ending| lower.ends_with(&ending.to_ascii_lowercase()))
        {
            true => vec![String::new()],
            false => endings,
        }
    } else {
        vec![String::new()]
    };
    let in_folder = |folder: &Path| {
        let mut names = endings.iter().map(|ending| format!("{command}{ending}"));
        names.find_map(|name| Some(folder.join(name)).filter(|path| runs(path)))
    };
    if is_absolute(command) {
        return in_folder(Path::new(""));
    }
    let folders = variable(environment, "PATH").unwrap_or_default();
    std::env::split_paths(folders)
        .filter(|folder| !folder.as_os_str().is_empty())
        .find_map(|folder| in_folder(&folder))
}

/// The version in what a program writes about itself.
pub fn version_in(text: &str) -> Option<String> {
    let found = VERSION.as_ref()?.find(text)?;
    text.get(found.range()).map(str::to_owned)
}

/// Its version, if it says it soon.
pub async fn version(program: &Path, environment: &Environment) -> Option<String> {
    let mut command = Command::new(program);
    command
        .arg("--version")
        .env_clear()
        .envs(environment)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let told = tokio::time::timeout(VERSION_LIMIT, command.output()).await;
    let told = told.ok()?.ok().filter(|told| told.status.success())?;
    version_in(&String::from_utf8_lossy(&told.stdout))
}

/// Of what a program writes when it fails only its kind is kept: it can have a credential.
pub(crate) fn kind_of_failure(text: &str) -> Option<&'static str> {
    let mut kinds = FAILURES.iter();
    let is = |pattern: &Option<Regex>| pattern.as_ref().is_some_and(|it| it.find(text).is_some());
    kinds
        .find(|(_, pattern)| is(pattern))
        .map(|(kind, _)| *kind)
}
