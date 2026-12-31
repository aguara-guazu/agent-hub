//! `platform.ts`: the operating system differences shared by every Hub process.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(not(unix))]
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// `secretFilePath`: a local absolute path from the part after `file://`, percent-decoded once.
/// Encoded separators, encoded NUL, malformed escapes and UNC forms are refused.
pub fn secret_file_path(raw: &str, windows: bool) -> Option<String> {
    let lowered = raw.to_ascii_lowercase();
    if !raw.starts_with('/')
        || raw.starts_with("//")
        || raw.contains(['\\', '\0'])
        || lowered.contains("%00")
    {
        return None;
    }
    let escaped = raw.replace('?', "%3F").replace('#', "%23");
    let url = url::Url::parse(&format!("file://{escaped}")).ok()?;
    let encoded = url.path();
    let lowered = encoded.to_ascii_lowercase();
    if lowered.contains("%2f") || (windows && lowered.contains("%5c")) {
        return None;
    }
    let decoded = percent_decode(encoded)?;
    if !windows {
        return Some(decoded);
    }
    let native = decoded.replace('/', "\\");
    let mut chars = native.chars().skip(1);
    let drive = chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.next() == Some(':');
    drive.then(|| native.chars().skip(1).collect())
}

/// `decodeURIComponent`: every `%` needs two hex digits and the result must be UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let mut bytes = text.bytes();
    let mut out = Vec::with_capacity(text.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            out.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok()
}

/// Hub variables (JWT secret, bootstrap token, Electron-as-Node switch) that third-party children
/// must not inherit.
fn is_private(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("AGENTHUB_") || upper == "ELECTRON_RUN_AS_NODE"
}

/// Environment for third-party children: the current one without the private variables, then
/// `overrides` in order, where `None` removes a name. Use with `Command::env_clear`.
///
/// Windows names are case-insensitive, so they are upper-cased there to replace, not duplicate.
pub fn child_env(
    overrides: impl IntoIterator<Item = (String, Option<String>)>,
) -> BTreeMap<OsString, OsString> {
    let key = |name: OsString| {
        if cfg!(windows) {
            OsString::from(name.to_string_lossy().to_uppercase())
        } else {
            name
        }
    };
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os()
        .filter(|(name, _)| !is_private(&name.to_string_lossy()))
        .map(|(name, value)| (key(name), value))
        .collect();
    for (name, value) in overrides {
        match value {
            Some(value) => env.insert(key(name.into()), value.into()),
            None => env.remove(&key(name.into())),
        };
    }
    env
}

#[derive(Debug, PartialEq, Eq)]
pub struct NativeLaunch {
    pub command: PathBuf,
    pub env: Vec<(String, String)>,
}

/// The native binary npm's Codex launcher would start on Windows, with the variables the launcher
/// adds. Starting it directly lets the caller hide its console window.
///
/// `arch` uses Node's names (`x64`, `arm64`). `None` when `script` is not that launcher or its
/// package has an unknown layout: the caller then runs the script.
pub fn codex_native_launch(
    script: &Path,
    env: &[(String, String)],
    arch: &str,
    windows: bool,
) -> Option<NativeLaunch> {
    let target = match arch {
        "x64" => "x86_64-pc-windows-msvc",
        "arm64" => "aarch64-pc-windows-msvc",
        _ => return None,
    };
    if !windows || script.file_name()? != "codex.js" {
        return None;
    }
    let package = hub_js::path::realpath_sync(script.parent()?.parent()?).ok()?;
    let manifest = std::fs::read(package.join("package.json")).ok()?;
    let manifest = hub_js::parse(&String::from_utf8_lossy(&manifest)).ok()?;
    if manifest.get("name")?.as_str_units()?.to_utf8()? != "@openai/codex" {
        return None;
    }
    // Current releases ship one optional package per platform; older ones bundle every target.
    let platform_package = format!("@openai/codex-win32-{arch}");
    let installed = package
        .join("bin")
        .ancestors()
        .filter(|dir| dir.file_name().is_none_or(|name| name != "node_modules"))
        .map(|dir| dir.join("node_modules").join(&platform_package))
        .find(|dir| dir.join("package.json").is_file())
        .map(|dir| std::fs::canonicalize(&dir).unwrap_or(dir).join("vendor"));
    let roots = installed.into_iter().chain([package.join("vendor")]);
    for root in roots {
        for folder in ["bin", "codex"] {
            let command = root.join(target).join(folder).join("codex.exe");
            if !command.exists() {
                continue;
            }
            let mut added = vec![
                ("CODEX_MANAGED_BY_NPM".to_owned(), "1".to_owned()),
                (
                    "CODEX_MANAGED_PACKAGE_ROOT".to_owned(),
                    package.to_string_lossy().into_owned(),
                ),
            ];
            // Only the bundled layout needs its tools on PATH.
            let tools = root.join(target).join("path");
            if tools.exists() {
                let current = env
                    .iter()
                    .filter(|(name, _)| name.eq_ignore_ascii_case("PATH"))
                    .min_by(|a, b| a.0.cmp(&b.0))
                    .map(|(_, value)| value.as_str())
                    .filter(|value| !value.is_empty());
                let tools = tools.to_string_lossy().into_owned();
                let joined = current.map_or(tools.clone(), |path| format!("{tools};{path}"));
                added.push(("PATH".to_owned(), joined));
            }
            return Some(NativeLaunch {
                command,
                env: added,
            });
        }
    }
    None
}

