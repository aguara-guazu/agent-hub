//! Command line of the daemon (`cli.ts`): arguments and terminal output. Behavior lives in the
//! modules of the crate.

mod clients;
mod commands;

use std::future::Future;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

use crate::Error;
use crate::app::{DaemonApp, Environment, Surroundings};
use crate::config::{LoadOptions, System, load_config};
use crate::state::DaemonState;
use crate::sync::DEFAULT_MAX_ATTEMPTS;

const EXIT_OK: i32 = 0;
const EXIT_ERROR: i32 = 1;

const BOOTSTRAP: &str = "AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN";

/// Written by the clients ahead of the command.
const HEADLESS: &str = "--agenthub-headless";

#[derive(Debug, Default, PartialEq, Eq)]
struct Arguments {
    command: String,
    home: Option<String>,
    state_dir: Option<String>,
    url: Option<String>,
    email: Option<String>,
    password: Option<String>,
    token: Option<String>,
    hostname: Option<String>,
    tool: Option<String>,
    agent: Option<String>,
    hook_event: Option<String>,
    resume: Option<String>,
    extra: Vec<String>,
    max_cycles: i64,
    retries: Option<i64>,
    /// Of the environment, not of the command line.
    bootstrap: Option<String>,
}

/// The arguments of the command. Whatever a launcher or an AppImage bootstrap put ahead of
/// `--agenthub-headless` is dropped without being run.
fn after_marker(argv: &[String]) -> &[String] {
    argv.iter()
        .position(|argument| argument == HEADLESS)
        .map_or(argv, |at| &argv[at + 1..])
}

/// `Number.parseInt(text || '0', 10)`; `None` for `NaN`.
fn integer(text: &str) -> Option<i64> {
    let text = if text.is_empty() {
        "0"
    } else {
        text.trim_start()
    };
    let signed = usize::from(text.starts_with(['+', '-']));
    let end = text[signed..]
        .find(|c: char| !c.is_ascii_digit())
        .map_or(text.len(), |at| at + signed);
    text[..end].parse().ok()
}

fn parse(argv: &[String]) -> Arguments {
    let mut parsed = Arguments {
        command: argv.first().cloned().unwrap_or_default(),
        ..Arguments::default()
    };
    let mut rest = argv.iter().skip(1);
    while let Some(argument) = rest.next() {
        let mut take = || rest.next().filter(|value| !value.is_empty()).cloned();
        match argument.as_str() {
            "--" => {
                parsed.extra = rest.cloned().collect();
                break;
            }
            "--resume" => parsed.resume = take(),
            "--home" => parsed.home = take(),
            "--state-dir" => parsed.state_dir = take(),
            "--url" => parsed.url = take(),
            "--email" => parsed.email = take(),
            "--password" => parsed.password = take(),
            "--token" => parsed.token = take(),
            "--hostname" => parsed.hostname = take(),
            "--agent" => parsed.agent = take(),
            "--hook-event" => parsed.hook_event = take(),
            "--max-cycles" => {
                parsed.max_cycles = integer(&take().unwrap_or_default()).unwrap_or(0);
            }
            "--retries" => parsed.retries = integer(&take().unwrap_or_default()),
            other => {
                if !other.starts_with('-') && parsed.command == "why" && parsed.tool.is_none() {
                    parsed.tool = Some(other.to_owned());
                }
            }
        }
    }
    parsed
}

fn attempts_for(arguments: &Arguments) -> u32 {
    if let Some(retries) = arguments.retries {
        return u32::try_from(retries.max(1)).unwrap_or(u32::MAX);
    }
    match arguments.command.as_str() {
        "enroll" | "status" | "why" | "gateway" => 1,
        "sync" | "plan" => 2,
        _ => DEFAULT_MAX_ATTEMPTS,
    }
}

/// A closed output is not an error of the command.
fn say(line: &str) {
    let mut output = std::io::stdout().lock();
    let _ = writeln!(output, "{line}").and_then(|()| output.flush());
}

fn warn(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn environment() -> Environment {
    Arc::new(variable)
}

fn user_home() -> PathBuf {
    std::env::home_dir().unwrap_or_default()
}

fn expand(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some(rest) => {
            let mut expanded = user_home().into_os_string();
            expanded.push(rest);
            PathBuf::from(expanded)
        }
        None => PathBuf::from(path),
    }
}

