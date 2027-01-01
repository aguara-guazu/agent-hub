//! The watchdog of the rollback (macOS). It runs from its own copy of the
//! binary of the version in force, so it does not depend on the bundle that the exchange replaces.
//!
//! The exact old app is never killed nor replaced while it lives; a missing or damaged journal with
//! remnants is ambiguous and nothing is removed; a process is its pid, start time and real
//! executable, never its arguments.

use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use hub_gateway::platform::{Signal, kill_tree};
use hub_js::JsValue;

use super::contract::{
    Healthy, Identity, Phase, Started, Transaction, integer_at, object, string_at, text,
};
use super::journal::{
    self, Journal, Patch, Recorded, Sides, SwapLock, acquire_swap_lock, add_to_blacklist,
    advance_phase, bundle_version, clear_transaction_files, fsync_path, has_incoming_remnants,
    healthy_file, inspect_sides, read_json, read_transaction, ready_file, rollback_ready_file,
    rollback_request_file, sha256_file, started_file, watchdog_dir,
};

/// Name of the watchdog in `Contents/Resources/bin` of every version.
pub const BINARY: &str = "agenthub-watchdog";
const HELPER: &str = "agenthub-swap";

/// The exact old app has this long after `swap_intent` to end; else nothing destructive happens.
const OLD_APP_EXIT: Duration = Duration::from_secs(10 * 60);
/// Without an exchange in course a watchdog does not live longer.
const IDLE_LIFETIME: Duration = Duration::from_secs(30 * 60);
const STOP_GRACE: Duration = Duration::from_secs(25);
/// For an app that has just started, and may not even listen after its bundle changed.
const REOPENED_GRACE: Duration = Duration::from_secs(5);
/// Wait for a registered new app that stopped existing, before rolling back early.
const NEW_APP_GONE_GRACE: Duration = Duration::from_secs(5);
/// An app opened again before the exchange cancels it as it starts, before its core. What has run
/// longer is another program of the bundle.
const OPENED_AGAIN_WAIT: Duration = Duration::from_secs(60);
/// Between the start of the exchange and the first time it is seen, plus the second of `ps`.
const SWAP_START_TOLERANCE_MS: i64 = 1_500;
/// The restored app has this long to write its start marker.
const RELAUNCH_CONFIRM: Duration = Duration::from_secs(60);
const READY_WAIT: Duration = Duration::from_secs(10);
const LAUNCH_WAIT: Duration = Duration::from_secs(5);
/// An app opened again holds the lock while it cancels the exchange.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// How a version is opened when nobody asked for it.
const SILENT: [&str; 2] = ["--hidden", "--updated"];

fn pause(milliseconds: u64) {
    thread::sleep(Duration::from_millis(milliseconds));
}

/// The `LC_CTYPE` under which `ps` writes a path as its bytes.
const UTF8_CTYPE: &str = if cfg!(target_os = "macos") {
    "UTF-8"
} else {
    "C.UTF-8"
};