const RENAME_DELAYS_MS: [u64; 8] = [20, 40, 80, 160, 320, 640, 1000, 1000];

/// `rename` that retries Windows' transient sharing violations (antivirus, indexer, readers).
pub fn rename_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut delays = RENAME_DELAYS_MS.iter();
    loop {
        match std::fs::rename(from, to) {
            Err(error) if cfg!(windows) && is_busy(&error) => match delays.next() {
                Some(delay) => std::thread::sleep(Duration::from_millis(*delay)),
                None => return Err(error),
            },
            result => return result,
        }
    }
}

/// ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION, or an access denial.
fn is_busy(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied || matches!(error.raw_os_error(), Some(32 | 33))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Terminate,
    Kill,
}

/// Whether a process of this machine exists. One that belongs to another user does.
#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    i32::try_from(pid).is_ok_and(|pid| {
        !sys::kill(pid, 0).is_err_and(|error| error.raw_os_error() == Some(libc::ESRCH))
    })
}

/// Whether a process of this machine exists. When it cannot be listed, it is taken as existing.
#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    use std::os::windows::process::CommandExt as _;

    let listing = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .creation_flags(0x0800_0000)
        .output();
    listing.map_or(true, |output| {
        !output.status.success()
            || String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    })
}

/// Ends a process the caller knows is still alive.
///
/// On Windows the whole tree ends through `taskkill /T`, which walks parent links and therefore
/// needs the root alive: call this before `Child::kill`. An error leaves the fallback to the caller.
/// Elsewhere only `pid` receives the signal.
pub fn kill_tree(pid: u32, signal: Signal) -> io::Result<()> {
    let id = known(pid)?;
    #[cfg(unix)]
    {
        sys::kill(id, number(signal))
    }
    #[cfg(not(unix))]
    {
        use std::os::windows::process::CommandExt as _;

        let _ = (id, signal);
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
        let status = Command::new(format!("{root}\\System32\\taskkill.exe"))
            .args(["/pid", &pid.to_string(), "/T", "/F"])
            .creation_flags(0x0800_0000)
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("taskkill terminó con {status}")))
        }
    }
}

/// [`kill_tree`] for every process of the group that `pid` leads. Windows has no groups: there it
/// is the tree.
pub fn kill_group(pid: u32, signal: Signal) -> io::Result<()> {
    #[cfg(unix)]
    {
        sys::kill_group(known(pid)?, number(signal))
    }
    #[cfg(not(unix))]
    {
        kill_tree(pid, signal)
    }
}

fn known(pid: u32) -> io::Result<i32> {
    let id = i32::try_from(pid).ok().filter(|id| *id > 0);
    id.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "pid inválido"))
}

#[cfg(unix)]
fn number(signal: Signal) -> i32 {
    match signal {
        Signal::Terminate => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    }
}

/// `os.hostname()`
pub fn host_name() -> String {
    #[cfg(unix)]
    let name = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    #[cfg(windows)]
    let name = win::host_name().unwrap_or_default();
    name
}

