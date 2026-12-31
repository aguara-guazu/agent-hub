//! One run of a program without a terminal. It hangs from a process of the hub that ends it, with
//! everything it started, when the pipe between both closes.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_js::{JsValue, stringify};
use hub_memory::cancel::Cancel;
use hub_memory::data::js;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStdin, Command};
use tokio::time::{Instant, sleep_until};

const MOST_OUTPUT: usize = 8_000_000;
/// Of what it says of its errors.
const DIAGNOSTIC: usize = 16_384;
/// What the program and its host have to leave.
const LEAVES: Duration = Duration::from_millis(2500);

pub type Environment = BTreeMap<OsString, OsString>;

pub struct Order<'a> {
    /// The command that starts a program and ends it when its input closes.
    pub host: &'a [OsString],
    pub executable: &'a Path,
    pub arguments: &'a [String],
    pub folder: &'a Path,
    pub environment: &'a Environment,
    pub limit: Duration,
}

/// What to do after a message of the program.
pub enum Next {
    Listen,
    Say(Vec<JsValue>),
    /// There is nothing else to hear: the program is ended and that is not a failure.
    Over,
}

/// Whoever follows a program that speaks in lines of JSON.
pub trait Listener: Send {
    fn hear(&mut self, message: &JsValue) -> Result<Next, ContractError>;
}

pub enum Input<'a> {
    /// All that the program gets.
    Whole(&'a str),
    /// The same, with someone who follows what it says.
    Followed(&'a str, &'a mut dyn Listener),
    /// The first message of a conversation.
    Talk(JsValue, &'a mut dyn Listener),
}

pub enum Ended {
    /// Whoever asked does not wait any more.
    Cut,
    Unstarted,
    Late,
    Refused(ContractError),
    /// With what it wrote, that can hold evidence or a credential.
    Failed(String),
}

pub fn incompatible() -> ContractError {
    ContractError::new(502, "La CLI devolvió un protocolo incompatible.")
}

/// The units of UTF-16 of a piece of UTF-8.
fn units(bytes: &[u8]) -> usize {
    let starts = bytes.iter().filter(|byte| **byte & 0xC0 != 0x80).count();
    starts + bytes.iter().filter(|byte| **byte >= 0xF0).count()
}

pub fn spawn(order: &Order<'_>, errors: Stdio) -> std::io::Result<Child> {
    let missing = || std::io::Error::from(std::io::ErrorKind::NotFound);
    let (host, words) = order.host.split_first().ok_or_else(missing)?;
    let mut command = Command::new(host);
    command
        .args(words)
        .arg(order.executable)
        .args(order.arguments)
        .current_dir(order.folder)
        .env_clear()
        .envs(order.environment)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(errors);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command.spawn()
}

/// A program that left says why in what it writes.
pub async fn tell(input: &mut Option<ChildStdin>, text: &str, last: bool) {
    let Some(pipe) = input else { return };
    let mut fields = vec![("stdin".into(), js(text))];
    if last {
        fields.push(("end".into(), js(true)));
    }
    let line = format!(
        "{}\n",
        stringify(&JsValue::Object(fields.into_iter().collect()))
    );
    let _ = pipe.write_all(line.as_bytes()).await;
    let _ = pipe.flush().await;
}

async fn say(input: &mut Option<ChildStdin>, message: &JsValue) {
    tell(input, &format!("{}\n", stringify(message)), false).await;
}

struct Heard<'a> {
    listener: Option<&'a mut dyn Listener>,
    pending: Vec<u8>,
    over: bool,
}

