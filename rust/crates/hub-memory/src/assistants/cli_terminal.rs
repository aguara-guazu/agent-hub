//! Native, persistent sessions of the terminal clients in the folder of the caller, with their own
//! skills, MCP servers and permissions.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_js::path::is_absolute;
use regress::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::time::{Instant, sleep_until};

use super::cli_events::{
    Bridge, Invocation, Reading, answer_from_text, bridge_env, invocation, plain, valid_session,
};
use super::terminal::{Terminal, TerminalAnswer, TerminalInput};
use super::verify::searched;
use crate::cancel::Cancel;
use crate::clis::{Cli, Programs};
use crate::error::{Error, Result};
use crate::module::Reply;

const DEADLINE: Duration = Duration::from_secs(600);
/// Clients leave after keeping the turn; a server or a hook may hold their pipes for ever.
const LINGER: Duration = Duration::from_millis(750);
const HARD_STOP: Duration = Duration::from_millis(2500);
const MOST_OUTPUT: usize = 8_000_000;
const DIAGNOSTIC: usize = 8192;
const TEAM: [&str; 4] = [
    "AGENTHUB_RESIDENT_TEAM_NODE",
    "AGENTHUB_RESIDENT_TEAM_CLI",
    "AGENTHUB_RESIDENT_TEAM_URL",
    "AGENTHUB_RESIDENT_TEAM_TOKEN",
];

type Environment = BTreeMap<OsString, OsString>;

pub struct CliTerminal {
    /// The command that runs a program and ends it when its input closes.
    pub host: Vec<OsString>,
    pub home: PathBuf,
    /// The variables the clients are started with, before the ones of each turn.
    pub environment: Option<Vec<(OsString, OsString)>>,
}

fn refused(status: u16, message: impl Into<String>) -> Error {
    ContractError::new(status, message.into()).into()
}

fn coded(status: u16, message: String, code: &str) -> Error {
    ContractError::coded(status, message, code).into()
}

fn transient(message: String) -> Error {
    let mut error = ContractError::new(503, message);
    error.transient = true;
    error.into()
}

fn require(allowed: bool, status: u16, message: &str) -> Result<()> {
    match allowed {
        true => Ok(()),
        false => Err(refused(status, message)),
    }
}

fn label(provider: &str) -> &'static str {
    match provider {
        "claude_code" => "Claude Code",
        "codex_cli" => "Codex",
        "kiro" => "Kiro CLI",
        _ => "OpenCode",
    }
}

fn valid_model(model: &str) -> bool {
    let units = hub_js::utf16_len(model);
    (1..=200).contains(&units)
        && !model.starts_with('-')
        && !model.chars().any(|c| {
            c.is_control() && c.is_ascii()
                || (c.is_whitespace() && c != '\u{85}')
                || c == '\u{feff}'
        })
}

