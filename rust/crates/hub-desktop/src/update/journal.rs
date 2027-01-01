//! The durable primitives of the journal, the two sides of an exchange,
//! the blacklist and the lock of the exchange. The app and the watchdog use them; what they read and
//! write is synchronous, as the order of the writes is the contract.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hub_js::JsValue;
use sha2::{Digest as _, Sha256};

use super::contract::{
    Blacklisted, Identity, Phase, Transaction, incoming_prefix, is_hex64, is_semver,
    parse_blacklist, string_at, text,
};

#[derive(Debug)]
pub enum Journal {
    Missing,
    Corrupt(String),
    Found(Box<Transaction>),
}

impl Journal {
    pub fn found(self) -> Option<Transaction> {
        match self {
            Self::Found(transaction) => Some(*transaction),
            _ => None,
        }
    }
}

/// How the name of a damaged journal that was set aside starts.
const DAMAGED: &str = "transaction.json.danado-";

fn damaged_copies(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(DAMAGED))
        .map(|entry| entry.path())
        .collect()
}

/// More than any transaction lasts.
const DAMAGED_MATTERS: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether a damaged journal may still be of a transaction in course: until then no cleanup removes
/// a bundle, as what it knew of them is unread.
pub fn has_damaged_copy(dir: &Path) -> bool {
    damaged_copies(dir).iter().any(|copy| {
        // Renaming it kept the time of its last write.
        let written = fs::metadata(copy).and_then(|found| found.modified());
        written.map_or(true, |at| {
            at.elapsed().is_ok_and(|ago| ago < DAMAGED_MATTERS)
        })
    })
}

/// Renames the journal, keeping only this copy of a damaged one.
pub fn set_journal_aside(dir: &Path) -> io::Result<PathBuf> {
    let stamp = now_iso().replace([':', '.'], "-");
    let copy = dir.join(format!("{DAMAGED}{stamp}"));
    let older = damaged_copies(dir);
    fs::rename(journal_file(dir), &copy)?;
    for old in older.iter().filter(|old| **old != copy) {
        // Only files: a folder in the place of the journal stays.
        let _ = fs::remove_file(old);
    }
    Ok(copy)
}

pub fn journal_file(dir: &Path) -> PathBuf {
    dir.join("transaction.json")
}

fn marked(dir: &Path, name: &str, id: &str) -> PathBuf {
    dir.join(format!("{name}-{id}.json"))
}

pub fn started_file(dir: &Path, id: &str) -> PathBuf {
    marked(dir, "started", id)
}

pub fn healthy_file(dir: &Path, id: &str) -> PathBuf {
    marked(dir, "healthy", id)
}

pub fn ready_file(dir: &Path, id: &str) -> PathBuf {
    marked(dir, "watchdog-ready", id)
}

pub fn rollback_request_file(dir: &Path, id: &str) -> PathBuf {
    marked(dir, "rollback-request", id)
}

pub fn rollback_ready_file(dir: &Path, id: &str) -> PathBuf {
    marked(dir, "rollback-ready", id)
}

/// Folder with the copy of the watchdog of 1.0.x for a transaction.
pub fn watchdog_dir(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("watchdog-{id}"))
}

pub fn sidecar_file(dir: &Path, id: &str) -> PathBuf {
    marked(dir, "blacklist", id)
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(0))
}

/// `new Date().toISOString()`.
pub fn now_iso() -> String {
    hub_js::iso_string(now_ms()).unwrap_or_default()
}

/// The folder of a path, for the calls that make a change in it durable.
pub fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub fn fsync_path(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    if path.is_dir() {
        // A folder cannot be flushed there; the rename is the point of durability.
        return Ok(());
    }
    fs::File::open(path)?.sync_all()
}

fn random_suffix() -> io::Result<String> {
    let mut bytes = [0; 4];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Writes through `temp`, which stays private to the owner, renames and flushes the folder.
pub fn write_through(path: &Path, temp: &Path, value: &JsValue) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(temp)?;
    file.write_all(hub_js::stringify(value).as_bytes())?;
    file.sync_all()?;
    drop(file);
    if let Err(error) = fs::rename(temp, path) {
        let _ = fs::remove_file(temp);
        return Err(error);
    }
    fsync_path(parent(path))
}

pub fn write_json_durable(path: &Path, value: &JsValue) -> io::Result<()> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".tmp-{}-{}", std::process::id(), random_suffix()?));
    write_through(path, Path::new(&temp), value)
}

