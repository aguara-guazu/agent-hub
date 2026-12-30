//! Starts a program so that it can be ended with everything it started, also when the hub dies.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};

use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};

#[cfg(unix)]
pub(crate) const END: u8 = b'T';
#[cfg(unix)]
pub(crate) const KILL: u8 = b'K';

pub type Environment = BTreeMap<OsString, OsString>;

/// How it ended: its code, or the signal that ended it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Leave: whoever stays is ended a moment later.
    Leave,
    End,
}

impl Order {
    pub fn signal(self) -> &'static str {
        match self {
            Self::Leave => "SIGTERM",
            Self::End => "SIGKILL",
        }
    }
}

type Asked = (Order, oneshot::Sender<bool>);

/// Reaches the whole tree of a program while it is there.
#[derive(Clone)]
pub struct Reins(mpsc::Sender<Asked>);

impl Reins {
    /// Whether the order was given.
    pub async fn order(&self, order: Order) -> bool {
        let (done, given) = oneshot::channel();
        self.0.send((order, done)).await.is_ok() && given.await.unwrap_or(false)
    }
}

pub struct Launched {
    pub id: Option<u32>,
    pub input: ChildStdin,
    pub output: ChildStdout,
    pub errors: ChildStderr,
    pub reins: Reins,
    pub exit: oneshot::Receiver<Exit>,
}

/// Some systems make a socket or a pipe first and close it for the other programs a moment later:
/// two workers that start at once would hold those of each other.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Starts the programs of the workers.
#[derive(Clone, Debug)]
pub struct Launcher {
    /// The command that calls `host::run` with what follows it.
    pub host: Vec<OsString>,
}

impl Launcher {
    /// It ends when nobody holds its `Reins`, as when the hub is gone.
    pub fn launch(
        &self,
        program: &str,
        arguments: &[String],
        folder: &Path,
        environment: &Environment,
    ) -> io::Result<Launched> {
        let alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut command, link) = self.command(program, arguments, environment)?;
        command
            .current_dir(folder)
            .env_clear()
            .envs(environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        drop(command);
        drop(alone);
        let streams = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(input), Some(output), Some(errors)) = streams else {
            return Err(io::Error::other("the program has no streams"));
        };
        let id = child.id();
        let hold = match link.hold(&child) {
            Ok(hold) => hold,
            Err(error) => {
                let _ = child.start_kill();
                return Err(error);
            }
        };
        let (orders, asked) = mpsc::channel(4);
        let (left, exit) = oneshot::channel();
        tokio::spawn(async move {
            let _ = left.send(hold.watch(child, asked).await);
        });
        Ok(Launched {
            id,
            input,
            output,
            errors,
            reins: Reins(orders),
            exit,
        })
    }
}

#[cfg(unix)]
mod system {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream as Socket;
    use std::os::unix::process::ExitStatusExt;

    use rustix::io::{FdFlags, fcntl_setfd};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    use super::*;

    /// The end of the hub of the socket with the host.
    pub(super) struct Link(Socket);

    pub(super) struct Hold(UnixStream);

    impl Launcher {
        #[allow(unsafe_code)]
        pub(super) fn command(
            &self,
            program: &str,
            arguments: &[String],
            _: &Environment,
        ) -> io::Result<(Command, Link)> {
            let (host, words) = self.host.split_first().ok_or(io::ErrorKind::NotFound)?;
            let (ours, theirs) = Socket::pair()?;
            let mut command = Command::new(host);
            command
                .args(words)
                .arg(theirs.as_raw_fd().to_string())
                .arg(program)
                .args(arguments);
            // Left open only there: any other program that starts meanwhile would keep it, and the
            // hub would not see the end of this one.
            let open = move || Ok(fcntl_setfd(&theirs, FdFlags::empty())?);
            // SAFETY: it runs in the new process before the program begins, where only what is safe
            // in a signal handler can be used. It is one system call, without memory or locks.
            unsafe { command.pre_exec(open) };
            Ok((command, Link(ours)))
        }
    }

    impl Link {
        pub(super) fn hold(self, _: &Child) -> io::Result<Hold> {
            self.0.set_nonblocking(true)?;
            Ok(Hold(UnixStream::from_std(self.0)?))
        }
    }

