//! Runs a verification command of a project in a sandbox. It executes project code, so only the
//! worktree and a fresh temporary directory are writable. Not its `.git`: git runs in the worktree
//! afterwards, outside, and the configuration of a repository names programs to run.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_fleet::launch::Environment;
use hub_fleet::programs;
use hub_js::path::is_absolute;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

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
pub(super) fn searched(home: &Path) -> Environment {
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

/// What a program has to clean up after itself before it is killed.
#[cfg(unix)]
const GRACE: Duration = Duration::from_secs(2);

/// Asks the program to leave, so that git removes its locks, and kills it when it does not.
async fn stop(child: &mut Child) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process};
        let id = child.id().and_then(|id| i32::try_from(id).ok());
        if let Some(id) = id.and_then(Pid::from_raw) {
            // An error means it already left.
            let _ = kill_process(id, Signal::TERM);
            if tokio::time::timeout(GRACE, child.wait()).await.is_ok() {
                return;
            }
        }
    }
    let _ = child.kill().await;
}

/// Reads `from` into `kept`, and fails once it passes `limit`.
async fn collect(
    from: Option<impl AsyncRead + Unpin>,
    kept: &mut Vec<u8>,
    limit: usize,
    stream: &str,
) -> Result<()> {
    let Some(mut from) = from else { return Ok(()) };
    let mut piece = vec![0; 8192];
    loop {
        let read = from.read(&mut piece).await?;
        if read == 0 {
            return Ok(());
        }
        kept.extend_from_slice(piece.get(..read).unwrap_or_default());
        if kept.len() > limit {
            return Err(failed(format!("{stream} maxBuffer length exceeded")));
        }
    }
}

/// Runs a program to its end and fails as `execFile` does.
pub(super) async fn completed(
    mut command: Command,
    limit: Duration,
    output_limit: usize,
    cancel: &Cancel,
) -> Result<Vec<u8>> {
    let spoken = spoken(&command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn()?;
    let (output, errors) = (child.stdout.take(), child.stderr.take());
    let (mut written, mut told) = (Vec::new(), Vec::new());
    let ran = async {
        let (status, (), ()) = tokio::try_join!(
            async { child.wait().await.map_err(Error::from) },
            collect(output, &mut written, output_limit, "stdout"),
            collect(errors, &mut told, output_limit, "stderr"),
        )?;
        Ok::<_, Error>(status)
    };
    let done = cancel.or(tokio::time::timeout(limit, ran)).await;
    let status = match done {
        Some(Ok(Ok(status))) => status,
        Some(Ok(Err(error))) => {
            stop(&mut child).await;
            return Err(error);
        }
        Some(Err(_)) => {
            stop(&mut child).await;
            let told = String::from_utf8_lossy(&told);
            return Err(failed(format!("Command failed: {spoken}\n{told}")));
        }
        None => {
            stop(&mut child).await;
            return Err(failed("The operation was aborted"));
        }
    };
    if !status.success() {
        let told = String::from_utf8_lossy(&told);
        return Err(failed(format!("Command failed: {spoken}\n{told}")));
    }
    Ok(written)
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

/// The worktree where the command runs. Git runs in it afterwards, outside the sandbox, also by hand
/// of the person, and the configuration of a repository names programs to run: neither its own
/// repository nor its submodules, which could bring one, are for the command to write.
pub struct Tree<'a> {
    pub directory: &'a Path,
    /// From the directory.
    pub submodules: &'a [String],
}

#[cfg(unix)]
impl Tree<'_> {
    /// What the command only reads, and the folders that hold it, the outermost first. Moved away,
    /// another folder could take the place of one of these.
    fn kept(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut kept = vec![self.directory.join(".git")];
        let mut above = Vec::new();
        for submodule in self.submodules {
            let submodule = self.directory.join(submodule);
            let folders = submodule.ancestors().skip(1);
            above.extend(
                folders
                    .take_while(|folder| *folder != self.directory)
                    .map(Path::to_owned),
            );
            kept.push(submodule);
        }
        above.sort();
        above.dedup();
        (kept, above)
    }
}

