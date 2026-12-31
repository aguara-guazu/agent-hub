//! Running a program of the decoder.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hub_contracts::ContractError;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Command;

use crate::cancel::Cancel;
use crate::module::JobFailure;

const PATIENCE: Duration = Duration::from_secs(10 * 60);
const MOST_OUTPUT: usize = 2_000_000;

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
        let mut lines = BufReader::new(errors).split(b'\n');
        let mut seen = false;
        while let Some(line) = lines.next_segment().await? {
            seen |= found(&String::from_utf8_lossy(&line));
        }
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

/// Runs `program` without a window. It is killed when the job is cancelled or takes too long.
pub async fn run(
    program: &Path,
    arguments: &[&str],
    cancel: &Cancel,
) -> Result<Output, JobFailure> {
    let mut command = prepared(program, arguments);
    let finished = tokio::time::timeout(PATIENCE, command.output());
    let finished = cancel.or(finished).await;
    let output = finished
        .ok_or_else(JobFailure::default)?
        .map_err(|_| unreadable())?
        .map_err(|_| unreadable())?;
    let kept = output.stdout.len() <= MOST_OUTPUT && output.stderr.len() <= MOST_OUTPUT;
    if !output.status.success() || !kept {
        return Err(unreadable());
    }
    Ok(Output {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}