/// The account that runs this process.
pub fn user_name() -> String {
    let names: &[&str] = if cfg!(windows) {
        &["USERNAME"]
    } else {
        &["USER", "LOGNAME"]
    };
    let named = names.iter().filter_map(|name| std::env::var(name).ok());
    named
        .into_iter()
        .find(|name| !name.is_empty())
        .unwrap_or_default()
}

/// PID of the process that launched this one.
pub fn parent_id() -> io::Result<u32> {
    #[cfg(unix)]
    let parent = Ok(std::os::unix::process::parent_id());
    #[cfg(windows)]
    let parent = win::parent_of(std::process::id());
    parent
}

/// `os.release()`.
pub fn release() -> String {
    #[cfg(unix)]
    return rustix::system::uname()
        .release()
        .to_string_lossy()
        .into_owned();
    #[cfg(windows)]
    return win::release();
}

/// Name, version and architecture of the system, as Node writes them: `darwin 25.6.0 (arm64)`.
pub fn system() -> String {
    let release = release();
    let name = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        name => name,
    };
    let architecture = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        architecture => architecture,
    };
    format!("{name} {release} ({architecture})")
}

/// What this process has used of the processor.
pub fn cpu_time() -> Duration {
    #[cfg(unix)]
    let used = {
        let used = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
        Duration::try_from(used)
    };
    #[cfg(windows)]
    let used = win::cpu_time();
    used.unwrap_or_default()
}

