//! Gateways of an older layout (`legacy-gateways.ts`): live `--agenthub-headless` processes whose
//! executable is not under `<runtime>/versions/`. They stay tied to the app bundle an update
//! replaces, so the update gate counts them as a blocker. In doubt, an error is returned and the
//! caller must block.

use std::path::{MAIN_SEPARATOR_STR, Path};
use std::process::Stdio;
use std::time::Duration;

const MARKER: &str = "--agenthub-headless";
const PS_TIMEOUT: Duration = Duration::from_millis(5_000);
const PS_MAX_OUTPUT: usize = 16 * 1024 * 1024;
const SHELLS: [&str; 6] = ["sh", "bash", "zsh", "dash", "ksh", "fish"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyKind {
    Gateway,
    Hook,
    Chat,
}

impl LegacyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gateway => "gateway",
            Self::Hook => "hook",
            Self::Chat => "chat",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyProcess {
    pub pid: u32,
    /// `lstart` of `ps`, to tell a reused PID apart.
    pub started: String,
    pub kind: LegacyKind,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct LegacyGateways {
    pub processes: Vec<LegacyProcess>,
    pub error: Option<String>,
}

fn failed(error: impl Into<String>) -> LegacyGateways {
    LegacyGateways {
        processes: Vec::new(),
        error: Some(error.into()),
    }
}

/// The process list of this machine.
pub async fn process_list() -> Result<String, String> {
    let run = tokio::process::Command::new("/bin/ps")
        .args(["-axww", "-o", "pid=,lstart=,args="])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(PS_TIMEOUT, run)
        .await
        .map_err(|_| "ps no respondió a tiempo".to_owned())?
        .map_err(|error| error.to_string())?;
    if !output.status.success() || output.stdout.len() > PS_MAX_OUTPUT {
        return Err(format!("ps falló ({})", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The next word and what follows it.
fn word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let end = text.find(char::is_whitespace)?;
    Some((&text[..end], &text[end..]))
}

fn digits(text: &str, count: std::ops::RangeInclusive<usize>) -> bool {
    count.contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `pid`, the five words of `lstart` and the arguments of one line.
fn line(raw: &str) -> Option<(u32, String, &str)> {
    let (pid, rest) = word(raw)?;
    let (weekday, rest) = word(rest)?;
    let (month, rest) = word(rest)?;
    let (day, rest) = word(rest)?;
    let (time, rest) = word(rest)?;
    let (year, rest) = word(rest)?;
    let name = |text: &str| {
        text.len() == 3
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    };
    let clock: Vec<&str> = time.split(':').collect();
    let valid = digits(pid, 1..=10)
        && name(weekday)
        && name(month)
        && digits(day, 1..=2)
        && clock.len() == 3
        && clock.iter().all(|part| digits(part, 2..=2))
        && digits(year, 4..=4);
    if !valid {
        return None;
    }
    let started = [weekday, month, day, time, year].join(" ");
    Some((pid.parse().ok()?, started, rest.trim_start()))
}

/// The process is an executable of the app, not the shell around it nor its launcher.
fn is_app_executable(args: &str) -> bool {
    if !args.starts_with('/') {
        return false;
    }
    let first = args.split(char::is_whitespace).next().unwrap_or_default();
    let name = first.rsplit('/').next().unwrap_or_default();
    !SHELLS.contains(&name) && args.contains(".app/Contents/MacOS/")
}

fn kind_of(args: &str) -> LegacyKind {
    // Words after the first, as each is preceded by a space.
    let has = |wanted: &str| args.split_whitespace().skip(1).any(|word| word == wanted);
    if has("--agenthub-memory-hook") || has("memory-hook") {
        LegacyKind::Hook
    } else if has("chat") {
        LegacyKind::Chat
    } else {
        LegacyKind::Gateway
    }
}

fn versions_prefixes(runtime_dir: &str) -> Vec<String> {
    let versions = |root: &Path| {
        format!(
            "{}{MAIN_SEPARATOR_STR}",
            root.join("versions").to_string_lossy()
        )
    };
    let mut prefixes = vec![versions(Path::new(runtime_dir))];
    // Without a real path only the received one is compared.
    if let Ok(real) = hub_js::path::realpath_sync(Path::new(runtime_dir)) {
        prefixes.push(versions(&real));
    }
    prefixes
}

/// `listing` is the output of `process_list`, or why there is none.
pub fn legacy_gateways(
    runtime_dir: Option<&str>,
    listing: Result<&str, &str>,
    self_pid: u32,
) -> LegacyGateways {
    let Some(runtime_dir) = runtime_dir.filter(|dir| !dir.trim().is_empty()) else {
        return failed("falta el directorio del runtime");
    };
    if cfg!(windows) {
        return failed("plataforma sin detección de gateways heredados");
    }
    let output = match listing {
        Ok(output) => output,
        Err(error) => return failed(format!("no se pudo listar procesos: {error}")),
    };
    let prefixes = versions_prefixes(runtime_dir);
    let mut processes = Vec::new();
    for raw in output.split('\n') {
        if raw.trim().is_empty() {
            continue;
        }
        let Some((pid, started, args)) = line(raw) else {
            // An unreadable line with the marker is a blocker, not an absence.
            if raw.contains(MARKER) {
                return failed("salida de ps ilegible");
            }
            continue;
        };
        if pid == self_pid
            || !format!(" {args} ").contains(&format!(" {MARKER} "))
            || !is_app_executable(args)
            || prefixes.iter().any(|prefix| args.starts_with(prefix))
        {
            continue;
        }
        processes.push(LegacyProcess {
            pid,
            started,
            kind: kind_of(args),
        });
    }
    LegacyGateways {
        processes,
        error: None,
    }
}
