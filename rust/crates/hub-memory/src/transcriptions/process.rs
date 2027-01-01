//! Running a program of the decoder.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hub_contracts::ContractError;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};
use tokio::process::Command;

use crate::cancel::Cancel;
use crate::module::JobFailure;

const PATIENCE: Duration = Duration::from_secs(10 * 60);
const MOST_OUTPUT: usize = 2_000_000;
/// Longer than any line the programs log; what a file holds in its tags can be of any length.
const MOST_LINE: usize = 16 * 1024;

pub struct Output {
    pub stdout: String,
    pub stderr: String,
}

fn unreadable() -> JobFailure {
    let message = "No se pudo decodificar el archivo local; revisá su formato y duración";
    ContractError::new(422, message).into()
}

fn prepared(program: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

/// Calls `each` with every line of `pipe`, cut at `MOST_LINE`.
async fn lines(
    mut pipe: impl AsyncBufRead + Unpin,
    mut each: impl FnMut(&[u8]),
) -> std::io::Result<()> {
    let mut line = Vec::new();
    loop {
        let buffer = pipe.fill_buf().await?;
        if buffer.is_empty() {
            break;
        }
        let end = buffer.iter().position(|byte| *byte == b'\n');
        let part = &buffer[..end.unwrap_or(buffer.len())];
        line.extend_from_slice(&part[..part.len().min(MOST_LINE - line.len())]);
        let read = end.map_or(buffer.len(), |at| at + 1);
        pipe.consume(read);
        if end.is_some() {
            each(&line);
            line.clear();
        }
    }
    if !line.is_empty() {
        each(&line);
    }
    Ok(())
}

/// All of `pipe`, which fails as soon as it passes `MOST_OUTPUT`.
async fn whole(pipe: Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    if let Some(pipe) = pipe {
        let most = MOST_OUTPUT as u64 + 1;
        pipe.take(most).read_to_end(&mut kept).await?;
    }
    if kept.len() > MOST_OUTPUT {
        return Err(std::io::ErrorKind::FileTooLarge.into());
    }
    Ok(kept)
}

/// Whether `found` holds for any line `program` writes on its error output, which is read as it
/// comes and not kept. It is killed when the job is cancelled or after `patience`.
pub async fn watch(
    program: &Path,
    arguments: &[&str],
    cancel: &Cancel,
    patience: Duration,
    found: impl Fn(&str) -> bool,
) -> Result<bool, JobFailure> {
    let mut command = prepared(program, arguments);
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|_| unreadable())?;
    let errors = child.stderr.take().ok_or_else(unreadable)?;
    let ran = async {
        let mut seen = false;
        lines(BufReader::new(errors), |line| {
            seen |= found(&String::from_utf8_lossy(line));
        })
        .await?;
        Ok::<_, std::io::Error>((child.wait().await?, seen))
    };
    let finished = tokio::time::timeout(patience, ran);
    let (status, seen) = cancel
        .or(finished)
        .await
        .ok_or_else(JobFailure::default)?
        .map_err(|_| unreadable())?
        .map_err(|_| unreadable())?;
    if !status.success() {
        return Err(unreadable());
    }
    Ok(seen)
}

/// Runs `program` without a window. It is killed when the job is cancelled, takes too long or writes
/// more than `MOST_OUTPUT` on one of its outputs.
pub async fn run(
    program: &Path,
    arguments: &[&str],
    cancel: &Cancel,
) -> Result<Output, JobFailure> {
    let mut command = prepared(program, arguments);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|_| unreadable())?;
    let (output, errors) = (child.stdout.take(), child.stderr.take());
    let ran = async {
        let (stdout, stderr) = tokio::try_join!(whole(output), whole(errors))?;
        Ok::<_, std::io::Error>((child.wait().await?, stdout, stderr))
    };
    let finished = tokio::time::timeout(PATIENCE, ran);
    let (status, stdout, stderr) = cancel
        .or(finished)
        .await
        .ok_or_else(JobFailure::default)?
        .map_err(|_| unreadable())?
        .map_err(|_| unreadable())?;
    if !status.success() {
        return Err(unreadable());
    }
    Ok(Output {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use super::*;

    const SHELL: &str = "/bin/sh";
    const FLOOD: &str = "head -c 3000000 /dev/zero";

    #[tokio::test]
    async fn a_program_that_writes_too_much_is_stopped_while_it_writes() {
        for script in [
            format!("{FLOOD}; exec sleep 30"),
            format!("{FLOOD} 1>&2; exec sleep 30"),
        ] {
            let from = Instant::now();
            let cancel = Cancel::never();
            let ran = run(Path::new(SHELL), &["-c", &script], &cancel).await;
            assert!(ran.is_err());
            assert!(from.elapsed() < Duration::from_secs(10));
        }
    }

    #[tokio::test]
    async fn a_line_without_end_is_not_held_whole() {
        let longest = AtomicUsize::new(0);
        let script = format!("{FLOOD} 1>&2; echo 1>&2; echo found 1>&2");
        let found = |line: &str| {
            longest.fetch_max(line.len(), Ordering::Relaxed);
            line == "found"
        };
        let (arguments, cancel) = (["-c", &script], Cancel::never());
        let patience = Duration::from_secs(30);
        let seen = watch(Path::new(SHELL), &arguments, &cancel, patience, found).await;
        assert!(seen.ok().unwrap());
        assert!(longest.into_inner() <= 16 * 1024);
    }
}