fn valid_effort(effort: &str) -> bool {
    effort.len() <= 80
        && !effort.starts_with('-')
        && effort
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The team of a turn, whose credential goes in a file only its bridge is told of.
struct Grant {
    folder: PathBuf,
}

impl Drop for Grant {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn team(env: &[(String, String)]) -> Result<Option<(Bridge, Grant)>> {
    let value = |name: &str| {
        let found = env.iter().rev().find(|(known, _)| known == name);
        found.map(|(_, value)| value.as_str()).unwrap_or_default()
    };
    let [node, bridge, url, token] = TEAM.map(value);
    if [node, bridge, url, token]
        .iter()
        .all(|part| part.is_empty())
    {
        return Ok(None);
    }
    let complete = ![bridge, url, token].iter().any(|part| part.is_empty());
    require(
        complete && is_absolute(node),
        409,
        "Falta la autorización del equipo para este turno.",
    )?;
    let folder = std::env::temp_dir().join(format!("agenthub-resident-{}", crate::data::new_id()));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&folder)?;
    let grant = Grant { folder };
    let path = grant.folder.join("grant.json");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let secret =
        json!({ "AGENTHUB_RESIDENT_TEAM_URL": url, "AGENTHUB_RESIDENT_TEAM_TOKEN": token });
    options
        .open(&path)?
        .write_all(secret.to_string().as_bytes())?;
    let args = [bridge, "--mcp", "--grant-file"].map(str::to_owned);
    let mut args = args.to_vec();
    args.push(path.to_string_lossy().into_owned());
    let command = node.to_owned();
    Ok(Some((Bridge { command, args }, grant)))
}

/// Adds the server of the team to the configuration of OpenCode of this run.
fn opencode_team(env: &mut Environment, bridge: &Bridge) -> Result<()> {
    let mut command = vec![bridge.command.clone()];
    command.extend(bridge.args.iter().cloned());
    let server = json!({ "type": "local", "command": command, "environment": bridge_env() });
    let inline = env
        .get(OsStr::new("OPENCODE_CONFIG_CONTENT"))
        .map(|value| value.to_string_lossy().into_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "{}".to_owned());
    if let Ok(parsed) = serde_json::from_str::<Value>(&inline)
        && !parsed.is_null()
    {
        let mut config = parsed.as_object().cloned().unwrap_or_default();
        let mcp = config.get("mcp").and_then(Value::as_object).cloned();
        let mut mcp = mcp.unwrap_or_default();
        mcp.insert("resident_team".to_owned(), server);
        config.insert("mcp".to_owned(), Value::Object(mcp));
        let content = Value::Object(config).to_string();
        env.insert("OPENCODE_CONFIG_CONTENT".into(), content.into());
        return Ok(());
    }
    // OpenCode also reads JSONC and expands references: it parses those, and gets another layer.
    let grant = bridge.args.last().map(PathBuf::from).unwrap_or_default();
    let folder = grant.parent().map(Path::to_owned).unwrap_or_default();
    let path = folder.join("opencode.json");
    let unset = |env: &Environment, name: &str| {
        env.get(OsStr::new(name))
            .is_none_or(|value| value.is_empty())
    };
    if unset(env, "OPENCODE_CONFIG") {
        env.insert("OPENCODE_CONFIG".into(), path.clone().into());
    } else if unset(env, "OPENCODE_CONFIG_DIR") {
        env.insert("OPENCODE_CONFIG_DIR".into(), folder.into());
    } else {
        let message = "OpenCode necesita una configuración inline JSON para agregar el equipo a estos directorios personalizados.";
        return Err(refused(409, message));
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let config = json!({ "mcp": { "resident_team": server } });
    options
        .open(path)?
        .write_all(config.to_string().as_bytes())?;
    Ok(())
}

fn matched(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    pattern.as_ref().is_some_and(|p| p.find(text).is_some())
}

macro_rules! said {
    ($name:ident, $source:literal) => {
        static $name: LazyLock<Option<Regex>> =
            LazyLock::new(|| Regex::with_flags($source, "i").ok());
    };
}

// A missing conversation is recoverable only at startup: once tools may have run, sending the
// prompt again can do their work twice.
said!(
    MISSING_SESSION,
    r"no rollout found for thread id|no conversation found with session id|\b(?:session|conversation|thread)(?: id)?(?: [\w-]+)? (?:was )?not found\b|\bno saved (?:chat )?session (?:found|with)"
);
said!(
    SCHEMA,
    r"not a valid JSON Schema|invalid .*schema|no schema with key or ref|invalid_json_schema"
);
said!(
    AUTH,
    r"invalid api key|authentication_error|not logged in|login required|please (?:run .*login|sign in)|unauthorized|oauth token .*expir"
);
said!(
    QUOTA,
    r"rate.limit|quota exceeded|usage limit|insufficient_quota|out of .*credits"
);
said!(
    MODEL,
    r"model_not_found|unknown model|model .* (?:not found|does not exist|not available)|unsupported .*effort"
);

/// Why a turn that did not complete failed.
fn failure(input: &TerminalInput, reading: &Reading, code: Option<i32>) -> Error {
    let label = label(&input.provider);
    let detail = plain(&reading.diagnostic);
    if reading.login_expired {
        let message = "La sesión de Claude Code venció. Iniciá sesión y volvé a pedir la tarea.";
        return coded(409, message.to_owned(), "login_required");
    }
    if input.session.is_some() && !reading.started && matched(&MISSING_SESSION, &detail) {
        let message = format!("{label} ya no tiene guardada la sesión del asistente.");
        return coded(404, message, "assistant_session_missing");
    }
    if matched(&SCHEMA, &detail) {
        let message = format!("{label} rechazó el esquema de respuesta del asistente.");
        return coded(502, message, "assistant_cli_schema");
    }
    if matched(&AUTH, &detail) {
        let message =
            format!("{label} necesita que vuelvas a autenticar la cuenta de la terminal.");
        return coded(409, message, "assistant_cli_auth");
    }
    if matched(&QUOTA, &detail) {
        let mut error = ContractError::coded(
            503,
            format!("{label} agotó la cuota disponible para este turno."),
            "assistant_cli_quota",
        );
        error.transient = true;
        return error.into();
    }
    if matched(&MODEL, &detail) {
        let message =
            format!("{label} rechazó el modelo o esfuerzo elegido en Ajustes de Memoria.");
        return coded(409, message, "assistant_cli_model");
    }
    let code = code.map_or(String::new(), |code| format!(" (código {code})"));
    refused(
        502,
        format!(
            "{label} no completó el turno{code}. Revisá la sesión, el modelo y los permisos de la terminal."
        ),
    )
}

async fn send(input: &mut Option<ChildStdin>, text: String, last: bool) {
    let Some(pipe) = input else { return };
    let mut message = json!({ "stdin": text });
    if last {
        message["end"] = json!(true);
    }
    // A host that left says why in what it writes.
    let _ = pipe.write_all(format!("{message}\n").as_bytes()).await;
    let _ = pipe.flush().await;
}

impl CliTerminal {
    fn environment(&self, input: &TerminalInput) -> Environment {
        let mut env: Environment = match &self.environment {
            Some(given) => given.iter().cloned().collect(),
            None => searched(&self.home),
        };
        let added = input.env.iter();
        env.extend(added.map(|(name, value)| (name.into(), value.into())));
        env.insert("PWD".into(), input.cwd.clone().into());
        env.insert("NO_COLOR".into(), "1".into());
        let mut removed = vec![
            "ELECTRON_RUN_AS_NODE",
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CODEX_THREAD_ID",
            "CODEX_INTERNAL_ORIGINATOR_OVERRIDE",
        ];
        if input.provider == "claude_code" && !input.effort.is_empty() {
            removed.push("CLAUDE_CODE_EFFORT_LEVEL");
        }
        if input.provider != "kiro" {
            removed.push("KIRO_API_KEY");
        }
        env.retain(|name, _| {
            let name = name.to_string_lossy();
            let upper = name.to_ascii_uppercase();
            !upper.starts_with("AGENTHUB_")
                && !upper.starts_with("ORCA_")
                && !removed.contains(&name.as_ref())
        });
        env
    }

    fn executable(&self, provider: &str, env: &Environment) -> Option<PathBuf> {
        let variable = |name: &str| env.get(OsStr::new(name)).filter(|v| !v.is_empty());
        let programs = Programs {
            home: self.home.clone(),
            path: variable("PATH").cloned().unwrap_or_default(),
            app_data: variable("APPDATA").map(PathBuf::from),
            local_app_data: variable("LOCALAPPDATA").map(PathBuf::from),
        };
        match provider {
            "opencode" => programs.opencode(),
            other => programs.cli(Cli::named(other)?),
        }
    }

    async fn turn(&self, input: TerminalInput, cancel: &Cancel) -> Result<TerminalAnswer> {
        let aborted = || refused(500, "This operation was aborted");
        if cancel.is_cancelled() {
            return Err(aborted());
        }
        let team = team(&input.env)?;
        let bridge = team.as_ref().map(|(bridge, _)| bridge);
        require(
            valid_model(&input.model) && valid_effort(&input.effort),
            409,
            "Revisá el modelo y el esfuerzo en Ajustes.",
        )?;
        require(
            is_absolute(&input.cwd) && input.session.as_deref().is_none_or(valid_session),
            400,
            "Directorio o sesión del asistente inválidos.",
        )?;
        let mut env = self.environment(&input);
        let label = label(&input.provider);
        let Some(executable) = self.executable(&input.provider, &env) else {
            let message = format!("No se encontró {label}. Revisá la instalación de la CLI.");
            return Err(refused(409, message));
        };
        let Invocation { args, prompt } = invocation(&input, bridge);
        if let Some(bridge) = bridge.filter(|_| input.provider == "opencode") {
            opencode_team(&mut env, bridge)?;
        }
        env.insert("AGENTHUB_RESIDENT_TURN".into(), "1".into());
        let mut reading = Reading::new(&input, prompt.clone(), bridge.cloned());

        let unstarted = || refused(502, format!("No se pudo iniciar {label}."));
        let (host, words) = self.host.split_first().ok_or_else(unstarted)?;
        let mut command = Command::new(host);
        command
            .args(words)
            .arg(&executable)
            .args(&args)
            .current_dir(&input.cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command.spawn().map_err(|_| unstarted())?;
        let mut stdin = child.stdin.take();
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            return Err(unstarted());
        };
        if reading.speaks_acp() {
            let client = json!({ "name": "agenthub-resident", "version": "1" });
            let params =
                json!({ "protocolVersion": 1, "clientCapabilities": {}, "clientInfo": client });
            reading.rpc(0, "initialize", params);
            for message in std::mem::take(&mut reading.replies) {
                send(&mut stdin, format!("{message}\n"), false).await;
            }
        } else {
            send(&mut stdin, prompt, true).await;
        }

        let deadline = Instant::now() + DEADLINE;
        let (mut pending, mut piece, mut error_piece) = (Vec::new(), vec![0; 8192], vec![0; 8192]);
        let (mut reads, mut error_reads) = (true, true);
        let (mut problem, mut code) = (None, None);
        let (mut linger, mut hard) = (None::<Instant>, None::<Instant>);
        let (mut waiting, mut closing_after_result, mut terminate) = (true, false, false);
        let at = |moment: Option<Instant>| async move {
            match moment {
                Some(moment) => sleep_until(moment).await,
                None => std::future::pending().await,
            }
        };
        while waiting || reads || error_reads {
            tokio::select! {
                read = stdout.read(&mut piece), if reads => match read {
                    Ok(read @ 1..) if problem.is_none() => {
                        // What was pending has no line end: only the new piece is searched.
                        let mut searched = pending.len();
                        pending.extend_from_slice(piece.get(..read).unwrap_or_default());
                        while let Some(end) = pending.iter().skip(searched).position(|b| *b == b'\n') {
                            let line: Vec<u8> = pending.drain(..=searched + end).collect();
                            searched = 0;
                            let line = String::from_utf8_lossy(line.strip_suffix(b"\n").unwrap_or(&line));
                            if let Err(error) = reading.line(&line) {
                                problem = Some(error);
                                break;
                            }
                        }
                        if problem.is_none()
                            && (pending.len() >= MOST_OUTPUT || reading.text_length() >= MOST_OUTPUT)
                        {
                            let message = "La terminal del asistente excedió el límite de salida.";
                            problem = Some(refused(502, message));
                        }
                        for message in std::mem::take(&mut reading.replies) {
                            send(&mut stdin, format!("{message}\n"), false).await;
                        }
                        terminate |= problem.is_some() || reading.ended;
                        if reading.finished && linger.is_none() {
                            linger = Some(Instant::now() + LINGER);
                        }
                    }
                    Ok(1..) => {}
                    Ok(0) | Err(_) => reads = false,
                },
                read = stderr.read(&mut error_piece), if error_reads => match read {
                    Ok(read @ 1..) => {
                        let text = String::from_utf8_lossy(error_piece.get(..read).unwrap_or_default());
                        reading.diagnostic.push_str(&text);
                    }
                    _ => error_reads = false,
                },
                status = child.wait(), if waiting => {
                    waiting = false;
                    code = status.ok().and_then(|status| status.code());
                }
                () = cancel.cancelled(), if problem.is_none() => {
                    problem = Some(aborted());
                    terminate = true;
                }
                () = sleep_until(deadline), if problem.is_none() => {
                    problem = Some(transient(format!("{label} no respondió a tiempo.")));
                    terminate = true;
                }
                () = at(linger), if hard.is_none() => {
                    closing_after_result = true;
                    terminate = true;
                }
                () = at(hard), if waiting => {
                    let _ = child.start_kill();
                    hard = None;
                    linger = None;
                }
            }
            let excess = reading.diagnostic.len().saturating_sub(DIAGNOSTIC);
            if excess > 0 {
                let mut from = excess;
                while !reading.diagnostic.is_char_boundary(from) {
                    from += 1;
                }
                reading.diagnostic.drain(..from);
            }
            if terminate && stdin.is_some() {
                // The host ends the program when its input closes.
                stdin = None;
                hard = Some(Instant::now() + HARD_STOP);
            }
        }
        if let Some(problem) = problem {
            return Err(problem);
        }
        reading.line(&String::from_utf8_lossy(&pending))?;
        let exited = code != Some(0) && !reading.speaks_acp() && !closing_after_result;
        if exited || reading.failed || !reading.completed {
            return Err(failure(&input, &reading, code));
        }
        let value = match reading.value.take() {
            Some(value) => value,
            None => answer_from_text(reading.text(), &input.schema)?,
        };
        let value = hub_js::JsValue::from(&value);
        let message =
            format!("La respuesta de {label} no cumple el esquema solicitado por el asistente.");
        require((input.accepts)(&value), 502, &message)?;
        Ok(TerminalAnswer {
            value,
            session: reading.session.or(input.session),
            input_tokens: reading.input_tokens,
            output_tokens: reading.output_tokens,
        })
    }
}

impl Terminal for CliTerminal {
    fn run<'a>(
        &'a self,
        input: TerminalInput,
        cancel: &'a Cancel,
    ) -> Reply<'a, TerminalAnswer, Error> {
        Box::pin(self.turn(input, cancel))
    }
}
