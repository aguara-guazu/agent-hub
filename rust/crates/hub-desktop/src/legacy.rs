//! What 1.0.x, the Electron app, has in the data folder: the lock of an instance that runs, what
//! its page chose and, once this one is confirmed, what Chromium and Node left.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

/// What the interface of 1.0.x kept only in its page, with the values it writes. The session token
/// is not taken.
const CHOICES: [(&str, [&str; 2]); 2] = [
    ("agenthub.language", ["es", "en"]),
    ("agenthub.theme", ["dark", "light"]),
];
/// The copy of those choices: it is taken once, and while it is missing the state of Chromium stays.
const KEPT: &str = "interface-preferences.json";

/// The choices of the page by their key of `localStorage`.
pub type Choices = BTreeMap<String, String>;

/// The caches of Chromium.
const CACHES: [&str; 7] = [
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "blob_storage",
];
/// The other folders of Chromium, and the compile cache that 1.0.x gave to Node.
const FOLDERS: [&str; 4] = [
    "Local Storage",
    "Session Storage",
    "Shared Dictionary",
    "compile-cache",
];
/// The files of Chromium. `Local State` goes last: without it nothing here is taken as its own.
const FILES: [&str; 10] = [
    "Cookies",
    "Cookies-journal",
    "DIPS",
    "Network Persistent State",
    "Preferences",
    "Trust Tokens",
    "Trust Tokens-journal",
    "declarative_performance_observer.db",
    "declarative_performance_observer.db-journal",
    "Local State",
];

/// Whether the Electron app runs over this folder. The lock is Chromium's
/// (`process_singleton_posix.cc`): a link `SingletonLock -> <host>-<pid>` beside the link
/// `SingletonSocket`. `executable` is that of this app, which keeps the name of the 1.0.x one.
#[cfg(unix)]
pub fn running(state_dir: &Path, executable: &Path) -> bool {
    let Ok(lock) = fs::read_link(state_dir.join("SingletonLock")) else {
        return false;
    };
    // Connecting sends nothing, so the instance that listens does not take it as a second start.
    let listening = fs::read_link(state_dir.join("SingletonSocket"))
        .is_ok_and(|socket| std::os::unix::net::UnixStream::connect(socket).is_ok());
    listening || holds(&lock.to_string_lossy(), executable)
}

/// The lock alone, for a socket that a cleaning of temporary files removed: its process is of
/// this computer, alive and runs a program of the same name.
#[cfg(unix)]
fn holds(lock: &str, executable: &Path) -> bool {
    let Some((host, pid)) = lock.rsplit_once('-') else {
        return false;
    };
    let Ok(pid) = pid.parse::<u32>() else {
        return false;
    };
    host == hub_gateway::platform::host_name()
        && pid != std::process::id()
        && crate::update::watchdog::executable_of(pid)
            .is_some_and(|found| Path::new(&found).file_name() == executable.file_name())
}

/// Whether the Electron app runs over this folder. It holds `lockfile` sharing only the reading
/// (`process_singleton_win.cc`), so opening it to write is refused while it lives.
#[cfg(windows)]
pub fn running(state_dir: &Path, _executable: &Path) -> bool {
    const SHARING_VIOLATION: i32 = 32;
    fs::OpenOptions::new()
        .write(true)
        .open(state_dir.join("lockfile"))
        .is_err_and(|error| error.raw_os_error() == Some(SHARING_VIOLATION))
}

fn kind(path: &Path) -> io::Result<fs::FileType> {
    fs::symlink_metadata(path).map(|found| found.file_type())
}

/// Whether Electron used the folder: it writes its `Local State` there.
fn of_electron(state_dir: &Path) -> bool {
    kind(&state_dir.join("Local State")).is_ok_and(|found| found.is_file())
}

