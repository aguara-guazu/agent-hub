//! Identity of a live process (`native-process.ts`). Absence is only reported when proved, never
//! inferred from a timeout.

/// Prefix of the Linux birth identity: boot id plus start time in ticks since boot.
const LINUX_START: &str = "linux:";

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

pub async fn inspect_native_process(pid: u32) -> Inspection {
    if pid < 1 {
        return Inspection::Unavailable;
    }
    #[cfg(windows)]
    return windows::inspect(pid);
    #[cfg(unix)]
    unix::inspect(pid).await
}

#[cfg(unix)]
mod unix {
    use std::process::Stdio;
    use std::time::Duration;

    use super::{Inspection, LINUX_START, NativeProcess};

    const PS_TIMEOUT: Duration = Duration::from_millis(1000);
    const MAX_OUTPUT: usize = 32_768;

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

    /// `ppid`, `lstart` as `ps` spaces it and the command of one row.
    fn row(text: &str) -> Option<NativeProcess> {
        if text.contains(['\n', '\r']) {
            return None;
        }
        let digits =
            |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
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

    pub(super) async fn inspect(pid: u32) -> Inspection {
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
}

/// 1.0.3 asks PowerShell, which takes seconds the first time and may not answer in its limit. The
/// system says the same at once, and the instant is written as it was: the hub keeps it.
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, PROCESSINFOCLASS, ProcessBasicInformation,
        ProcessCommandLineInformation,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_PARAMETER, FILETIME, GetLastError, STILL_ACTIVE, UNICODE_STRING,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_BASIC_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::{Inspection, NativeProcess};

    /// From 1601 to 1970, in the tenths of a microsecond of a `FILETIME`.
    const UNIX_EPOCH: i64 = 116_444_736_000_000_000;

    /// `CreationDate` of WMI, which keeps microseconds, as .NET writes it with seven digits.
    fn written(born: FILETIME) -> Option<String> {
        let ticks = i64::from(born.dwHighDateTime) << 32 | i64::from(born.dwLowDateTime);
        let micros = (ticks - UNIX_EPOCH).div_euclid(10);
        let text = hub_js::iso_string(micros.div_euclid(1000))?;
        let text = text.trim_end_matches('Z');
        Some(format!("{text}{:03}0Z", micros.rem_euclid(1000)))
    }

    /// What the system says of a class, in words that align any of its structures. It takes only
    /// the exact size of a structure, and says how much a text needs.
    fn asked(process: &OwnedHandle, class: PROCESSINFOCLASS, bytes: usize) -> Option<Vec<u64>> {
        let mut answer: Vec<u64> = vec![0; bytes.div_ceil(8)];
        let mut size = u32::try_from(bytes).ok()?;
        for _ in 0..3 {
            let mut needed = 0;
            // SAFETY: the handle is open and the buffer has the size that is told.
            let status = unsafe {
                NtQueryInformationProcess(
                    process.as_raw_handle(),
                    class,
                    answer.as_mut_ptr().cast(),
                    size,
                    &raw mut needed,
                )
            };
            if status >= 0 {
                return Some(answer);
            }
            if needed <= size {
                return None;
            }
            answer.resize(needed.div_ceil(8) as usize, 0);
            size = needed;
        }
        None
    }

    fn command(process: &OwnedHandle) -> Option<String> {
        let answer = asked(process, ProcessCommandLineInformation, 512)?;
        // SAFETY: the answer begins with this structure, and the buffer is aligned for it.
        let text = unsafe { answer.as_ptr().cast::<UNICODE_STRING>().read() };
        let offset = (text.Buffer as usize).checked_sub(answer.as_ptr() as usize)?;
        let units = usize::from(text.Length) / 2;
        if offset % 2 != 0 || offset + units * 2 > answer.len() * 8 {
            return None;
        }
        // SAFETY: just checked that the text is inside the answer.
        let units = unsafe { std::slice::from_raw_parts(text.Buffer, units) };
        Some(String::from_utf16_lossy(units)).filter(|command| !command.is_empty())
    }

    pub(super) fn inspect(pid: u32) -> Inspection {
        // SAFETY: the handle is checked, and closed when it is dropped.
        let process = unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return match GetLastError() {
                    ERROR_INVALID_PARAMETER => Inspection::Exited,
                    _ => Inspection::Unavailable,
                };
            }
            OwnedHandle::from_raw_handle(process)
        };
        let mut code = 0;
        let [mut born, mut ended, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: the handle is open and every place to write is of this function.
        let known = unsafe {
            GetExitCodeProcess(process.as_raw_handle(), &raw mut code) != 0
                && GetProcessTimes(
                    process.as_raw_handle(),
                    &raw mut born,
                    &raw mut ended,
                    &raw mut kernel,
                    &raw mut user,
                ) != 0
        };
        if !known {
            return Inspection::Unavailable;
        }
        // Who keeps a handle keeps the process after its end.
        if code != STILL_ACTIVE.cast_unsigned() {
            return Inspection::Exited;
        }
        let Some(basic) = asked(
            &process,
            ProcessBasicInformation,
            size_of::<PROCESS_BASIC_INFORMATION>(),
        ) else {
            return Inspection::Unavailable;
        };
        // SAFETY: the answer begins with this structure, and the buffer is aligned for it.
        let basic = unsafe { basic.as_ptr().cast::<PROCESS_BASIC_INFORMATION>().read() };
        // The system also opens a process with the three numbers after its own.
        if basic.UniqueProcessId != pid as usize {
            return Inspection::Exited;
        }
        match (
            u32::try_from(basic.InheritedFromUniqueProcessId),
            written(born),
            command(&process),
        ) {
            (Ok(parent), Some(started), Some(command)) => Inspection::Running(NativeProcess {
                parent,
                started,
                command,
            }),
            _ => Inspection::Unavailable,
        }
    }
}
