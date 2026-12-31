//! What 1.0.x, the Electron app, has in the data folder: the lock of its single instance, what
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
/// The copy of those choices: while it is missing the state of Chromium stays.
const KEPT: &str = "interface-preferences.json";
/// Where the page of 1.0.x has them, and the name that it takes to be removed: half of it would be
/// read as other choices.
const STORAGE: &str = "Local Storage/leveldb";
const REMOVED: &str = "Local Storage/removed";

/// How the names of an import of a JSON backup start.
const IMPORT: &str = ".legacy-import-";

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
const FILES: [&str; 12] = [
    "Cookies",
    "Cookies-journal",
    "DIPS",
    "DIPS-shm",
    "DIPS-wal",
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

/// The start of the name of the folders of the socket, which only [`hold`] makes.
#[cfg(unix)]
const SOCKET_FOLDER: &str = "agenthub-singleton-";

/// Takes the single instance lock of Chromium over the folder, as `process_singleton_posix.cc`
/// makes and reads it: a 1.0.x that is opened takes this app as the instance that runs and ends.
/// `staying` answers each of those starts from its command line; `false` lets the other one go
/// on. The lock lasts as the
/// process does, and is taken only while [`running`] says that no 1.0.x has it.
#[cfg(unix)]
pub fn hold(
    state_dir: &Path,
    staying: impl Fn(&[String]) -> bool + Send + 'static,
) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, symlink};

    let lock = state_dir.join("SingletonLock");
    let socket = state_dir.join("SingletonSocket");
    let cookie = state_dir.join("SingletonCookie");
    fs::create_dir_all(state_dir)?;
    drop_socket_folder(&socket);
    // The lock goes first, as in Chromium: whoever makes it owns the rest.
    for link in [&lock, &socket, &cookie] {
        if kind(link).is_ok_and(|found| found.is_symlink()) {
            fs::remove_file(link)?;
        }
    }
    symlink(holder(), lock)?;

    // In `/tmp`, as the address of a socket takes about a hundred bytes.
    let id = uuid::Uuid::new_v4().simple().to_string();
    let (name, token) = id.split_at(16);
    let folder = Path::new("/tmp").join(format!("{SOCKET_FOLDER}{name}"));
    fs::DirBuilder::new().mode(0o700).create(&folder)?;
    let listener = std::os::unix::net::UnixListener::bind(folder.join("SingletonSocket"))?;
    // The other side connects only if both cookies say the same.
    symlink(token, folder.join("SingletonCookie"))?;
    symlink(token, cookie)?;
    symlink(folder.join("SingletonSocket"), socket)?;
    std::thread::Builder::new()
        .name("legacy-instance".to_owned())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                answer(&stream, &staying);
            }
        })?;
    Ok(())
}

/// This process, as the lock tells it.
#[cfg(unix)]
fn holder() -> String {
    let host = hub_gateway::platform::host_name();
    format!("{host}-{}", std::process::id())
}

/// Leaves what [`hold`] took before the app starts again: the new process looks at it while this
/// one is still ending.
#[cfg(unix)]
pub fn release(state_dir: &Path) {
    let lock = state_dir.join("SingletonLock");
    if fs::read_link(&lock).is_ok_and(|held| held == Path::new(&holder())) {
        let _ = fs::remove_file(lock);
    }
}

/// Removes the folder of the socket of an earlier holder, when the link says it was one.
#[cfg(unix)]
fn drop_socket_folder(link: &Path) {
    let Ok(socket) = fs::read_link(link) else {
        return;
    };
    let Some(folder) = socket.parent() else {
        return;
    };
    let ours = folder.parent() == Some(Path::new("/tmp"))
        && folder
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(SOCKET_FOLDER));
    if ours {
        // What is not there is left as it is.
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_file(folder.join("SingletonCookie"));
        let _ = fs::remove_dir(folder);
    }
}

/// Reads one start of 1.0.x, `START\0<folder>\0<arguments>`, closed on its side, and tells it
/// whether to end.
#[cfg(unix)]
fn answer(stream: &std::os::unix::net::UnixStream, staying: &impl Fn(&[String]) -> bool) {
    use std::io::{Read as _, Write as _};

    // A second start writes at once; one that does not is not waited for.
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let mut message = Vec::new();
    // [`running`] connects and sends nothing.
    if stream.take(64 << 10).read_to_end(&mut message).is_err() || !message.starts_with(b"START\0")
    {
        return;
    }
    // Electron puts how many and, after them, its own data: only the switches are looked for.
    let arguments: Vec<String> = message
        .split(|byte| *byte == 0)
        .skip(2)
        .map(|token| String::from_utf8_lossy(token).into_owned())
        .collect();
    let reply: &[u8] = if staying(&arguments) {
        b"ACK"
    } else {
        b"SHUTDOWN"
    };
    let mut stream = stream;
    // Unanswered, the other one gives up by itself.
    let _ = stream.write_all(reply);
}