/// Resolves on the signals that ask the process to leave.
pub async fn asked_to_leave() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut interrupt), Ok(mut terminate)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod sys {
    use std::io;

    pub fn kill(pid: i32, signal: i32) -> io::Result<()> {
        // SAFETY: `kill` reads two integers and touches no memory of this process. Callers pass a
        // positive `pid`, so it never addresses a process group.
        if unsafe { libc::kill(pid, signal) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn kill_group(leader: i32, signal: i32) -> io::Result<()> {
        // SAFETY: `killpg` reads two integers and touches no memory of this process. Callers pass
        // a positive `leader`, so it never addresses the group of this process.
        if unsafe { libc::killpg(leader, signal) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

/// Stops the watch of `exit_with_parent` when dropped.
pub struct ParentWatch(Arc<AtomicBool>);

impl Drop for ParentWatch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Calls `on_orphan` once when the process that launched this one is gone.
///
/// Inactive when the parent is PID 1 or lower, with `AGENTHUB_STDIN_LIFELINE=1` (the desktop app
/// covers it through stdin) and with `AGENTHUB_EXIT_WITH_PARENT=0`.
#[cfg(unix)]
pub fn exit_with_parent(
    on_orphan: impl FnOnce() + Send + 'static,
    interval: Duration,
) -> io::Result<ParentWatch> {
    let stopped = Arc::new(AtomicBool::new(false));
    let initial = std::os::unix::process::parent_id();
    let set = |name: &str, value: &str| std::env::var_os(name).is_some_and(|found| found == value);
    if initial <= 1 || set("AGENTHUB_STDIN_LIFELINE", "1") || set("AGENTHUB_EXIT_WITH_PARENT", "0")
    {
        return Ok(ParentWatch(stopped));
    }
    let watch = Arc::clone(&stopped);
    std::thread::Builder::new()
        .name("exit-with-parent".to_owned())
        .spawn(move || {
            // EPERM means the parent exists and belongs to another user.
            let gone = || {
                std::os::unix::process::parent_id() != initial
                    || i32::try_from(initial).is_ok_and(|pid| {
                        sys::kill(pid, 0)
                            .is_err_and(|error| error.raw_os_error() == Some(libc::ESRCH))
                    })
            };
            while !watch.load(Ordering::Relaxed) {
                std::thread::sleep(interval);
                if !watch.load(Ordering::Relaxed) && gone() {
                    on_orphan();
                    return;
                }
            }
        })?;
    Ok(ParentWatch(stopped))
}

/// Waits on a handle of the parent, which also keeps its PID from being reused. An error means the
/// parent cannot be watched.
#[cfg(windows)]
pub fn exit_with_parent(
    on_orphan: impl FnOnce() + Send + 'static,
    interval: Duration,
) -> io::Result<ParentWatch> {
    let stopped = Arc::new(AtomicBool::new(false));
    let set = |name: &str, value: &str| std::env::var_os(name).is_some_and(|found| found == value);
    if set("AGENTHUB_STDIN_LIFELINE", "1") || set("AGENTHUB_EXIT_WITH_PARENT", "0") {
        return Ok(ParentWatch(stopped));
    }
    let parent = win::parent_of(std::process::id())?;
    let process = match parent {
        0 | 1 => return Ok(ParentWatch(stopped)),
        pid => win::Process::open(pid)?,
    };
    let watch = Arc::clone(&stopped);
    std::thread::Builder::new()
        .name("exit-with-parent".to_owned())
        .spawn(move || {
            while !watch.load(Ordering::Relaxed) {
                // `None`: no process had that PID any more when the watch started.
                let gone = process.as_ref().is_none_or(|found| found.ended(interval));
                if gone && !watch.load(Ordering::Relaxed) {
                    on_orphan();
                    return;
                }
            }
        })?;
    Ok(ParentWatch(stopped))
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win {
    use std::io;
    use std::time::Duration;

    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNameDnsHostname, GetComputerNameExW, OSVERSIONINFOW,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    pub fn cpu_time() -> io::Result<Duration> {
        let empty = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut ended, mut kernel, mut user) = (empty, empty, empty, empty);
        // SAFETY: the handle of this process needs no closing, and the four times outlive the call.
        let read = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &raw mut created,
                &raw mut ended,
                &raw mut kernel,
                &raw mut user,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        let ticks =
            |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
        // In units of 100 ns.
        Ok(Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
    }

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle was returned valid to this value, its only owner.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub struct Process(Handle);

    // SAFETY: a process handle may be waited on and closed from any thread.
    unsafe impl Send for Process {}

    impl Process {
        /// `None` when there is no process with that PID.
        pub fn open(pid: u32) -> io::Result<Option<Self>> {
            // SAFETY: takes three integers.
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if !handle.is_null() {
                return Ok(Some(Self(Handle(handle))));
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(code) if code == ERROR_INVALID_PARAMETER as i32 => Ok(None),
                _ => Err(error),
            }
        }

        /// Waits up to `limit` for the process to end. A failed wait counts as ended.
        pub fn ended(&self, limit: Duration) -> bool {
            let millis = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: the handle is open while `self` lives.
            unsafe { WaitForSingleObject(self.0.0, millis) != WAIT_TIMEOUT }
        }
    }

    pub fn host_name() -> Option<String> {
        // As many as the longest name needs, plus its end.
        let mut name = [0_u16; 256];
        let mut size = name.len() as u32;
        // SAFETY: `size` says how many units of `name` it may write.
        let named =
            unsafe { GetComputerNameExW(ComputerNameDnsHostname, name.as_mut_ptr(), &mut size) };
        (named != 0).then(|| String::from_utf16_lossy(&name[..size as usize]))
    }

    pub fn release() -> String {
        // SAFETY: the structure holds integers and an array of integers, valid as zeros.
        let mut version: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
        version.dwOSVersionInfoSize = size_of::<OSVERSIONINFOW>() as u32;
        // SAFETY: `version` carries its own size. It has no way to fail.
        unsafe { RtlGetVersion(&mut version) };
        format!(
            "{}.{}.{}",
            version.dwMajorVersion, version.dwMinorVersion, version.dwBuildNumber
        )
    }

    pub fn parent_of(pid: u32) -> io::Result<u32> {
        // SAFETY: takes two integers.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = Handle(snapshot);
        // SAFETY: the structure holds integers and an array of integers, valid as zeros.
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        // SAFETY: the snapshot is open and `entry` carries its own size.
        let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) };
        while more != 0 {
            if entry.th32ProcessID == pid {
                return Ok(entry.th32ParentProcessID);
            }
            // SAFETY: as above.
            more = unsafe { Process32NextW(snapshot.0, &mut entry) };
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "el proceso no figura en la lista del sistema",
        ))
    }
}

#[cfg(not(any(unix, windows)))]
pub fn exit_with_parent(
    _on_orphan: impl FnOnce() + Send + 'static,
    _interval: Duration,
) -> io::Result<ParentWatch> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "la vigilancia del proceso padre no está implementada en este sistema",
    ))
}

#[cfg(test)]
mod tests;