fn executable() -> Result<PathBuf, Error> {
    std::env::current_exe().map_err(|error| Error(error.to_string()))
}

/// The standard input up to `limit` UTF-16 units; `None` when it holds more.
fn input_within(limit: usize) -> Result<Option<String>, Error> {
    let mut bytes = Vec::new();
    let most = u64::try_from(limit).unwrap_or(u64::MAX / 4) * 4 + 1;
    std::io::stdin()
        .lock()
        .take(most)
        .read_to_end(&mut bytes)
        .map_err(|error| Error(error.to_string()))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok((text.encode_utf16().count() <= limit).then_some(text))
}

/// Runs `work` in a runtime of this thread. Blocked readers of the standard input do not hold
/// the exit.
fn block_on<T>(work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_stack_size(hub_js::JSON_THREAD_STACK)
        .build()
        .map_err(|error| Error(error.to_string()))?;
    let outcome = runtime.block_on(work);
    runtime.shutdown_background();
    outcome
}

/// The daemon of the state directory named by the arguments; the control plane is the one of
/// `--url`, of the stored credentials or of the environment, in that order.
fn build_app(arguments: &Arguments) -> Result<DaemonApp, Error> {
    let home = arguments.home.as_deref().map(expand);
    let state_dir = arguments.state_dir.as_deref().map(expand);
    let system = System {
        env: &variable,
        home: user_home(),
    };
    let options = |control_plane_url| LoadOptions {
        control_plane_url,
        state_dir: state_dir.clone(),
        home: home.clone(),
        local: false,
    };
    let probe = load_config(options(None), &system)?;
    let stored = DaemonState::new(&probe.state_dir).load_credentials();
    let url = arguments
        .url
        .clone()
        .or_else(|| stored.map(|credentials| credentials.control_plane_url));
    let config = load_config(options(url), &system)?;
    let surroundings = Surroundings {
        env: environment(),
        home: user_home(),
        executable: executable()?,
    };
    Ok(DaemonApp::new(
        config,
        surroundings,
        attempts_for(arguments),
    ))
}

fn help() {
    say("agenthub — daemon local de Agent Hub");
    say("Comandos: enroll, run, sync, status, plan, why, gateway, chat");
    say("chat --agent <id> --state-dir <ruta> -- <opciones de la TUI nativa>");
}

fn dispatch(arguments: &Arguments) -> Result<i32, Error> {
    match arguments.command.as_str() {
        "" => {
            help();
            Ok(EXIT_OK)
        }
        "usage-probe" => Ok(clients::usage_probe(arguments)),
        "usage-statusline" => Ok(clients::usage_statusline(arguments)),
        "chat" => clients::chat(arguments),
        "chat-protocol" => clients::chat_protocol(arguments),
        "chat-bridge" => clients::chat_bridge(arguments),
        "memory-hook" => clients::memory_hook(arguments),
        command => {
            let app = build_app(arguments)?;
            match command {
                "gateway" => commands::gateway(&app, arguments),
                "enroll" => block_on(commands::enroll(&app, arguments)),
                "sync" => block_on(commands::sync(&app)),
                "plan" => block_on(commands::plan(&app)),
                "status" => commands::status(&app),
                "why" => Ok(commands::why(&app, arguments)),
                "run" => block_on(commands::run(&app, arguments)),
                "cleanup" => commands::cleanup(&app),
                _ => {
                    help();
                    Ok(EXIT_OK)
                }
            }
        }
    }
}

/// The secret that the desktop leaves in the environment, where it does not stay.
#[allow(unsafe_code)]
fn take_bootstrap() -> Option<String> {
    // SAFETY: `run` asks its callers for a process whose other threads wait for it.
    unsafe { hub_js::process::take_variable(BOOTSTRAP) }
}

/// Runs one command with the environment and the standard streams of this process, and returns
/// its exit code. Must be called outside an async runtime, while the other threads only wait for
/// it.
pub fn run(argv: &[String]) -> i32 {
    let arguments = Arguments {
        bootstrap: take_bootstrap(),
        ..parse(after_marker(argv))
    };
    dispatch(&arguments).unwrap_or_else(|error| {
        warn(&error.0);
        EXIT_ERROR
    })
}
