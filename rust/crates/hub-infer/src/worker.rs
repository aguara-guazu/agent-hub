//! The process that runs one model. It leaves when its input closes, so it never outlives the hub.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

use crate::wire::{Ask, Role, Told, receive, send};

/// What the program needs of the environment. The hub keeps secrets in its own.
const ENVIRONMENT: [&str; 8] = [
    "SystemRoot",
    "SystemDrive",
    "windir",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "LC_ALL",
];
const LEAVES: Duration = Duration::from_secs(2);

/// Where the program of the models and the libraries it loads are.
#[derive(Clone, Debug)]
pub struct Program {
    pub executable: PathBuf,
    pub libraries: PathBuf,
}

/// Why there is no answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Broken {
    /// As the program told it.
    Refused(String),
    /// It left, with the code when it had one.
    Left(Option<i32>),
    Unstarted(String),
}

pub struct Worker {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Worker {
    /// Starts the process and waits until its model works.
    pub async fn start(program: &Program, role: Role, model: &Path) -> Result<Self, Broken> {
        let arguments: [OsString; 3] = [
            role.name().into(),
            program.libraries.clone().into(),
            model.into(),
        ];
        let mut command = Command::new(&program.executable);
        command
            .args(arguments)
            .env_clear()
            .envs(
                ENVIRONMENT
                    .into_iter()
                    .filter_map(|name| Some((name, std::env::var_os(name)?))),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let unstarted = |error: io::Error| Broken::Unstarted(error.to_string());
        let mut child = command.spawn().map_err(unstarted)?;
        let piped = || unstarted(io::ErrorKind::BrokenPipe.into());
        let input = child.stdin.take().ok_or_else(piped)?;
        let output = BufReader::new(child.stdout.take().ok_or_else(piped)?);
        let mut worker = Self {
            child,
            input,
            output,
        };
        match worker.hear().await? {
            (Told::Ready, _) => Ok(worker),
            _ => Err(worker.left().await),
        }
    }

    pub async fn ask(
        &mut self,
        ask: &Ask,
        blobs: &[&[u8]],
    ) -> Result<(Told, Vec<Vec<u8>>), Broken> {
        if send(&mut self.input, ask, blobs).await.is_err() {
            return Err(self.left().await);
        }
        self.hear().await
    }

    async fn hear(&mut self) -> Result<(Told, Vec<Vec<u8>>), Broken> {
        match receive(&mut self.output).await {
            Ok((Told::Refused(why), _)) => Err(Broken::Refused(why)),
            Ok(told) => Ok(told),
            Err(_) => Err(self.left().await),
        }
    }

    async fn left(&mut self) -> Broken {
        let status = timeout(LEAVES, self.child.wait()).await;
        Broken::Left(status.ok().and_then(Result::ok).and_then(|it| it.code()))
    }

    /// The same one, unless the system ended it while nobody asked anything.
    pub fn alive(mut self) -> Option<Self> {
        matches!(self.child.try_wait(), Ok(None)).then_some(self)
    }

    /// Nothing of the process is worth waiting for: it writes no file.
    pub async fn end(mut self) {
        let _ = self.child.start_kill();
        let _ = timeout(LEAVES, self.child.wait()).await;
    }
}