/// `ps` as the person's language words it: the text that the journals and markers of 1.0.x keep.
fn ps(args: &[&str]) -> Command {
    let mut command = Command::new("/bin/ps");
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// `ps` with English dates and paths as they are. `LC_ALL=C` would give the dates but escape every
/// byte of a path outside ASCII.
fn english_ps(args: &[&str]) -> Command {
    let mut command = ps(args);
    command
        .env_remove("LC_ALL")
        .env("LC_TIME", "C")
        .env("LC_CTYPE", UTF8_CTYPE);
    command
}

fn output_of(mut command: Command) -> Option<String> {
    let output = command
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn one_field(command: Command) -> Option<String> {
    let output = output_of(command)?;
    Some(output.trim().to_owned()).filter(|found| !found.is_empty())
}

/// The start time as `ps` words it; with the pid it is the identity of a process.
pub fn start_time_of(pid: u32) -> Option<String> {
    one_field(ps(&["-o", "lstart=", "-p", &pid.to_string()]))
}

fn english_start_of(pid: u32) -> Option<String> {
    one_field(english_ps(&["-o", "lstart=", "-p", &pid.to_string()]))
}

pub fn executable_of(pid: u32) -> Option<String> {
    one_field(english_ps(&["-o", "comm=", "-p", &pid.to_string()]))
}

/// The identity may hold the start in the person's language or in English.
pub fn same_process(identity: &Identity) -> bool {
    let start = Some(identity.start.as_str());
    start_time_of(identity.pid).as_deref() == start
        || english_start_of(identity.pid).as_deref() == start
}

/// Whether `ps` answers that the process of this identity is no longer there. A `ps` that fails
/// says nothing about it, and neither does a start recorded in another language than English when
/// the pid exists: the same process reads differently under another locale.
pub fn proven_gone(identity: &Identity) -> bool {
    let output = english_ps(&["-o", "lstart=", "-p", &identity.pid.to_string()]).output();
    let Ok(output) = output else { return false };
    let found = String::from_utf8_lossy(&output.stdout);
    match output.status.code() {
        Some(0) => found.trim() != identity.start && ps_time(&identity.start).is_some(),
        Some(1) => found.trim().is_empty(),
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub start: String,
    pub executable: String,
}

/// The next word of `line` from `at`, and where it ends.
fn word(line: &str, at: usize) -> Option<(&str, usize, usize)> {
    let start = at + line[at..].find(|c: char| !c.is_whitespace())?;
    let end = line[start..]
        .find(char::is_whitespace)
        .map_or(line.len(), |end| start + end);
    Some((&line[start..end], start, end))
}

/// A line of `ps -axo pid=,lstart=,comm=`.
fn listed(line: &str) -> Option<Process> {
    let (pid, _, mut at) = word(line, 0)?;
    let pid = pid.parse().ok()?;
    let mut start = None;
    for _ in 0..5 {
        let (_, from, to) = word(line, at)?;
        start.get_or_insert(from);
        at = to;
    }
    let start = line[start?..at].to_owned();
    ps_time(&start)?;
    let executable = line[at..].trim().to_owned();
    Some(Process {
        pid,
        start,
        executable,
    })
}

/// `Date.parse` of the local time that `ps` writes: `Wed Dec 30 21:24:05 2026`.
pub fn ps_time(start: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = start.split_whitespace().collect();
    let [_, month, day, time, year] = parts.as_slice() else {
        return None;
    };
    let month = MONTHS.iter().position(|name| name == month)? + 1;
    let day: u8 = day.parse().ok()?;
    hub_js::parse_date(&format!("{year}-{month:02}-{day:02}T{time}"))
}

pub fn list_processes() -> io::Result<Vec<Process>> {
    let output = output_of(english_ps(&["-axo", "pid=,lstart=,comm="]))
        .ok_or_else(|| io::Error::other("Command failed: /bin/ps -axo pid=,lstart=,comm="))?;
    Ok(output.lines().filter_map(listed).collect())
}

/// Proven that no `agenthub-swap` runs on this computer. A list that cannot be read proves nothing.
pub fn no_swap_running() -> bool {
    list_processes().is_ok_and(|processes| {
        !processes.iter().any(|process| {
            Path::new(&process.executable).file_name() == Some("agenthub-swap".as_ref())
        })
    })
}

/// The real executable of a process is inside the tree of the bundle.
pub fn executable_under(executable: Option<&str>, tree: &Path) -> bool {
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    executable.is_some_and(|executable| {
        let executable = Path::new(executable);
        executable.is_absolute() && {
            let executable = real(executable);
            let tree = real(tree);
            executable != tree && executable.starts_with(tree)
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settled {
    Healthy,
    Pending,
    Ambiguous,
}

/// Health is confirmed only by a marker of this transaction and of the expected version.
pub fn settled(dir: &Path, id: &str) -> Settled {
    let Some(transaction) = read_transaction(dir).found() else {
        return Settled::Ambiguous;
    };
    if transaction.id != id || transaction.phase == Phase::Ambiguous {
        return Settled::Ambiguous;
    }
    if transaction.phase == Phase::RolledBack {
        return Settled::Pending;
    }
    let marker = read_json(&healthy_file(dir, id))
        .ok()
        .and_then(|raw| Healthy::parse(&raw));
    let confirmed =
        marker.is_some_and(|marker| marker.id == id && marker.version == transaction.to.version);
    if confirmed && transaction.phase.rank() >= Phase::Swapped.rank() {
        Settled::Healthy
    } else {
        Settled::Pending
    }
}

#[derive(Clone, Debug)]
pub struct Args {
    pub update_dir: PathBuf,
    pub state_dir: String,
    pub transaction: String,
    /// What the new version has to confirm that it is healthy.
    pub timeout: Duration,
    pub log: PathBuf,
    /// Of the executable in `Contents/MacOS`.
    pub executable_name: String,
    pub helper_sha256: String,
    pub old_exit: Duration,
    pub relaunch_confirm: Duration,
}

/// `Number.parseInt` of a text that may carry more after the digits.
fn leading_integer(value: &str) -> Option<i64> {
    let value = value.trim_start();
    let (sign, digits) = match value.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, value.strip_prefix('+').unwrap_or(value)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end]
        .parse::<i64>()
        .ok()
        .map(|number| sign * number)
}

fn milliseconds(value: &str) -> Option<Duration> {
    let number = leading_integer(value)?;
    u64::try_from(number).ok().map(Duration::from_millis)
}

pub fn parse_args(argv: &[String]) -> Result<Args, String> {
    let after = |name: &str| {
        let flag = format!("--{name}");
        let at = argv.iter().position(|arg| *arg == flag)?;
        Some(argv.get(at + 1).map_or("", String::as_str))
    };
    let value = |name: &str| {
        after(name)
            .filter(|found| !found.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("falta --{name}"))
    };
    let optional = |name: &str, fallback: Duration| {
        after(name)
            .and_then(milliseconds)
            .filter(|found| !found.is_zero())
            .unwrap_or(fallback)
    };
    let helper_sha256 = value("helper-sha256")?;
    if !super::contract::is_hex64(&helper_sha256) {
        return Err("helper-sha256 inválido".to_owned());
    }
    Ok(Args {
        update_dir: value("update-dir")?.into(),
        state_dir: value("state-dir")?,
        transaction: value("tx")?,
        timeout: milliseconds(&value("timeout-ms")?).unwrap_or_default(),
        log: value("log")?.into(),
        executable_name: value("executable-name")?,
        helper_sha256,
        old_exit: optional("old-exit-ms", OLD_APP_EXIT),
        relaunch_confirm: optional("relaunch-confirm-ms", RELAUNCH_CONFIRM),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Healthy,
    RolledBack,
    Aborted,
    Ambiguous,
    Failed,
}

/// Starts a program detached from this one and reaps it when it ends: a child that was not waited
/// for still has a start time, and would be taken as alive.
fn detached(mut command: Command) -> io::Result<u32> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let pid = child.id();
    thread::spawn(move || child.wait());
    Ok(pid)
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
}

/// Opens the installed app with the transaction, and confirms that it is the one that runs.
fn launch_installed(
    installed: &Path,
    name: &str,
    id: &str,
    arguments: &[&str],
) -> Result<Identity, String> {
    if name.is_empty() || name.contains('/') {
        return Err("nombre de ejecutable inválido".to_owned());
    }
    let executable = installed.join("Contents").join("MacOS").join(name);
    let shown = executable.to_str();
    if !is_executable(&executable) || !executable_under(shown, installed) {
        return Err("el ejecutable de la app nueva no es válido".to_owned());
    }
    let mut command = Command::new(&executable);
    command
        .args(arguments)
        .env("AGENTHUB_UPDATE_TX", id)
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("AGENTHUB_UPDATE_WATCHDOG");
    let pid = detached(command).map_err(|error| error.to_string())?;
    let deadline = Instant::now() + LAUNCH_WAIT;
    let mut start = start_time_of(pid);
    while start.is_none() && Instant::now() < deadline {
        pause(50);
        start = start_time_of(pid);
    }
    let unconfirmed = || "la app nueva no confirmó su identidad".to_owned();
    let start = start.ok_or_else(unconfirmed)?;
    let still = start_time_of(pid).as_deref() == Some(&start);
    if !still || !executable_under(executable_of(pid).as_deref(), installed) {
        return Err(unconfirmed());
    }
    Ok(Identity { pid, start })
}

/// Clears the close-on-exec flag in the child only, so it inherits the lock of the exchange.
#[allow(unsafe_code)]
fn inherit(command: &mut Command, fd: i32) {
    // SAFETY: between `fork` and `exec` the closure only calls `fcntl`, which is async-signal-safe
    // and touches no memory; `fd` stays open in this process for as long as the child is run.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
}

fn run_helper(
    helper: &Path,
    installed: &str,
    incoming: &str,
    lock: &SwapLock,
) -> Result<(), String> {
    use std::os::fd::AsRawFd as _;

    let fd = lock.file.as_raw_fd();
    let mut command = Command::new(helper);
    command
        .args([installed, incoming])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("AGENTHUB_SWAP_LOCK_FD", fd.to_string())
        .env("AGENTHUB_SWAP_LOCK_PATH", &lock.path);
    inherit(&mut command, fd);
    if command.status().is_ok_and(|status| status.success()) {
        Ok(())
    } else {
        let helper = helper.display();
        Err(format!("Command failed: {helper} {installed} {incoming}"))
    }
}

/// Ends these processes, by force after `grace`. `false` when one is still there.
fn end(victims: &[Identity], grace: Duration) -> bool {
    let remaining = || victims.iter().filter(|victim| same_process(victim));
    for victim in remaining() {
        let _ = kill_tree(victim.pid, Signal::Terminate);
    }
    let grace = Instant::now() + grace;
    while remaining().next().is_some() && Instant::now() < grace {
        pause(500);
    }
    // The identity is checked again right before forcing: the pid may have been reused.
    for victim in remaining() {
        let _ = kill_tree(victim.pid, Signal::Kill);
    }
    pause(500);
    remaining().next().is_none()
}

struct Watch<'a> {
    args: &'a Args,
    me: Identity,
    started_ms: i64,
    swap_seen_ms: Option<i64>,
}

fn since(milliseconds: i64) -> Duration {
    Duration::from_millis(u64::try_from(journal::now_ms() - milliseconds).unwrap_or(0))
}

fn log(args: &Args, line: &str) {
    // The log must not stop a rollback.
    let _ = fs::create_dir_all(journal::parent(&args.log));
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&args.log);
    if let Ok(mut file) = file {
        let id = &args.transaction;
        let at = journal::now_iso();
        let _ = writeln!(file, "{at} [updater] vigía {id}: {line}");
    }
}

fn ambiguous(args: &Args, reason: &str, mark: bool) -> Outcome {
    log(
        args,
        &format!("estado ambiguo: {reason}; no se borró nada ni se declara salud"),
    );
    if mark {
        // With an unreadable journal there is nowhere to mark it.
        let _ = advance_phase(
            &args.update_dir,
            &args.transaction,
            Phase::Ambiguous,
            Patch::default(),
        );
    }
    Outcome::Ambiguous
}

/// Records the new app that was opened, which may have recorded itself and gone on by now.
pub fn record_launch(dir: &Path, id: &str, app: Identity) -> Result<Transaction, String> {
    let current = read_transaction(dir).found();
    let ahead = current.filter(|current| {
        current.id == id
            && matches!(current.phase, Phase::Admitting | Phase::Admitted)
            && current.new_app.as_ref() == Some(&app)
    });
    if let Some(current) = ahead {
        return Ok(current);
    }
    let patch = Patch {
        new_app: Some(Some(app)),
        ..Patch::default()
    };
    advance_phase(dir, id, Phase::Launched, patch)
}

impl Watch<'_> {
    fn log(&self, line: &str) {
        log(self.args, line);
    }

    fn ambiguous(&self, reason: &str) -> Outcome {
        ambiguous(self.args, reason, true)
    }

    /// Ambiguous without writing into a journal that cannot be trusted.
    fn unmarked(&self, reason: &str) -> Outcome {
        ambiguous(self.args, reason, false)
    }

    fn read(&self) -> Option<Transaction> {
        read_transaction(&self.args.update_dir)
            .found()
            .filter(|transaction| transaction.id == self.args.transaction)
    }

    /// Whether the new version confirmed its health and closed the transaction between two looks: it
    /// removes the backup first and the journal last.
    fn closed(&self, transaction: &Transaction) -> bool {
        let installed = &transaction.paths.installed;
        matches!(read_transaction(&self.args.update_dir), Journal::Missing)
            && !has_incoming_remnants(installed)
            && bundle_version(Path::new(installed)).as_ref() == Some(&transaction.to.version)
    }

    fn advance(&self, phase: Phase, patch: Patch) -> Result<Transaction, String> {
        advance_phase(&self.args.update_dir, &self.args.transaction, phase, patch)
    }

    fn launched(&self, identity: Identity) -> Result<Transaction, String> {
        record_launch(&self.args.update_dir, &self.args.transaction, identity)
    }

    fn launch(&self, transaction: &Transaction, arguments: &[&str]) -> Result<Identity, String> {
        launch_installed(
            Path::new(&transaction.paths.installed),
            &self.args.executable_name,
            &transaction.id,
            arguments,
        )
    }

    fn helper(&self, transaction: &Transaction) -> PathBuf {
        Path::new(&transaction.paths.runtime_old)
            .join("Contents/Resources/bin")
            .join(HELPER)
    }

    fn helper_verified(&self, helper: &Path) -> bool {
        is_executable(helper)
            && sha256_file(helper).is_ok_and(|found| found == self.args.helper_sha256)
    }

    fn lock(&self) -> Result<Option<SwapLock>, String> {
        acquire_swap_lock(&self.args.update_dir, &self.me).map_err(|error| error.to_string())
    }

    /// The installed app that the person opened after the one that began the update.
    fn reopened(&self, transaction: &Transaction) -> Vec<Identity> {
        let Some(seen) = self.swap_seen_ms else {
            return Vec::new();
        };
        let app = Path::new(&transaction.paths.installed)
            .join("Contents/MacOS")
            .join(&self.args.executable_name);
        let Ok(app) = app.canonicalize() else {
            return Vec::new();
        };
        let is_app = |process: &Process| {
            let is_old = process.pid == transaction.old_app.pid;
            !is_old
                && ps_time(&process.start).is_some_and(|at| {
                    at >= seen - SWAP_START_TOLERANCE_MS && since(at) < OPENED_AGAIN_WAIT
                })
                && Path::new(&process.executable)
                    .canonicalize()
                    .is_ok_and(|executable| executable == app)
        };
        let processes = list_processes().unwrap_or_default();
        let reopened = processes.into_iter().filter(is_app);
        reopened
            .map(|process| Identity {
                pid: process.pid,
                start: process.start,
            })
            .collect()
    }

    /// Only watches until there is an exchange. `Ok` is the transaction to exchange.
    fn observe(&mut self, installed: &str) -> Result<Result<Transaction, Outcome>, String> {
        loop {
            let found = match read_transaction(&self.args.update_dir) {
                Journal::Missing if has_incoming_remnants(installed) => {
                    let reason = "el journal desapareció con restos .incoming-*";
                    return Ok(Err(self.unmarked(reason)));
                }
                Journal::Missing => {
                    self.log("la transacción se canceló; no hay nada que revertir");
                    return Ok(Err(Outcome::Aborted));
                }
                Journal::Found(found) if found.id == self.args.transaction => *found,
                _ => {
                    let reason = "el journal se corrompió o cambió de transacción";
                    return Ok(Err(self.unmarked(reason)));
                }
            };
            match found.phase {
                Phase::Ambiguous => return Ok(Err(Outcome::Ambiguous)),
                Phase::RolledBack => return Ok(Err(Outcome::RolledBack)),
                Phase::Healthy | Phase::Done => {
                    self.log("versión nueva confirmada");
                    return Ok(Err(Outcome::Healthy));
                }
                _ => {}
            }
            if let Some(watchdog) = found.watchdog.as_ref().filter(|other| **other != self.me) {
                if found.phase.after_swap() && !same_process(watchdog) {
                    let patch = Patch {
                        watchdog: Some(Some(self.me.clone())),
                        ..Patch::default()
                    };
                    self.advance(found.phase, patch)?;
                } else {
                    self.log("otro vigía es responsable de esta transacción; este termina");
                    return Ok(Err(Outcome::Aborted));
                }
            }
            let old_alive = same_process(&found.old_app);
            if found.phase.rank() >= Phase::SwapIntent.rank() {
                let seen = *self.swap_seen_ms.get_or_insert_with(journal::now_ms);
                // The old app is closing or closed: the health deadline runs from its end.
                if !old_alive {
                    // It cannot lose its bundle while it runs.
                    if found.phase == Phase::SwapIntent && !self.reopened(&found).is_empty() {
                        pause(200);
                        continue;
                    }
                    return Ok(Ok(found));
                }
                if since(seen) > self.args.old_exit {
                    let reason =
                        "la app vieja sigue viva mucho después de swap_intent; no se toca nada";
                    return Ok(Err(self.ambiguous(reason)));
                }
            } else if !old_alive {
                let phase = found.phase.name();
                self.log(&format!(
                    "la app vieja terminó sin intercambiar (fase {phase}); la recuperación del próximo arranque limpia"
                ));
                return Ok(Err(Outcome::Aborted));
            }
            if since(self.started_ms) > IDLE_LIFETIME {
                self.log("sin intercambio tras mucho tiempo; el vigía termina sin tocar nada");
                return Ok(Err(Outcome::Aborted));
            }
            pause(500);
        }
    }

    /// The one forward exchange, with every destructive precondition checked again under the lock,
    /// and the first start of the new version. `None`: the app was opened again before it, and may
    /// have cancelled it.
    fn forward(&self, transaction: &Transaction) -> Result<Option<Transaction>, String> {
        if same_process(&transaction.old_app) {
            return Err("la app vieja sigue viva".to_owned());
        }
        if inspect_sides(transaction) != Sides::NotSwapped {
            return Err("los lados no están listos para el intercambio".to_owned());
        }
        let limit = Instant::now() + LOCK_WAIT;
        let lock = loop {
            match self.lock()? {
                Some(lock) => break lock,
                None if Instant::now() < limit => pause(50),
                None => return Err("otro proceso controla el intercambio".to_owned()),
            }
        };
        let current = self.read();
        let Some(current) = current.filter(|current| current.phase == Phase::SwapIntent) else {
            return Ok(None);
        };
        if same_process(&current.old_app) {
            return Err("la app vieja volvió a estar viva".to_owned());
        }
        if inspect_sides(&current) != Sides::NotSwapped {
            return Err("los lados cambiaron antes del intercambio".to_owned());
        }
        let helper = self.helper(&current);
        if !self.helper_verified(&helper) {
            return Err("el agenthub-swap ya no coincide con el verificado".to_owned());
        }
        if !self.reopened(&current).is_empty() {
            return Ok(None);
        }
        run_helper(
            &helper,
            &current.paths.installed,
            &current.paths.incoming,
            &lock,
        )?;
        fsync_path(journal::parent(Path::new(&current.paths.installed)))
            .map_err(|error| error.to_string())?;
        if inspect_sides(&current) != Sides::Swapped {
            return Err("el helper no dejó las versiones en los lados esperados".to_owned());
        }
        let swapped = self.advance(Phase::Swapped, Patch::default())?;
        // One that started while the helper did has the code of a version that is no longer there.
        // The new one takes its place, and opens as the person asked.
        let reopened = self.reopened(&swapped);
        let arguments: &[&str] = if reopened.is_empty() {
            &SILENT
        } else {
            self.log("la app se volvió a abrir durante el intercambio; se cierra y se abre la versión nueva");
            end(&reopened, REOPENED_GRACE);
            &[]
        };
        drop(lock);
        let identity = self.launch(&swapped, arguments)?;
        self.launched(identity).map(Some)
    }

    /// Stops the new app without touching other processes; `false` when something could not be
    /// confirmed.
    fn stop_new_app(&self, transaction: &Transaction, not_before: i64) -> Result<bool, String> {
        let installed = Path::new(&transaction.paths.installed);
        let mut victims: Vec<Identity> = Vec::new();
        if let Some(new_app) = &transaction.new_app
            && same_process(new_app)
            && executable_under(executable_of(new_app.pid).as_deref(), installed)
        {
            victims.push(new_app.clone());
        }
        // It may have started without registering: what runs from the installed bundle and started
        // after the exchange. What is older belongs to the old version.
        for process in list_processes().map_err(|error| error.to_string())? {
            if executable_under(Some(&process.executable), installed)
                && ps_time(&process.start).is_some_and(|at| at >= not_before)
            {
                victims.retain(|victim| victim.pid != process.pid);
                victims.push(Identity {
                    pid: process.pid,
                    start: process.start,
                });
            }
        }
        victims.retain(|victim| victim.pid != self.me.pid);
        if victims.is_empty() {
            return Ok(true);
        }
        let count = victims.len();
        self.log(&format!(
            "se detienen {count} proceso(s) de la versión nueva"
        ));
        Ok(end(&victims, STOP_GRACE))
    }

    /// After admission the new app drains its core by itself: it is only asked and watched.
    fn wait_for_drain(
        &self,
        transaction: &Transaction,
        new_app: &Identity,
    ) -> Result<bool, String> {
        let request = object([
            ("transaction_id", text(&transaction.id)),
            ("version", text(&transaction.to.version)),
            ("requested_at", text(&journal::now_iso())),
        ]);
        let file = rollback_request_file(&self.args.update_dir, &transaction.id);
        journal::write_json_durable(&file, &request).map_err(|error| error.to_string())?;
        let deadline = Instant::now() + self.args.old_exit;
        while same_process(new_app) && Instant::now() < deadline {
            pause(500);
        }
        if same_process(new_app) {
            return Ok(false);
        }
        let ready = rollback_ready_file(&self.args.update_dir, &transaction.id);
        let Ok(ready) = read_json(&ready) else {
            return Ok(false);
        };
        let pid_of = |value: &JsValue| {
            let pid = integer_at(value, "pid")?;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            (pid >= 0.0 && pid <= f64::from(u32::MAX)).then_some(pid as u32)
        };
        let app_matches = string_at(&ready, "transaction_id").as_deref() == Some(&transaction.id)
            && string_at(&ready, "version").as_deref() == Some(&transaction.to.version)
            && ready.get("app").is_some_and(|app| {
                pid_of(app) == Some(new_app.pid)
                    && string_at(app, "start").as_deref() == Some(&new_app.start)
            });
        let core_gone = ready.get("core").is_some_and(|core| {
            let (Some(pid), Some(start)) = (pid_of(core), string_at(core, "start")) else {
                return false;
            };
            !same_process(&Identity { pid, start })
        });
        Ok(app_matches && core_gone)
    }

    /// Opens the restored app once and waits for it to write `started-<id>.json` with its pid,
    /// start time and the old version. Being born is not enough: the single instance may end it.
    fn relaunch_and_confirm(&self, transaction: &Transaction) -> bool {
        let Ok(identity) = self.launch(transaction, &SILENT) else {
            return false;
        };
        let deadline = Instant::now() + self.args.relaunch_confirm;
        while Instant::now() < deadline {
            let marker = read_json(&started_file(&self.args.update_dir, &transaction.id))
                .ok()
                .and_then(|raw| Started::parse(&raw));
            let alive = same_process(&identity);
            let confirmed = marker.is_some_and(|marker| {
                marker.id == transaction.id
                    && marker.version == transaction.from.version
                    && marker.app == identity
            });
            if confirmed && alive {
                return true;
            }
            if !alive {
                self.log("la app restaurada terminó antes de escribir su marcador");
                return false;
            }
            pause(500);
        }
        false
    }

    /// Under the lock of the exchange: stops the new app, exchanges back, blacklists the version and
    /// opens the old one.
    fn take_back(
        &self,
        mut transaction: Transaction,
        helper: &Path,
        lock: SwapLock,
    ) -> Result<Outcome, String> {
        let admitted = matches!(transaction.phase, Phase::Admitting | Phase::Admitted);
        let prepared = if admitted {
            match &transaction.new_app {
                Some(new_app) => self.wait_for_drain(&transaction, new_app)?,
                None => false,
            }
        } else {
            let since = self.swap_seen_ms.unwrap_or(self.started_ms);
            self.stop_new_app(&transaction, since - SWAP_START_TOLERANCE_MS)?
        };
        if !prepared {
            return Ok(self.ambiguous(if admitted {
                "la app nueva no completó el drenaje para rollback"
            } else {
                "no se pudo detener con certeza la app nueva"
            }));
        }
        transaction = match self.read().filter(|current| current.phase.after_swap()) {
            Some(current) => current,
            None => return Ok(self.unmarked("la transacción cambió antes del rollback")),
        };
        let new_alive = transaction.new_app.as_ref().is_some_and(same_process);
        if same_process(&transaction.old_app) || new_alive {
            return Ok(self.ambiguous("una app registrada sigue viva antes del rollback"));
        }
        if inspect_sides(&transaction) != Sides::Swapped {
            return Ok(self.ambiguous("los lados cambiaron antes del rollback"));
        }
        if !self.helper_verified(helper) {
            return Ok(self.ambiguous("el agenthub-swap cambió antes del rollback"));
        }
        let paths = transaction.paths.clone();
        run_helper(helper, &paths.installed, &paths.incoming, &lock)?;
        let installed = Path::new(&paths.installed);
        fsync_path(journal::parent(installed)).map_err(|error| error.to_string())?;
        let restored = bundle_version(installed);
        let replaced = bundle_version(Path::new(&paths.incoming));
        if restored.as_ref() != Some(&transaction.from.version)
            || replaced.as_ref() != Some(&transaction.to.version)
        {
            return Ok(self.ambiguous("tras el intercambio las versiones no son las esperadas"));
        }
        // The blacklist first, without rebuilding the state; then the journal.
        let recorded = add_to_blacklist(
            &self.args.update_dir,
            &transaction.to.version,
            &transaction.to.digest,
            &transaction.id,
        )
        .map_err(|error| error.to_string())?;
        if recorded == Recorded::Sidecar {
            self.log(
                "state.json no se pudo leer con certeza; la lista negra quedó en un archivo aparte y el estado intacto",
            );
        }
        drop(lock);
        let (to, from) = (&transaction.to.version, &transaction.from.version);
        if self.relaunch_and_confirm(&transaction) {
            self.log(&format!(
                "v{to} añadida a la lista negra; v{from} reabierta y en marcha"
            ));
            clear_transaction_files(&self.args.update_dir, &transaction.id)
                .map_err(|error| error.to_string())?;
            return Ok(Outcome::RolledBack);
        }
        let id = &transaction.id;
        Ok(self.ambiguous(&format!(
            "v{from} no confirmó que quedó en marcha tras reabrirla (sin started-{id}.json); se conserva la evidencia"
        )))
    }

    fn watch(&mut self, first: &Transaction) -> Result<Outcome, String> {
        let installed = first.paths.installed.clone();
        let mut transaction = match self.observe(&installed)? {
            Ok(transaction) => transaction,
            Err(outcome) => return Ok(outcome),
        };
        let mut failure = None;
        if transaction.phase == Phase::SwapIntent {
            let mut sides = inspect_sides(&transaction);
            for _ in 0..6 {
                if sides != Sides::Unknown {
                    break;
                }
                pause(500);
                sides = inspect_sides(&transaction);
            }
            match sides {
                Sides::Unknown => {
                    return Ok(self.ambiguous(
                        "las versiones de las dos rutas no permiten saber cómo quedó el intercambio",
                    ));
                }
                Sides::Swapped => {
                    transaction = self.advance(Phase::Swapped, Patch::default())?;
                }
                Sides::NotSwapped => match self.forward(&transaction) {
                    Ok(Some(launched)) => transaction = launched,
                    Ok(None) => return self.watch(first),
                    Err(error) => {
                        let reason = format!("falló el intercambio hacia adelante ({error})");
                        let Some(latest) = self.read() else {
                            return Ok(self.unmarked(&reason));
                        };
                        transaction = latest;
                        if transaction.phase == Phase::SwapIntent {
                            if inspect_sides(&transaction) != Sides::Swapped {
                                return Ok(self.ambiguous(&reason));
                            }
                            transaction = self.advance(Phase::Swapped, Patch::default())?;
                        }
                        failure = Some(error);
                    }
                },
            }
        }
        if transaction.phase == Phase::Swapped && failure.is_none() {
            match self
                .launch(&transaction, &SILENT)
                .and_then(|identity| self.launched(identity))
            {
                Ok(launched) => transaction = launched,
                Err(error) => failure = Some(error),
            }
        }
        self.await_health(transaction, failure)
    }

    fn await_health(
        &self,
        transaction: Transaction,
        failure: Option<String>,
    ) -> Result<Outcome, String> {
        let dir = &self.args.update_dir;
        let timeout = if failure.is_some() {
            Duration::ZERO
        } else {
            self.args.timeout
        };
        let deadline = Instant::now() + timeout;
        let mut reason = match &failure {
            Some(error) => format!("no pudo iniciar ({error})"),
            None => "no confirmó salud a tiempo".to_owned(),
        };
        let mut gone_at: Option<Instant> = None;
        while Instant::now() < deadline {
            match settled(dir, &self.args.transaction) {
                Settled::Healthy => {
                    self.log("versión nueva confirmada");
                    return Ok(Outcome::Healthy);
                }
                Settled::Ambiguous if self.closed(&transaction) => {
                    self.log("versión nueva confirmada");
                    return Ok(Outcome::Healthy);
                }
                Settled::Ambiguous => {
                    return Ok(self.unmarked("el journal dejó de ser válido durante la espera"));
                }
                Settled::Pending => {}
            }
            let current = self.read();
            if current
                .as_ref()
                .is_some_and(|current| current.phase == Phase::RolledBack)
            {
                return Ok(Outcome::RolledBack);
            }
            // A new app that registered and ended does not need the whole deadline: while the core
            // is down the agents have no MCP.
            let new_app = current.and_then(|current| current.new_app);
            if new_app.is_some_and(|new_app| !same_process(&new_app)) {
                let since = *gone_at.get_or_insert_with(Instant::now);
                if since.elapsed() > NEW_APP_GONE_GRACE {
                    "terminó sin confirmar salud".clone_into(&mut reason);
                    break;
                }
            } else {
                gone_at = None;
            }
            pause(1_000);
        }
        if settled(dir, &self.args.transaction) == Settled::Healthy {
            return Ok(Outcome::Healthy);
        }
        if transaction.crosses_memory_upgrade() {
            self.log(
                "La actualización de la memoria requiere reintentar con la versión nueva. Se conserva la transacción.",
            );
            return Ok(Outcome::Aborted);
        }
        let (to, from) = (&transaction.to.version, &transaction.from.version);
        self.log(&format!("v{to} {reason}; se restaura v{from}"));
        let Some(latest) = self.read() else {
            return Ok(self.unmarked("el journal no es utilizable para el rollback"));
        };
        if !latest.phase.after_swap() {
            let phase = latest.phase.name();
            return Ok(self.ambiguous(&format!("fase {phase} inesperada para un rollback")));
        }
        if inspect_sides(&latest) != Sides::Swapped {
            return Ok(self.ambiguous("las versiones instalada y de respaldo no son las esperadas"));
        }
        let helper = self.helper(&latest);
        if !self.helper_verified(&helper) {
            return Ok(self.ambiguous("el agenthub-swap ya no coincide con el verificado"));
        }
        // With the exact old app alive there is no exchange nor start: it holds the single instance
        // and the port.
        if same_process(&latest.old_app) {
            return Ok(self.ambiguous(
                "la app vieja volvió a estar viva antes del rollback; no se toca nada",
            ));
        }
        let Some(lock) = self.lock()? else {
            return Ok(self.unmarked("otro proceso está deshaciendo el intercambio"));
        };
        Ok(self
            .take_back(latest, &helper, lock)
            .unwrap_or_else(|error| {
                self.log(&format!(
                    "no se pudo restaurar la versión anterior: {error}; no se borró nada"
                ));
                Outcome::Failed
            }))
    }
}

/// Watches one transaction until it has an end.
pub fn run(args: &Args) -> Result<Outcome, String> {
    let first = read_transaction(&args.update_dir)
        .found()
        .filter(|first| first.id == args.transaction);
    let Some(first) = first else {
        let reason = "el journal falta, está corrupto o es de otra transacción";
        return Ok(ambiguous(args, reason, false));
    };
    if let Err(error) = first.validate_layout(&args.state_dir) {
        return Ok(ambiguous(
            args,
            &format!("rutas inesperadas ({error})"),
            true,
        ));
    }
    let pid = std::process::id();
    let Some(start) = start_time_of(pid) else {
        return Ok(ambiguous(
            args,
            "no se pudo leer la identidad propia",
            false,
        ));
    };
    let ready = object([
        ("transaction_id", text(&args.transaction)),
        ("pid", JsValue::Number(f64::from(pid))),
        ("start", text(&start)),
    ]);
    journal::write_json_durable(&ready_file(&args.update_dir, &args.transaction), &ready)
        .map_err(|error| error.to_string())?;
    let (from, to) = (&first.from.version, &first.to.version);
    let seconds = (args.timeout.as_millis() + 500) / 1000;
    log(
        args,
        &format!("listo (v{from} → v{to}); plazo de salud {seconds} s"),
    );
    let mut watch = Watch {
        args,
        me: Identity { pid, start },
        started_ms: journal::now_ms(),
        swap_seen_ms: None,
    };
    watch.watch(&first)
}

pub struct Prepare<'a> {
    pub state_dir: &'a str,
    pub update_dir: &'a Path,
    pub transaction: &'a Transaction,
    /// `Contents/Resources/bin` of the app that runs. After an update from 1.0.x its watchdog is the
    /// only one: the copy of that runtime has none that runs by itself.
    pub own: Option<&'a Path>,
    pub timeout: Duration,
    pub log: &'a Path,
    pub executable_name: &'a str,
    pub old_exit: Option<Duration>,
    pub relaunch_confirm: Option<Duration>,
    /// Shorter than the real one only in tests.
    pub ready_wait: Option<Duration>,
}

/// Copies the watchdog of the version in force, before the exchange, starts it and waits for its
/// ready marker. When it fails there is nothing to take back.
pub fn prepare(options: &Prepare<'_>) -> Result<Identity, String> {
    let transaction = options.transaction;
    let update_dir = options.update_dir;
    transaction.validate_layout(options.state_dir)?;
    let bin = Path::new(&transaction.paths.runtime_old).join("Contents/Resources/bin");
    let source = [Some(bin.as_path()), options.own]
        .into_iter()
        .flatten()
        .map(|folder| folder.join(BINARY))
        .find(|source| source.is_file())
        .ok_or_else(|| format!("el runtime anterior no trae {BINARY}"))?;
    let words = |error: io::Error| error.to_string();
    let private = |folder: &Path| {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)
    };
    private(update_dir).map_err(words)?;
    let copies = watchdog_dir(update_dir, &transaction.id);
    journal::remove_durable(&copies).map_err(words)?;
    private(&copies).map_err(words)?;
    let copy = copies.join(BINARY);
    fs::copy(&source, &copy).map_err(words)?;
    if sha256_file(&copy).map_err(words)? != sha256_file(&source).map_err(words)? {
        return Err(format!("la copia de {BINARY} no coincide con el original"));
    }
    fsync_path(&copy).map_err(words)?;
    fsync_path(&copies).map_err(words)?;
    fsync_path(update_dir).map_err(words)?;
    let helper = sha256_file(&bin.join(HELPER)).map_err(words)?;
    let ready = ready_file(update_dir, &transaction.id);
    journal::remove_durable(&ready).map_err(words)?;
    let mut command = Command::new(&copy);
    command
        .arg("--update-dir")
        .arg(update_dir)
        .args(["--state-dir", options.state_dir])
        .args(["--tx", &transaction.id])
        .args(["--timeout-ms", &options.timeout.as_millis().to_string()])
        .arg("--log")
        .arg(options.log)
        .args(["--executable-name", options.executable_name])
        .args(["--helper-sha256", &helper]);
    for (flag, value) in [
        ("--old-exit-ms", options.old_exit),
        ("--relaunch-confirm-ms", options.relaunch_confirm),
    ] {
        if let Some(value) = value {
            command.args([flag, &value.as_millis().to_string()]);
        }
    }
    let pid = detached(command).map_err(words)?;
    // It is ready only once it validated the journal and wrote its marker.
    let deadline = Instant::now() + options.ready_wait.unwrap_or(READY_WAIT);
    loop {
        if let Ok(found) = read_json(&ready)
            && integer_at(&found, "pid") == Some(f64::from(pid))
            && string_at(&found, "transaction_id").as_deref() == Some(&transaction.id)
            && let Some(start) = string_at(&found, "start")
            && start_time_of(pid).as_ref() == Some(&start)
        {
            return Ok(Identity { pid, start });
        }
        if start_time_of(pid).is_none() {
            return Err("el vigía terminó antes de quedar listo".to_owned());
        }
        if Instant::now() > deadline {
            let _ = kill_tree(pid, Signal::Terminate);
            return Err("el vigía no confirmó que está listo".to_owned());
        }
        pause(100);
    }
}
