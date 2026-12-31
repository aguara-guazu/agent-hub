//! Runs a verification command of a project in a sandbox. It executes project code, so only the
//! worktree and a fresh temporary directory are writable.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_fleet::launch::Environment;
use hub_fleet::programs;
use hub_js::path::is_absolute;
use tokio::process::Command;

use crate::cancel::Cancel;
use crate::error::{Error, Result};

const TIME_LIMIT: Duration = Duration::from_secs(180);
const OUTPUT_LIMIT: usize = 1_000_000;

fn failed(message: impl Into<String>) -> Error {
    ContractError::new(500, message.into()).into()
}

/// The path with its links resolved, spelled as Node does.
pub(super) fn real_path(path: &Path) -> std::io::Result<PathBuf> {
    let resolved = path.canonicalize()?;
    let plain = resolved.to_str().and_then(|text| {
        text.strip_prefix(r"\\?\")
            .filter(|rest| !rest.starts_with("UNC\\"))
    });
    Ok(plain.map(PathBuf::from).unwrap_or(resolved))
}

/// The environment of this process, with the folders where programs are installed: an app opened
/// from the desktop inherits a short `PATH`.
fn searched(home: &Path) -> Environment {
    let mut environment: Environment = std::env::vars_os().collect();
    let own = environment
        .get(OsStr::new("PATH"))
        .cloned()
        .unwrap_or_default();
    let mut folders: Vec<PathBuf> = std::env::split_paths(&own)
        .filter(|folder| is_absolute(folder))
        .collect();
    folders.push(home.join(".local").join("bin"));
    if !cfg!(windows) {
        folders.extend(["/usr/local/bin", "/opt/homebrew/bin"].map(PathBuf::from));
    }
    if let Ok(path) = std::env::join_paths(folders) {
        environment.insert("PATH".into(), path);
    }
    environment
}

fn binary(name: &str, environment: &Environment) -> Result<PathBuf> {
    let found = programs::executable(name, environment).filter(|path| is_absolute(path));
    let resolved = found.and_then(|path| real_path(&path).ok());
    resolved.ok_or_else(|| {
        failed(format!(
            "No se encontró el ejecutable de verificación {name}"
        ))
    })
}

/// The command line as `execFile` writes it in its errors.
fn spoken(command: &Command) -> String {
    let command = command.as_std();
    let words = std::iter::once(command.get_program()).chain(command.get_args());
    let words: Vec<_> = words.map(OsStr::to_string_lossy).collect();
    words.join(" ")
}

/// Runs a program to its end and fails as `execFile` does.
pub(super) async fn completed(
    mut command: Command,
    limit: Duration,
    output_limit: usize,
    cancel: &Cancel,
) -> Result<Vec<u8>> {
    let spoken = spoken(&command);
    command.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let done = cancel
        .or(tokio::time::timeout(limit, command.output()))
        .await
        .ok_or_else(|| failed("The operation was aborted"))?;
    let output = match done {
        Ok(output) => output?,
        Err(_) => return Err(failed(format!("Command failed: {spoken}\n"))),
    };
    if output.stdout.len() > output_limit || output.stderr.len() > output_limit {
        return Err(failed("stdout maxBuffer length exceeded"));
    }
    if !output.status.success() {
        let told = String::from_utf8_lossy(&output.stderr);
        return Err(failed(format!("Command failed: {spoken}\n{told}")));
    }
    Ok(output.stdout)
}

fn folder(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// The directory of the installed Node, which verification commands usually need.
fn node_folder(environment: &Environment) -> Option<PathBuf> {
    let node = binary("node", environment).ok()?;
    Some(folder(&node).to_owned())
}

fn search_path(executable: &Path, node: Option<&Path>) -> OsString {
    let mut folders: Vec<&OsStr> = vec![folder(executable).as_os_str()];
    folders.extend(node.map(Path::as_os_str));
    let system = ["/usr/local/bin", "/opt/homebrew/bin", "/usr/bin", "/bin"];
    folders.extend(system.map(OsStr::new));
    folders.join(OsStr::new(if cfg!(windows) { ";" } else { ":" }))
}

#[cfg(target_os = "macos")]
fn sandboxed(
    executable: &Path,
    args: &[String],
    node: Option<&Path>,
    directory: &Path,
    temp: &Path,
    _: &Environment,
) -> Result<Command> {
    let paths = |entries: &[&Path]| {
        entries
            .iter()
            .map(|path| format!("(subpath {})", serde_json::json!(path.to_string_lossy())))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let system = [
        "/System",
        "/usr",
        "/bin",
        "/sbin",
        "/Library",
        "/opt/homebrew",
        "/private/etc",
        "/dev",
    ];
    let mut read: Vec<&Path> = system.iter().map(Path::new).collect();
    read.extend(node);
    read.extend([folder(executable), directory, temp]);
    let policy = format!(
        "(version 1) (deny default) (import \"system.sb\") (deny network*) (allow process*) (allow sysctl-read) (allow file-read-metadata) (allow file-read* {}) (allow file-write* {} (literal \"/dev/null\"))",
        paths(&read),
        paths(&[directory, temp])
    );
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command.arg("-p").arg(policy).arg(executable).args(args);
    Ok(command)
}

#[cfg(target_os = "linux")]
fn sandboxed(
    executable: &Path,
    args: &[String],
    node: Option<&Path>,
    directory: &Path,
    temp: &Path,
    environment: &Environment,
) -> Result<Command> {
    let system = ["/usr", "/bin", "/sbin", "/lib", "/lib64"];
    let mut roots: Vec<&Path> = system.iter().map(Path::new).collect();
    roots.extend(node);
    roots.push(folder(executable));
    let mut command = Command::new(binary("bwrap", environment)?);
    command.args(["--die-with-parent", "--unshare-all"]);
    let mut bound: Vec<&Path> = Vec::new();
    for root in roots {
        if !bound.contains(&root) && root.exists() {
            command.arg("--ro-bind").arg(root).arg(root);
            bound.push(root);
        }
    }
    command.args(["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"]);
    command.arg("--bind").arg(directory).arg(directory);
    command.arg("--bind").arg(temp).arg(temp);
    command.arg("--chdir").arg(directory).arg("--");
    command.arg(executable).args(args);
    Ok(command)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sandboxed(_: &Path, _: &[String], _: Option<&Path>, _: &Path, _: &Path) -> Result<Command> {
    Err(ContractError::new(
        409,
        "Las verificaciones personalizadas requieren un entorno de ejecución aislado",
    )
    .into())
}

/// `home` is the home of the person, where some programs are installed.
pub async fn verify_worktree(
    argv: &[String],
    directory: &Path,
    home: &Path,
    cancel: &Cancel,
) -> Result<()> {
    let (name, args) = argv.split_first().ok_or_else(ContractError::internal)?;
    let environment = searched(home);
    let executable = binary(name, &environment)?;
    // Six characters, as `mkdtemp` adds: the policy that names it can end up in a task summary.
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let suffix = suffix.get(..6).ok_or_else(ContractError::internal)?;
    let temp = std::env::temp_dir().join(format!("hub-verify-{suffix}"));
    std::fs::create_dir(&temp)?;
    let ran = async {
        let temp = real_path(&temp)?;
        let node = node_folder(&environment);
        let mut command = sandboxed(
            &executable,
            args,
            node.as_deref(),
            directory,
            &temp,
            &environment,
        )?;
        command
            .current_dir(directory)
            .env_clear()
            .env("PATH", search_path(&executable, node.as_deref()))
            .env("HOME", &temp)
            .env("TMPDIR", &temp)
            .env("CI", "1");
        let ran = completed(command, TIME_LIMIT, OUTPUT_LIMIT, cancel).await;
        // Said first: a task keeps only the start of its error.
        match ran {
            Err(error) if node.is_none() => Err(failed(format!(
                "No se encontró Node en este equipo. {error}"
            ))),
            ran => ran,
        }
    }
    .await;
    // The verification decides the outcome; a leftover directory does not.
    let _ = std::fs::remove_dir_all(&temp);
    ran.map(drop)
}