/// `rm -rf`: what is not there is already removed.
pub fn remove(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

pub fn remove_durable(path: &Path) -> io::Result<()> {
    remove(path)?;
    fsync_path(parent(path))
}

/// `Err` with `missing` when there is no file; else it cannot be read or is not JSON.
pub fn read_json(path: &Path) -> Result<JsValue, Unread> {
    let raw = fs::read(path).map_err(|error| Unread {
        missing: error.kind() == io::ErrorKind::NotFound,
    })?;
    hub_js::parse(&String::from_utf8_lossy(&raw)).map_err(|_| Unread { missing: false })
}

#[derive(Clone, Copy, Debug)]
pub struct Unread {
    pub missing: bool,
}

pub fn read_transaction(dir: &Path) -> Journal {
    match read_json(&journal_file(dir)) {
        Err(Unread { missing: true }) => Journal::Missing,
        Err(_) => Journal::Corrupt("ilegible o no es JSON".to_owned()),
        Ok(value) => match Transaction::parse(&value) {
            Ok(transaction) => Journal::Found(Box::new(transaction)),
            Err(reason) => Journal::Corrupt(reason),
        },
    }
}

/// The processes that an advance records; what is `None` stays as it was.
#[derive(Clone, Debug, Default)]
pub struct Patch {
    pub new_app: Option<Option<Identity>>,
    pub watchdog: Option<Option<Identity>>,
}

/// Moves the phase durably. The sequence never goes back, and a terminal phase is not overwritten
/// by another. Returns what was written.
pub fn advance_phase(
    dir: &Path,
    id: &str,
    phase: Phase,
    patch: Patch,
) -> Result<Transaction, String> {
    let mut transaction = read_transaction(dir)
        .found()
        .filter(|transaction| transaction.id == id)
        .ok_or_else(|| "el journal no corresponde a esta transacción".to_owned())?;
    let from = transaction.phase;
    if !from.can_advance(phase) {
        return Err(format!(
            "la fase no puede pasar de {} a {}",
            from.name(),
            phase.name()
        ));
    }
    transaction.phase = phase;
    if let Some(new_app) = patch.new_app {
        transaction.new_app = new_app;
    }
    if let Some(watchdog) = patch.watchdog {
        transaction.watchdog = watchdog;
    }
    transaction.updated_at = now_iso();
    write_json_durable(&journal_file(dir), &transaction.to_js())
        .map_err(|error| error.to_string())?;
    Ok(transaction)
}

/// Gives its place in the sequence back to a transaction left without an outcome, once both bundles
/// prove that the exchange was made. What the watchdog of then asked for is dropped.
pub fn reopen_exchanged(dir: &Path, id: &str) -> Result<(), String> {
    let mut transaction = read_transaction(dir)
        .found()
        .filter(|found| found.id == id && found.phase == Phase::Ambiguous)
        .ok_or_else(|| "el journal no corresponde a una transacción sin resolver".to_owned())?;
    transaction.phase = Phase::Swapped;
    transaction.new_app = None;
    transaction.updated_at = now_iso();
    [rollback_request_file(dir, id), rollback_ready_file(dir, id)]
        .iter()
        .try_for_each(|file| remove_durable(file))
        .and_then(|()| write_json_durable(&journal_file(dir), &transaction.to_js()))
        .map_err(|error| error.to_string())
}

/// Removes the journal, the markers, the copy of the watchdog and the sidecar of a transaction. The
/// journal goes last.
pub fn clear_transaction_files(dir: &Path, id: &str) -> io::Result<()> {
    [
        started_file(dir, id),
        healthy_file(dir, id),
        ready_file(dir, id),
        rollback_request_file(dir, id),
        rollback_ready_file(dir, id),
        watchdog_dir(dir, id),
        sidecar_file(dir, id),
        journal_file(dir),
    ]
    .iter()
    .try_for_each(|file| remove_durable(file))
}

/// Held by whoever may invoke the helper of the exchange, so two exchanges back never chain and
/// leave the new version installed again. It ends with the process or when dropped.
#[derive(Debug)]
pub struct SwapLock {
    pub file: fs::File,
    pub path: PathBuf,
}

/// `None` when another live process holds it, and outside macOS.
#[cfg(target_os = "macos")]
pub fn acquire_swap_lock(dir: &Path, owner: &Identity) -> io::Result<Option<SwapLock>> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let path = dir.join("swap-back.lock");
    let opened = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_EXLOCK)
        .open(&path);
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        Err(error) => return Err(error),
    };
    let found = file.metadata()?;
    if !found.is_file() || found.nlink() != 1 {
        return Err(io::Error::other(
            "el lock de intercambio no es un archivo privado",
        ));
    }
    file.set_len(0)?;
    file.write_all(hub_js::stringify(&owner.to_js()).as_bytes())?;
    file.sync_all()?;
    fsync_path(dir)?;
    Ok(Some(SwapLock { file, path }))
}