#[cfg(target_os = "macos")]
fn sandboxed(
    executable: &Path,
    args: &[String],
    node: Option<&Path>,
    tree: &Tree<'_>,
    temp: &Path,
    _: &Environment,
) -> Result<Command> {
    let directory = tree.directory;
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
    let (kept, above) = tree.kept();
    let kept: Vec<&Path> = kept.iter().map(PathBuf::as_path).collect();
    let still: String = std::iter::once(directory)
        .chain(above.iter().map(PathBuf::as_path))
        .map(|path| format!("(literal {})", serde_json::json!(path.to_string_lossy())))
        .collect();
    // The last rule that names a path decides.
    let policy = format!(
        "(version 1) (deny default) (import \"system.sb\") (deny network*) (allow process*) (allow sysctl-read) (allow file-read-metadata) (allow file-read* {}) (allow file-write* {} (literal \"/dev/null\")) (deny file-write* {still} {})",
        paths(&read),
        paths(&[directory, temp]),
        paths(&kept)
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
    tree: &Tree<'_>,
    temp: &Path,
    environment: &Environment,
) -> Result<Command> {
    let directory = tree.directory;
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
    let (kept, above) = tree.kept();
    // What is mounted cannot be moved.
    let above = above.iter().map(|folder| ("--bind", folder));
    let kept = kept.iter().map(|path| ("--ro-bind", path));
    for (how, path) in above.chain(kept).filter(|(_, path)| path.exists()) {
        command.arg(how).arg(path).arg(path);
    }
    command.arg("--bind").arg(temp).arg(temp);
    command.arg("--chdir").arg(directory).arg("--");
    command.arg(executable).args(args);
    Ok(command)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sandboxed(
    _: &Path,
    _: &[String],
    _: Option<&Path>,
    _: &Tree<'_>,
    _: &Path,
    _: &Environment,
) -> Result<Command> {
    Err(ContractError::new(
        409,
        "Las verificaciones personalizadas requieren un entorno de ejecución aislado",
    )
    .into())
}

/// `home` is the home of the person, where some programs are installed.
pub async fn verify_worktree(
    argv: &[String],
    tree: &Tree<'_>,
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
    // It is the home of the command: only its owner reads it.
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&temp)?;
    let ran = async {
        let temp = real_path(&temp)?;
        let node = node_folder(&environment);
        let mut command = sandboxed(
            &executable,
            args,
            node.as_deref(),
            tree,
            &temp,
            &environment,
        )?;
        command
            .current_dir(tree.directory)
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

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    fn shell(script: &str, folder: &Path) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).current_dir(folder);
        command
    }

    fn scratch() -> PathBuf {
        let folder = std::env::temp_dir().join(format!("hub-stop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[tokio::test]
    async fn output_without_end_stops_at_the_limit() {
        let folder = scratch();
        for (script, stream) in [("yes", "stdout"), ("yes >&2", "stderr")] {
            let cancel = Cancel::never();
            let ran = completed(
                shell(script, &folder),
                Duration::from_secs(30),
                1000,
                &cancel,
            );
            let ran = tokio::time::timeout(Duration::from_secs(10), ran).await;
            let error = ran.unwrap().unwrap_err().to_string();
            assert_eq!(error, format!("{stream} maxBuffer length exceeded"));
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn the_command_does_not_reach_the_repository() {
        let folder = real_path(&scratch()).unwrap();
        let (home, cancel) = (std::env::home_dir().unwrap(), Cancel::never());
        let attempts = [
            "echo other > .git",
            "echo other > new; mv -f new .git",
            "mv .git old; echo other > .git",
            "ln .git \"$HOME/link\" && echo other > \"$HOME/link\"",
            "mkdir \"$HOME/w\"; echo other > \"$HOME/w/.git\"; mv \"$W\" \"$HOME/old\" && mv \"$HOME/w\" \"$W\"",
            "echo other > libs/sub/.git",
            "echo other > LIBS/SUB/.git",
            "mkdir new; echo other > new/.git; rmdir libs/sub; mv new libs/sub",
            "mkdir -p new/sub; echo other > new/sub/.git; mv libs old; mv new libs",
        ];
        let submodules = ["libs/sub".to_owned()];
        for (at, attempt) in attempts.iter().enumerate() {
            let work = folder.join(at.to_string());
            std::fs::create_dir_all(work.join("libs/sub")).unwrap();
            std::fs::write(work.join(".git"), "gitdir: own").unwrap();
            let script = format!("W='{}'\n{attempt}\necho told > \"$W/told\"", work.display());
            let argv = ["sh".to_owned(), "-c".to_owned(), script];
            let tree = Tree {
                directory: &work,
                submodules: &submodules,
            };
            verify_worktree(&argv, &tree, &home, &cancel).await.unwrap();
            let read = |name: &str| std::fs::read_to_string(work.join(name)).unwrap();
            assert_eq!(
                (read(".git"), read("told")),
                ("gitdir: own".into(), "told\n".into()),
                "{attempt}"
            );
            assert!(!work.join("libs/sub/.git").exists(), "{attempt}");
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_git_leaves_no_lock() {
        let folder = scratch();
        let prepare = "git init -q && git config filter.slow.clean 'sleep 3; cat' \
            && echo '* filter=slow' > .git/info/attributes && echo uno > a";
        let cancel = Cancel::never();
        let limit = Duration::from_secs(30);
        completed(shell(prepare, &folder), limit, 1000, &cancel)
            .await
            .unwrap();
        let (handle, cancel) = Cancel::pair();
        let mut add = Command::new("git");
        add.args(["add", "a"]).current_dir(&folder);
        let lock = folder.join(".git/index.lock");
        let seen = lock.clone();
        let interrupt = async move {
            while !seen.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            handle.cancel();
        };
        let (ran, ()) = tokio::join!(completed(add, limit, 1000, &cancel), interrupt);
        assert_eq!(ran.unwrap_err().to_string(), "The operation was aborted");
        assert!(!lock.exists());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