    impl Hold {
        pub(super) async fn watch(
            self,
            mut child: Child,
            mut asked: mpsc::Receiver<Asked>,
        ) -> Exit {
            let (mut answers, mut orders) = self.0.into_split();
            let mut told = Vec::new();
            let (mut listening, mut held) = (true, true);
            let mut piece = [0_u8; 32];
            let status = loop {
                tokio::select! {
                    read = answers.read(&mut piece), if listening => match read {
                        Ok(read @ 1..) => told.extend_from_slice(piece.get(..read).unwrap_or_default()),
                        _ => listening = false,
                    },
                    order = asked.recv(), if held => match order {
                        Some((order, done)) => {
                            let order = match order {
                                Order::Leave => END,
                                Order::End => KILL,
                            };
                            let _ = done.send(orders.write_all(&[order]).await.is_ok());
                        }
                        None => {
                            held = false;
                            let _ = orders.write_all(&[END]).await;
                        }
                    },
                    status = child.wait() => break status,
                }
            };
            // What it told is already there. The end of the socket may take longer.
            let rest = answers.reunite(orders).ok();
            if let Some(mut rest) = rest.and_then(|socket| socket.into_std().ok()) {
                while let Ok(read @ 1..) = rest.read(&mut piece) {
                    told.extend_from_slice(piece.get(..read).unwrap_or_default());
                }
            }
            // The host ends with a signal of its own: what it told is how the program ended.
            answered(&told).unwrap_or_else(|| {
                let status = status.ok();
                Exit {
                    code: status.and_then(|status| status.code()),
                    signal: status.and_then(|status| status.signal()).map(name),
                }
            })
        }
    }

    fn answered(told: &[u8]) -> Option<Exit> {
        let told = std::str::from_utf8(told).ok()?;
        let (code, signal) = told.strip_suffix('\n')?.split_once(' ')?;
        Some(Exit {
            code: code.parse().ok(),
            signal: signal.parse().ok().map(name),
        })
    }

    fn name(signal: i32) -> &'static str {
        use rustix::process::Signal;
        let known = [
            (Signal::HUP, "SIGHUP"),
            (Signal::INT, "SIGINT"),
            (Signal::QUIT, "SIGQUIT"),
            (Signal::ILL, "SIGILL"),
            (Signal::TRAP, "SIGTRAP"),
            (Signal::ABORT, "SIGABRT"),
            (Signal::BUS, "SIGBUS"),
            (Signal::FPE, "SIGFPE"),
            (Signal::KILL, "SIGKILL"),
            (Signal::USR1, "SIGUSR1"),
            (Signal::SEGV, "SIGSEGV"),
            (Signal::USR2, "SIGUSR2"),
            (Signal::PIPE, "SIGPIPE"),
            (Signal::ALARM, "SIGALRM"),
            (Signal::TERM, "SIGTERM"),
            (Signal::XCPU, "SIGXCPU"),
            (Signal::XFSZ, "SIGXFSZ"),
            (Signal::SYS, "SIGSYS"),
        ];
        let of = |(known, _): &&(Signal, &str)| known.as_raw() == signal;
        known.iter().find(of).map_or("SIGUNKNOWN", |(_, name)| name)
    }
}

#[cfg(windows)]
mod system {
    use super::*;
    use crate::job::Job;
    use crate::programs::executable;

    /// The program does not run until the job has it.
    const SUSPENDED: u32 = 0x4;
    const NO_WINDOW: u32 = 0x0800_0000;

    pub(super) struct Link(Job);

    pub(super) struct Hold(Job);

    impl Launcher {
        pub(super) fn command(
            &self,
            program: &str,
            arguments: &[String],
            environment: &Environment,
        ) -> io::Result<(Command, Link)> {
            let program = executable(program, environment).ok_or(io::ErrorKind::NotFound)?;
            let mut command = Command::new(program);
            command
                .args(arguments)
                .creation_flags(SUSPENDED | NO_WINDOW);
            Ok((command, Link(Job::new()?)))
        }
    }

    impl Link {
        /// A program that cannot join the job never begins.
        pub(super) fn hold(self, child: &Child) -> io::Result<Hold> {
            let (Some(process), Some(id)) = (child.raw_handle(), child.id()) else {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            };
            self.0.take(process, id)?;
            Ok(Hold(self.0))
        }
    }

    impl Hold {
        pub(super) async fn watch(
            self,
            mut child: Child,
            mut asked: mpsc::Receiver<Asked>,
        ) -> Exit {
            let (mut held, mut ended) = (true, None);
            let status = loop {
                tokio::select! {
                    order = asked.recv(), if held => {
                        held = order.is_some();
                        let done = self.0.end();
                        if let Some((order, answer)) = order {
                            if done {
                                ended.get_or_insert(order.signal());
                            }
                            let _ = answer.send(done);
                        }
                    }
                    status = child.wait() => break status,
                }
            };
            // Those that it started and are still there.
            self.0.end();
            Exit {
                code: status
                    .ok()
                    .and_then(|status| status.code())
                    .filter(|_| ended.is_none()),
                signal: ended,
            }
        }
    }
}