#[cfg(not(target_os = "macos"))]
pub fn acquire_swap_lock(_dir: &Path, _owner: &Identity) -> io::Result<Option<SwapLock>> {
    Ok(None)
}

/// `CFBundleShortVersionString` of a bundle.
pub fn bundle_version(app: &Path) -> Option<String> {
    let output = Command::new("/usr/bin/plutil")
        .args([
            "-extract",
            "CFBundleShortVersionString",
            "raw",
            "-o",
            "-",
            "--",
        ])
        .arg(app.join("Contents").join("Info.plist"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!version.is_empty()).then_some(version)
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut chunk = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        hash.update(&chunk[..read]);
    }
}

/// On which side each version was left by an exchange that may have been interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sides {
    NotSwapped,
    Swapped,
    Unknown,
}

pub fn inspect_sides(transaction: &Transaction) -> Sides {
    let installed = bundle_version(Path::new(&transaction.paths.installed));
    let incoming = Path::new(&transaction.paths.incoming);
    let incoming = incoming
        .exists()
        .then(|| bundle_version(incoming))
        .flatten();
    let is = |found: &Option<String>, version: &str| found.as_deref() == Some(version);
    let (from, to) = (&transaction.from.version, &transaction.to.version);
    if is(&installed, from) && is(&incoming, to) {
        Sides::NotSwapped
    } else if is(&installed, to) && is(&incoming, from) {
        Sides::Swapped
    } else {
        Sides::Unknown
    }
}

/// Also true when the folder cannot be listed.
pub fn has_incoming_remnants(installed: &str) -> bool {
    let prefix = incoming_prefix(installed);
    let folder = super::contract::dir_name(installed);
    fs::read_dir(folder).map_or(true, |mut entries| {
        entries.any(|entry| {
            entry.map_or(true, |entry| {
                entry.file_name().to_string_lossy().starts_with(&prefix)
            })
        })
    })
}

/// Where an entry of the blacklist was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recorded {
    State,
    Sidecar,
}

/// Adds the entry to `state.json` keeping everything else. A state that is missing, unreadable or
/// with another shape is not rebuilt: the entry stays in `blacklist-<id>.json`.
pub fn add_to_blacklist(dir: &Path, version: &str, digest: &str, id: &str) -> io::Result<Recorded> {
    let sidecar = || {
        let value = super::contract::object([
            ("transaction_id", text(id)),
            ("version", text(version)),
            ("digest", text(digest)),
        ]);
        write_json_durable(&sidecar_file(dir, id), &value).map(|()| Recorded::Sidecar)
    };
    let state = dir.join("state.json");
    let Ok(JsValue::Object(mut entries)) = read_json(&state) else {
        return sidecar();
    };
    let found = entries
        .iter()
        .position(|(key, _)| key.to_utf8().as_deref() == Some("blacklist"));
    let Some(mut list) = parse_blacklist(found.map(|at| &entries[at].1)) else {
        return sidecar();
    };
    let known = list.iter().any(|item| {
        item.version == version && item.digest.as_deref().is_none_or(|found| found == digest)
    });
    if known {
        return Ok(Recorded::State);
    }
    list.push(Blacklisted {
        version: version.to_owned(),
        digest: Some(digest.to_owned()),
    });
    let list = JsValue::Array(list.iter().map(Blacklisted::to_js).collect());
    match found {
        Some(at) => entries[at].1 = list,
        None => entries.push(("blacklist".into(), list)),
    }
    write_json_durable(&state, &JsValue::Object(entries))?;
    Ok(Recorded::State)
}

fn is_sidecar_name(name: &str) -> bool {
    name.strip_prefix("blacklist-")
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|id| {
            (4..=64).contains(&id.len())
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

/// Brings the pending sidecars into the state when it is readable. Returns the ones that are still
/// out: while there is one, whoever decides what to download takes its version as blocked.
pub fn merge_sidecars(dir: &Path) -> io::Result<Vec<Blacklisted>> {
    let mut pending = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(pending);
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_sidecar_name(name))
        .collect();
    names.sort_unstable();
    for name in names {
        let Ok(value) = read_json(&dir.join(&name)) else {
            continue;
        };
        let (Some(id), Some(version), Some(digest)) = (
            string_at(&value, "transaction_id"),
            string_at(&value, "version").filter(|version| is_semver(version)),
            string_at(&value, "digest").filter(|digest| is_hex64(digest)),
        ) else {
            continue;
        };
        match add_to_blacklist(dir, &version, &digest, &id)? {
            Recorded::State => remove_durable(&dir.join(&name))?,
            Recorded::Sidecar => pending.push(Blacklisted {
                version,
                digest: Some(digest),
            }),
        }
    }
    Ok(pending)
}
