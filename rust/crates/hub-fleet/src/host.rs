//! The process at the head of the session of each worker. The hub starts it instead of the program:
//! only somebody inside a group of processes can end the whole of it without the risk of reaching
//! another that took its number, and somebody has to do it when the hub is gone.

use std::ffi::OsString;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream as Socket;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::Duration;

use rustix::process::{Signal, kill_current_process_group, setsid};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::Instant;

use crate::launch::{END, KILL};

/// What the programs have to leave by themselves.
const GRACE: Duration = Duration::from_millis(400);
const PROGRAMS: [&str; 3] = ["claude", "codex", "kiro-cli"];

/// Runs the program of `arguments`, which are the number of the socket of the hub, its name and its
/// own arguments. It only returns when it could not begin.
pub fn run(arguments: impl IntoIterator<Item = OsString>) -> io::Result<()> {
    let mut arguments = arguments.into_iter();
    let refused = || io::Error::from(io::ErrorKind::InvalidInput);
    let socket = arguments.next().ok_or_else(refused)?;
    let socket = socket.to_str().and_then(|socket| socket.parse().ok());
    let socket = inherited(socket.filter(|socket| *socket > 2).ok_or_else(refused)?)?;
    let program = arguments.next().ok_or_else(refused)?;
    if !PROGRAMS.iter().any(|known| program == *known) {
        return Err(refused());
    }
    // The first of its own session and group. It fails for one that already heads a group.
    setsid()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(attend(socket, program, arguments.collect()))
}

/// The socket is closed for the program: it would hide that the hub is gone.
#[allow(unsafe_code)]
fn inherited(socket: RawFd) -> io::Result<Socket> {
    // SAFETY: the hub leaves this descriptor open for this process, which has just begun and has
    // not used it. Nothing else here owns it.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    rustix::io::fcntl_setfd(&socket, rustix::io::FdFlags::CLOEXEC)?;
    let socket = Socket::from(socket);
    socket.set_nonblocking(true)?;
    Ok(socket)
}

async fn attend(socket: Socket, program: OsString, arguments: Vec<OsString>) -> io::Result<()> {
    let (mut orders, mut answers) = UnixStream::from_std(socket)?.into_split();
    // Before the program begins, which does not inherit them.
    let mut terminated = signal(SignalKind::terminate())?;
    let mut interrupted = signal(SignalKind::interrupt())?;
    let mut child = Command::new(program).args(arguments).spawn();
    let mut answered = false;
    let mut listening = true;
    let mut limit: Option<Instant> = None;
    if child.is_err() {
        let _ = answers.write_all(b"127 -\n").await;
        answered = true;
        limit = end();
    }
    loop {
        let ended = async {
            match &mut child {
                Ok(child) => child.wait().await,
                Err(_) => std::future::pending().await,
            }
        };
        let late = async {
            match limit {
                Some(limit) => tokio::time::sleep_until(limit).await,
                None => std::future::pending().await,
            }
        };
        let mut order = [0_u8; 1];
        tokio::select! {
            read = orders.read(&mut order), if listening => match read {
                Ok(1..) if order[0] == KILL => kill(),
                Ok(1..) if order[0] == END => limit = limit.or_else(end),
                Ok(1..) => (),
                // The hub is gone.
                Ok(0) | Err(_) => {
                    listening = false;
                    limit = limit.or_else(end);
                }
            },
            _ = terminated.recv() => limit = limit.or_else(end),
            _ = interrupted.recv() => limit = limit.or_else(end),
            status = ended, if !answered => {
                answered = true;
                let _ = answers.write_all(told(status).as_bytes()).await;
                limit = limit.or_else(end);
            }
            () = late => kill(),
        }
    }
}

/// Asks the whole group to leave, and until when it has.
fn end() -> Option<Instant> {
    let _ = kill_current_process_group(Signal::TERM);
    Some(Instant::now() + GRACE)
}

/// Also this process.
fn kill() {
    let _ = kill_current_process_group(Signal::KILL);
}

/// Its code and its signal, `-` for the one that it does not have.
fn told(status: io::Result<ExitStatus>) -> String {
    let or_none = |number: Option<i32>| number.map_or("-".to_owned(), |number| number.to_string());
    let status = status.ok();
    format!(
        "{} {}\n",
        or_none(status.and_then(|status| status.code())),
        or_none(status.and_then(|status| status.signal())),
    )
}