impl Heard<'_> {
    /// What to answer to the whole lines of `piece`.
    fn take(&mut self, piece: &[u8]) -> Result<Vec<JsValue>, ContractError> {
        let mut answers = Vec::new();
        let Some(listener) = &mut self.listener else {
            return Ok(answers);
        };
        // What was pending has no line end: only the new piece is searched.
        let mut searched = self.pending.len();
        self.pending.extend_from_slice(piece);
        while !self.over
            && let Some(end) = self
                .pending
                .iter()
                .skip(searched)
                .position(|byte| *byte == b'\n')
        {
            let line: Vec<u8> = self.pending.drain(..=searched + end).collect();
            searched = 0;
            let line = String::from_utf8_lossy(&line);
            if line.trim().is_empty() {
                continue;
            }
            let message = hub_js::parse(&line).map_err(|_| incompatible())?;
            if message == JsValue::Null {
                return Err(incompatible());
            }
            match listener.hear(&message)? {
                Next::Listen => {}
                Next::Say(more) => answers.extend(more),
                Next::Over => self.over = true,
            }
        }
        Ok(answers)
    }
}

/// What the program wrote, once it and its host are gone.
pub async fn run(order: Order<'_>, input: Input<'_>, cancel: &Cancel) -> Result<String, Ended> {
    if cancel.is_cancelled() {
        return Err(Ended::Cut);
    }
    let mut child = spawn(&order, Stdio::piped()).map_err(|_| Ended::Unstarted)?;
    let mut stdin = child.stdin.take();
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(Ended::Unstarted);
    };
    let listener = match input {
        Input::Whole(text) => {
            tell(&mut stdin, text, true).await;
            None
        }
        Input::Followed(text, listener) => {
            tell(&mut stdin, text, true).await;
            Some(listener)
        }
        Input::Talk(first, listener) => {
            say(&mut stdin, &first).await;
            Some(listener)
        }
    };
    let mut heard = Heard {
        listener,
        pending: Vec::new(),
        over: false,
    };
    let limit = Instant::now() + order.limit;
    let (mut written, mut errors) = (Vec::new(), Vec::new());
    let mut length = 0;
    let (mut piece, mut error_piece) = (vec![0; 8192], vec![0; 8192]);
    let (mut reads, mut error_reads, mut waiting) = (true, true, true);
    let (mut problem, mut code) = (None, None);
    let mut hard: Option<Instant> = None;
    while waiting || reads || error_reads {
        let killed = async move {
            match hard {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            read = stdout.read(&mut piece), if reads => match read {
                Ok(read @ 1..) => {
                    let piece = piece.get(..read).unwrap_or_default();
                    if problem.is_none() {
                        written.extend_from_slice(piece);
                        length += units(piece);
                        if length > MOST_OUTPUT {
                            let message = "La CLI excedió el límite de salida de extracción.";
                            problem = Some(Ended::Refused(ContractError::new(502, message)));
                        }
                    }
                    if problem.is_none() && !heard.over {
                        match heard.take(piece) {
                            Ok(answers) => for answer in answers {
                                say(&mut stdin, &answer).await;
                            },
                            Err(error) => problem = Some(Ended::Refused(error)),
                        }
                    }
                }
                Ok(0) | Err(_) => reads = false,
            },
            read = stderr.read(&mut error_piece), if error_reads => match read {
                Ok(read @ 1..) => {
                    errors.extend_from_slice(error_piece.get(..read).unwrap_or_default());
                    let excess = errors.len().saturating_sub(DIAGNOSTIC);
                    errors.drain(..excess);
                }
                Ok(0) | Err(_) => error_reads = false,
            },
            status = child.wait(), if waiting => {
                waiting = false;
                code = status.ok().and_then(|status| status.code());
            }
            () = cancel.cancelled(), if problem.is_none() && !heard.over => {
                problem = Some(Ended::Cut);
            }
            () = sleep_until(limit), if problem.is_none() && !heard.over => {
                problem = Some(Ended::Late);
            }
            () = killed, if waiting => {
                let _ = child.start_kill();
                hard = None;
            }
        }
        if (problem.is_some() || heard.over) && stdin.is_some() {
            // The host ends the program when its input closes.
            drop(stdin.take());
            hard = Some(Instant::now() + LEAVES);
        }
    }
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    match problem {
        Some(problem) => Err(problem),
        None if code != Some(0) && !heard.over => Err(Ended::Failed(format!(
            "{}{}",
            text(&errors),
            text(&written)
        ))),
        None => Ok(text(&written)),
    }
}