/// Removes what 1.0.x left in the folder and gives the names: the caches and, once the choices of
/// its page are copied, the rest of Chromium. Only these names, and a link is never followed.
pub fn remove_leftovers(state_dir: &Path) -> io::Result<Vec<&'static str>> {
    let mut removed = Vec::new();
    if !of_electron(state_dir) {
        return Ok(removed);
    }
    let copied = kind(&state_dir.join(KEPT)).is_ok_and(|found| found.is_file());
    let folders: &[&str] = if copied { &FOLDERS } else { &[] };
    for name in CACHES.iter().chain(folders) {
        let path = state_dir.join(name);
        if kind(&path).is_ok_and(|found| found.is_dir()) {
            fs::remove_dir_all(&path)?;
            removed.push(*name);
        }
    }
    let files: &[&'static str] = if copied { &FILES } else { &[] };
    for name in files {
        let path = state_dir.join(name);
        if kind(&path).is_ok_and(|found| found.is_file()) {
            fs::remove_file(&path)?;
            removed.push(*name);
        }
    }
    Ok(removed)
}

/// The choices in the Local Storage of 1.0.x, of the loopback origin that was written last: the
/// page changes of origin when the port does.
fn read_choices(state_dir: &Path) -> io::Result<Choices> {
    let folder = state_dir.join("Local Storage/leveldb");
    if !kind(&folder).is_ok_and(|found| found.is_dir()) {
        return Ok(Choices::new());
    }
    // `_<origin>\0<encoding><name>`, as Chromium keys the Local Storage.
    const PREFIX: &[u8] = b"_http://127.0.0.1:";
    let latest = crate::leveldb::read(&folder, &|key| key.starts_with(PREFIX))?;
    let mut origins: HashMap<&[u8], u64> = HashMap::new();
    for (key, (sequence, _)) in &latest {
        if let Some(end) = key.iter().position(|byte| *byte == 0) {
            let last = origins.entry(&key[..end]).or_default();
            *last = (*last).max(*sequence);
        }
    }
    let Some((origin, _)) = origins.into_iter().max_by_key(|(_, sequence)| *sequence) else {
        return Ok(Choices::new());
    };
    let choices = CHOICES.iter().filter_map(|(name, allowed)| {
        let key = [origin, b"\0\x01", name.as_bytes()].concat();
        // Chromium marks with 1 a value kept as Latin-1, as every allowed one is.
        let value = latest.get(&key)?.1.as_deref()?.strip_prefix(&[1])?;
        let chosen = allowed.iter().find(|known| known.as_bytes() == value)?;
        Some(((*name).to_owned(), (*chosen).to_owned()))
    });
    Ok(choices.collect())
}

/// Copies the choices of the page of 1.0.x the first time that this app opens over its folder.
/// It has to run while no 1.0.x does.
pub fn keep_choices(state_dir: &Path) -> io::Result<()> {
    let kept = state_dir.join(KEPT);
    if !of_electron(state_dir) || kind(&kept).is_ok() {
        return Ok(());
    }
    let choices = serde_json::to_vec(&read_choices(state_dir)?)?;
    // Whole or missing: a copy cut in half would let the original be removed.
    let temporary = state_dir.join(format!("{KEPT}.tmp"));
    let mut file = fs::File::create(&temporary)?;
    file.write_all(&choices)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, kept)
}

/// The script that gives the page the copied choices, only once and only the ones it has not. It
/// goes before the scripts of the page and ends its statement, so another script may follow it;
/// empty when there is nothing to give.
pub fn seed_script(state_dir: &Path) -> String {
    let stored = fs::read(state_dir.join(KEPT)).unwrap_or_default();
    let mut choices: Choices = serde_json::from_slice(&stored).unwrap_or_default();
    choices.retain(|name, value| {
        CHOICES
            .iter()
            .any(|(known, allowed)| known == name && allowed.contains(&value.as_str()))
    });
    if choices.is_empty() {
        return String::new();
    }
    let choices = serde_json::json!(choices);
    // The mark stays in the page: whoever chooses the system later, which removes the key, keeps it.
    format!(
        r#"(() => {{
  try {{
    if (localStorage.getItem("agenthub.imported")) return
    for (const [key, value] of Object.entries({choices})) {{
      if (localStorage.getItem(key) === null) localStorage.setItem(key, value)
    }}
    localStorage.setItem("agenthub.imported", "1")
  }} catch {{}}
}})();
"#
    )
}
