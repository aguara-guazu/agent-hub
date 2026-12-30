//! Identity of a live process (`native-process.ts`). Absence is only reported when proved, never
//! inferred from a timeout.

use std::process::Stdio;
use std::time::Duration;

use hub_js::JsValue;

use crate::js::get_str;

/// Prefix of the Linux birth identity: boot id plus start time in ticks since boot.
const LINUX_START: &str = "linux:";
const PS_TIMEOUT: Duration = Duration::from_millis(1000);
const POWERSHELL_TIMEOUT: Duration = Duration::from_millis(3000);
const MAX_OUTPUT: usize = 32_768;

#[derive(Debug, PartialEq, Eq)]
pub struct NativeProcess {
    pub parent: u32,
    pub started: String,
    pub command: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Inspection {
    Running(NativeProcess),
    Exited,
    /// The question could not be answered.
    Unavailable,
}

/// A stored identity in the stable Linux format. Anything else from an older version (`lstart`
/// text) cannot be compared with it, and means no identity rather than another process.
pub fn is_stable_process_start(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.starts_with(LINUX_START))
}

/// `lstart` derives from the boot time, which drifts when the clock is stepped; the start ticks
/// and the boot id do not.
async fn linux_start(pid: u32) -> Option<String> {
    let stat = tokio::fs::read_to_string(format!("/proc/{pid}/stat"))
        .await
        .ok()?;
    let boot = tokio::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .await
        .ok()?;
    // The command may hold spaces and parentheses: fields after the last `)` start at the state.
    let ticks = stat.get(stat.rfind(')')? + 2..)?.split(' ').nth(19)?;
    let boot = boot.trim();
    (!ticks.is_empty() && ticks.bytes().all(|byte| byte.is_ascii_digit()) && !boot.is_empty())
        .then(|| format!("{LINUX_START}{boot}:{ticks}"))
}

/// Exit code and standard output of a command that ends in time.
async fn run(
    command: &mut tokio::process::Command,
    limit: Duration,
) -> Option<(Option<i32>, String)> {
    let output = command.stdin(Stdio::null()).kill_on_drop(true).output();
    let output = tokio::time::timeout(limit, output).await.ok()?.ok()?;
    if output.stdout.len() > MAX_OUTPUT {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Some((output.status.code(), text))
}

async fn inspect_windows(pid: u32) -> Inspection {
    let script = format!(
        "$p=Get-CimInstance Win32_Process -Filter 'ProcessId = {pid}'; if($p){{@{{parent=$p.ParentProcessId;started=$p.CreationDate.ToUniversalTime().ToString('o');command=$p.CommandLine}}|ConvertTo-Json -Compress}}"
    );
    let mut command = tokio::process::Command::new("powershell.exe");
    command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let Some((Some(0), output)) = run(&mut command, POWERSHELL_TIMEOUT).await else {
        return Inspection::Unavailable;
    };
    if output.is_empty() {
        return Inspection::Exited;
    }
    let Ok(value) = hub_js::parse(&output) else {
        return Inspection::Unavailable;
    };
    match (
        value.get("parent"),
        get_str(&value, "started"),
        get_str(&value, "command"),
    ) {
        (Some(JsValue::Number(parent)), Some(started), Some(command)) => {
            Inspection::Running(NativeProcess {
                parent: *parent as u32,
                started,
                command,
            })
        }
        _ => Inspection::Unavailable,
    }
}

/// `ppid`, `lstart` as `ps` spaces it and the command of one row.
fn row(text: &str) -> Option<NativeProcess> {
    if text.contains(['\n', '\r']) {
        return None;
    }
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let mut rest = text;
    let mut words = Vec::new();
    let mut spans = Vec::new();
    for _ in 0..6 {
        rest = rest.trim_start();
        let start = text.len() - rest.len();
        let end = rest.find(char::is_whitespace)?;
        words.push(&rest[..end]);
        spans.push(start..start + end);
        rest = &rest[end..];
    }
    let command = rest.trim_start();
    let clock = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b':')
    };
    let valid = digits(words[0])
        && digits(words[3])
        && clock(words[4])
        && digits(words[5])
        && !command.is_empty();
    Some(NativeProcess {
        parent: valid.then(|| words[0].parse().ok()).flatten()?,
        started: text[spans[1].start..spans[5].end].to_owned(),
        command: command.to_owned(),
    })
}

pub async fn inspect_native_process(pid: u32) -> Inspection {
    if pid < 1 {
        return Inspection::Unavailable;
    }
    if cfg!(windows) {
        return inspect_windows(pid).await;
    }
    let linux = cfg!(target_os = "linux");
    let before = if linux { linux_start(pid).await } else { None };
    let mut command = tokio::process::Command::new("ps");
    command
        .args(["-p", &pid.to_string()])
        .args(["-o", "ppid=", "-o", "lstart=", "-o", "command="])
        .env("LC_ALL", "C");
    match run(&mut command, PS_TIMEOUT).await {
        Some((Some(1), _)) => Inspection::Exited,
        Some((Some(0), output)) if output.is_empty() => Inspection::Exited,
        Some((Some(0), output)) => match row(&output) {
            Some(mut process) if linux => {
                // `ps` and `/proc` are two reads: a PID reused between them would pair one
                // process with the identity of another.
                match linux_start(pid)
                    .await
                    .filter(|after| Some(after) == before.as_ref())
                {
                    Some(stable) => {
                        process.started = stable;
                        Inspection::Running(process)
                    }
                    None => Inspection::Unavailable,
                }
            }
            Some(process) => Inspection::Running(process),
            None => Inspection::Unavailable,
        },
        _ => Inspection::Unavailable,
    }
}