fn kind(path: &Path) -> io::Result<fs::FileType> {
    fs::symlink_metadata(path).map(|found| found.file_type())
}

fn is_folder(path: &Path) -> bool {
    kind(path).is_ok_and(|found| found.is_dir())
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
        if is_folder(&path) {
            if *name == "Local Storage" {
                retire_storage(state_dir)?;
            }
            fs::remove_dir_all(&path)?;
            removed.push(*name);
        }
    }
    if copied && remove_import(&state_dir.join("memory"))? {
        removed.push(IMPORT);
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

/// Removes what an import of a JSON backup that 1.0.x did not finish left in the folder of the
/// memory: its copies of what the file has, and the journal to undo it.
fn remove_import(memory: &Path) -> io::Result<bool> {
    let mut removed = false;
    if !is_folder(memory) {
        return Ok(removed);
    }
    for entry in fs::read_dir(memory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|name| name.strip_prefix(IMPORT)) else {
            continue;
        };
        let found = entry.file_type()?;
        if rest == "journal.json" && found.is_file() {
            fs::remove_file(entry.path())?;
        } else if found.is_dir()
            && !rest.is_empty()
            && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            fs::remove_dir_all(entry.path())?;
        } else {
            continue;
        }
        removed = true;
    }
    Ok(removed)
}

fn retire_storage(state_dir: &Path) -> io::Result<()> {
    let (storage, removed) = (state_dir.join(STORAGE), state_dir.join(REMOVED));
    if !is_folder(&storage) {
        return Ok(());
    }
    if is_folder(&removed) {
        fs::remove_dir_all(&removed)?;
    }
    fs::rename(storage, removed)
}

/// The choices in the Local Storage of 1.0.x, of the loopback origin that was written last: the
/// page changes of origin when the port does.
fn read_choices(state_dir: &Path) -> io::Result<Choices> {
    let folder = state_dir.join(STORAGE);
    if !is_folder(&folder) {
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

/// Copies the choices of the page of 1.0.x while its state is there: after an update that was taken
/// back they may have changed. It has to run while no 1.0.x does.
pub fn keep_choices(state_dir: &Path) -> io::Result<()> {
    if !of_electron(state_dir) {
        return Ok(());
    }
    let kept = state_dir.join(KEPT);
    let known = fs::read(&kept).ok();
    if known.is_some() && !is_folder(&state_dir.join(STORAGE)) {
        return Ok(());
    }
    let choices = serde_json::to_vec(&read_choices(state_dir)?)?;
    if known.is_some_and(|known| known == choices) {
        return Ok(());
    }
    // Whole or missing: a copy cut in half would let the original be removed.
    let temporary = state_dir.join(format!("{KEPT}.tmp"));
    let mut file = fs::File::create(&temporary)?;
    file.write_all(&choices)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, kept)
}

/// The script that gives the page each copy of the choices once: of the first, only the ones it has
/// not; a later one is newer than the page. It goes before the scripts of the page and ends its
/// statement, so another script may follow it; empty without a copy.
pub fn seed_script(state_dir: &Path) -> String {
    let Ok(stored) = fs::read(state_dir.join(KEPT)) else {
        return String::new();
    };
    let mut choices: Choices = serde_json::from_slice(&stored).unwrap_or_default();
    choices.retain(|name, value| {
        CHOICES
            .iter()
            .any(|(known, allowed)| known == name && allowed.contains(&value.as_str()))
    });
    let choices = serde_json::json!(choices);
    let names = serde_json::json!(CHOICES.map(|(name, _)| name));
    // The mark stays in the page: whoever chooses the system later, which removes the key, keeps it.
    format!(
        r#"(() => {{
  try {{
    const choices = {choices}
    const copy = JSON.stringify(choices), taken = localStorage.getItem("agenthub.imported")
    if (taken === copy) return
    for (const key of {names}) {{
      const value = choices[key] ?? null
      if (taken === null && (value === null || localStorage.getItem(key) !== null)) continue
      if (value === null) localStorage.removeItem(key)
      else localStorage.setItem(key, value)
    }}
    localStorage.setItem("agenthub.imported", copy)
  }} catch {{}}
}})();
"#
    )
}
