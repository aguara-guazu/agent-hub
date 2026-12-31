//! The head of one run of a command line program: the hub starts it instead of the program, and the
//! program ends with everything it started when the pipe of the hub closes.
//!
//! Each line it reads is `{"stdin": text, "end": bool}`, which goes to the program. Its output is
//! the one of the program, and so is its exit code.

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hub_fleet::programs::executable;
use hub_gateway::platform::{child_env, codex_native_launch};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

/// The variable a turn of an assistant passes on to its program.
const RESIDENT_TURN: &str = "AGENTHUB_RESIDENT_TURN";
/// What the programs have to leave before they are killed.
const GRACE: Duration = Duration::from_secs(1);

/// The command that runs `program`: its native binary when there is one, or Node for a script.
fn command(program: &OsString, arguments: &[OsString]) -> Option<Command> {
    let resident = std::env::var(RESIDENT_TURN).ok().filter(|turn| turn == "1");
    let mut overrides = vec![(RESIDENT_TURN.to_owned(), resident)];
    let current: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let path = Path::new(program);
    let native = codex_native_launch(path, &current, arch, cfg!(windows));
    let script = native.is_none()
        && path
            .extension()
            .is_some_and(|kind| kind == "js" || kind == "mjs" || kind == "cjs");
    let mut command = match &native {
        Some(launch) => Command::new(&launch.command),
        None if script => {
            let environment = std::env::vars_os().collect();
            let mut node = Command::new(executable("node", &environment)?);
            node.arg(program);
            node
        }
        None => Command::new(program),
    };
    if let Some(launch) = native {
        let added = launch.env.into_iter();
        overrides.extend(added.map(|(name, value)| (name, Some(value))));
    }
    command
        .args(arguments)
        .env_clear()
        .envs(child_env(overrides))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000 | hub_fleet::job::SUSPENDED);
    Some(command)
}

/// The program and all that it starts, also once it is gone.
#[cfg(unix)]
struct Tree(rustix::process::Pid);

#[cfg(unix)]
impl Tree {
    fn of(program: &Child) -> Option<Self> {
        let group = i32::try_from(program.id()?).ok()?;
        rustix::process::Pid::from_raw(group).map(Self)
    }

    fn end(&self, kill: bool) {
        use rustix::process::{Signal, kill_process_group};
        let signal = if kill { Signal::KILL } else { Signal::TERM };
        // An error means nobody is left in the group.
        let _ = kill_process_group(self.0, signal);
    }
}

/// `taskkill` only finds what hangs from a program that is still there, and takes its time.
#[cfg(windows)]
struct Tree(hub_fleet::job::Job);

#[cfg(windows)]
impl Tree {
    fn of(program: &Child) -> Option<Self> {
        let job = hub_fleet::job::Job::new().ok()?;
        job.take(program).ok()?;
        Some(Self(job))
    }

    /// Windows has no way to ask them to leave.
    fn end(&self, _: bool) {
        self.0.end();
    }
}

/// Resolves when this process is asked to leave.
#[cfg(unix)]
async fn signalled() {
    use tokio::signal::unix::{SignalKind, signal};
    let kinds = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    );
    let (Ok(mut terminated), Ok(mut interrupted)) = kinds else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = terminated.recv() => {}
        _ = interrupted.recv() => {}
    }
}

#[cfg(windows)]
async fn signalled() {
    std::future::pending().await
}

/// Passes what the hub writes to the program. It returns once the pipe of the hub closes or says
/// something else.
async fn listen(to: mpsc::UnboundedSender<(String, bool)>) {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        let Some(text) = message["stdin"].as_str() else {
            return;
        };
        let _ = to.send((text.to_owned(), message["end"] == true));
    }
}

async fn feed(mut input: ChildStdin, mut from: mpsc::UnboundedReceiver<(String, bool)>) {
    while let Some((text, last)) = from.recv().await {
        // A program that stopped reading says why in what it writes.
        let written = input.write_all(text.as_bytes()).await;
        if written.is_err() || input.flush().await.is_err() || last {
            break;
        }
    }
}

/// Whether all of `from` reached `to`.
async fn forward(
    mut from: impl AsyncRead + Unpin,
    mut to: impl tokio::io::AsyncWrite + Unpin,
) -> bool {
    tokio::io::copy(&mut from, &mut to).await.is_ok() && to.flush().await.is_ok()
}

async fn attend(mut child: Child) -> Option<i32> {
    let Some(tree) = Tree::of(&child) else {
        let _ = child.start_kill();
        return None;
    };
    let (input, output, errors) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (written, asked) = mpsc::unbounded_channel();
    tokio::spawn(feed(input?, asked));
    let mut output = tokio::spawn(forward(output?, tokio::io::stdout()));
    let mut errors = tokio::spawn(forward(errors?, tokio::io::stderr()));
    let mut hub = tokio::spawn(listen(written));
    let mut asked_to_leave = std::pin::pin!(signalled());
    let mut stopping = false;
    let mut late = std::pin::pin!(tokio::time::sleep(Duration::MAX));
    let (mut outputs, mut error_lines) = (true, true);
    let status = loop {
        let stop = tokio::select! {
            status = child.wait() => break status,
            _ = &mut hub, if !stopping => true,
            () = &mut asked_to_leave, if !stopping => true,
            sent = &mut output, if outputs => {
                outputs = false;
                !stopping && !matches!(sent, Ok(true))
            }
            sent = &mut errors, if error_lines => {
                error_lines = false;
                !stopping && !matches!(sent, Ok(true))
            }
            () = &mut late, if stopping => {
                tree.end(true);
                let _ = child.start_kill();
                late.as_mut().reset(tokio::time::Instant::now() + GRACE);
                false
            }
        };
        if stop {
            stopping = true;
            tree.end(false);
            late.as_mut().reset(tokio::time::Instant::now() + GRACE);
        }
    };
    // They outlive the program.
    tree.end(true);
    if outputs {
        let _ = output.await;
    }
    if error_lines {
        let _ = errors.await;
    }
    status.ok()?.code()
}

/// Runs the program of `arguments` with the rest of them; returns the exit code of this process.
pub fn run(arguments: impl IntoIterator<Item = OsString>) -> u8 {
    let mut arguments = arguments.into_iter();
    let Some(program) = arguments.next() else {
        return 1;
    };
    let rest: Vec<OsString> = arguments.collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let Ok(runtime) = runtime else {
        return 1;
    };
    let code = runtime.block_on(async {
        let child = command(&program, &rest)?.spawn().ok()?;
        // Windows locks the current folder of a process: the one of the run stays removable.
        #[cfg(windows)]
        let _ = std::env::set_current_dir(std::env::temp_dir());
        attend(child).await
    });
    // The read of the pipe of the hub cannot be interrupted.
    runtime.shutdown_background();
    code.and_then(|code| u8::try_from(code).ok()).unwrap_or(1)
}
