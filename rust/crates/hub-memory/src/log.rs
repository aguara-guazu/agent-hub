//! The logs of the hub. What cannot be written is lost: a log never fails for its caller.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use hub_js::path::realpath_sync;
use hub_js::{JsString, JsValue, stringify};
use regress::Regex;

use crate::data::head;
use crate::redact;

/// Past this size a log becomes `<name>.1`, and the previous one `<name>.<epoch ms>`.
const SEGMENT_BYTES: u64 = 2 * 1024 * 1024;
/// Of every log of the folder. The oldest segments go first and a log in use never does.
const FOLDER_BYTES: u64 = 50 * 1024 * 1024;
const RESCAN_BYTES: u64 = 256 * 1024;
const LOCK: &str = ".agenthub-log.lock";
const MAX_WRITE: usize = 64_000;
const MAX_EVENT: usize = 4095;
const MAX_FIELDS: usize = 35;

#[derive(Debug, Default)]
struct Written {
    size: u64,
    /// Since the folder was last measured.
    unmeasured: u64,
}

#[derive(Debug)]
pub struct Log {
    folder: PathBuf,
    path: PathBuf,
    written: Mutex<Written>,
}

fn is_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|entry| entry.is_file())
}

fn size(path: &Path) -> u64 {
    let entry = fs::symlink_metadata(path).ok();
    entry
        .filter(fs::Metadata::is_file)
        .map_or(0, |entry| entry.len())
}

/// A private file, never through a link.
fn open(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let absent = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    if !is_file(path) && !fs::symlink_metadata(path).is_err_and(|error| absent(&error)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    options.open(path)
}

pub(crate) fn private_folder(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// One process at a time rotates and prunes; the others keep writing where they were.
fn lock(folder: &Path) -> Option<File> {
    let mut options = OpenOptions::new();
    let file = open(options.write(true).create(true), &folder.join(LOCK)).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// The number of a segment: `1` is the newest one.
fn segment(name: &str) -> Option<(&str, u128)> {
    let (log, number) = name.rsplit_once('.')?;
    let digits = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
    let named = log.len() > 4 && log.ends_with(".log");
    (digits && named).then(|| (log, number.parse().unwrap_or(u128::MAX)))
}

fn age(number: u128) -> u128 {
    if number == 1 { u128::MAX } else { number }
}

fn names(folder: &Path) -> Vec<String> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// The segments of a log, newest first.
fn segments(path: &Path) -> Vec<PathBuf> {
    let (Some(folder), Some(log)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let mut found: Vec<(u128, PathBuf)> = Vec::new();
    for name in names(folder) {
        if let Some((of, number)) = segment(&name)
            && log.to_str() == Some(of)
            && is_file(&folder.join(&name))
        {
            found.push((age(number), folder.join(&name)));
        }
    }
    found.sort_by_key(|(number, _)| std::cmp::Reverse(*number));
    found.into_iter().map(|(_, path)| path).collect()
}

fn prune(folder: &Path) {
    let mut total = 0;
    let mut old = Vec::new();
    for name in names(folder) {
        let (number, path) = (segment(&name), folder.join(&name));
        if number.is_none() && !name.ends_with(".log") {
            continue;
        }
        total += size(&path);
        if let Some((_, number)) = number
            && is_file(&path)
        {
            old.push((age(number), path));
        }
    }
    old.sort();
    for (_, path) in old {
        if total <= FOLDER_BYTES {
            break;
        }
        let bytes = size(&path);
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(bytes);
        }
    }
}

fn now() -> i64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
    i64::try_from(elapsed.unwrap_or_default().as_millis()).unwrap_or(i64::MAX)
}

fn stamp() -> String {
    hub_js::iso_string(now()).unwrap_or_default()
}

impl Log {
    pub fn new(path: &Path) -> Self {
        let folder = path.parent().unwrap_or(Path::new("")).to_owned();
        let name = path.file_name().unwrap_or_default();
        let real = private_folder(&folder).and_then(|()| realpath_sync(&folder));
        let folder = real.unwrap_or(folder);
        let path = folder.join(name);
        let written = Written {
            size: size(&path),
            unmeasured: 0,
        };
        Self {
            folder,
            path,
            written: Mutex::new(written),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Each line with its time and `prefix`, without credentials.
    pub fn write(&self, text: &str, prefix: &str) {
        let text = redact::diagnostics(text);
        let excess = hub_js::utf16_len(&text).saturating_sub(MAX_WRITE);
        let text = JsString::from_units(text.encode_utf16().skip(excess).collect());
        let time = stamp();
        let mut chunk = String::new();
        for line in text.to_string_lossy().split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if !hub_contracts::memory::trimmed(line).is_empty() {
                chunk += &format!("{time} {prefix}{line}\n");
            }
        }
        if !chunk.is_empty() {
            self.append(chunk.as_bytes());
        }
    }

    /// One JSON line with ids, states, causes and durations: never what a person wrote.
    pub fn event(&self, component: &str, event: &str, fields: &[(&str, JsValue)]) {
        if !is_name(component) || !is_name(event) {
            return;
        }
        let text = |value: &str| JsValue::String(value.into());
        let mut record = vec![
            (JsString::from("ts"), text(&stamp())),
            ("component".into(), text(component)),
            ("event".into(), text(event)),
        ];
        let own = record.len();
        for (key, value) in fields {
            let taken = record.iter().any(|(name, _)| *name == JsString::from(*key));
            if record.len() >= MAX_FIELDS || taken || !is_name(key) {
                continue;
            }
            let value = match value {
                JsValue::String(value) => {
                    let value = redact::diagnostics(&value.to_string_lossy());
                    JsValue::String(head(&value, 500))
                }
                JsValue::Number(number) if !number.is_finite() => continue,
                JsValue::Array(_) | JsValue::Object(_) => continue,
                value => value.clone(),
            };
            record.push(((*key).into(), value));
        }
        let mut line = stringify(&JsValue::Object(record.clone()));
        if line.len() > MAX_EVENT {
            for (_, value) in &mut record[own..] {
                if let JsValue::String(value) = value {
                    *value = JsString::from_units(value.units().iter().take(64).copied().collect());
                }
            }
            line = stringify(&JsValue::Object(record));
        }
        if line.len() <= MAX_EVENT {
            self.append(format!("{line}\n").as_bytes());
        }
    }

    fn written(&self) -> MutexGuard<'_, Written> {
        self.written.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn append(&self, chunk: &[u8]) {
        let mut written = self.written();
        let bytes = chunk.len() as u64;
        let due =
            written.size + bytes > SEGMENT_BYTES || written.unmeasured + bytes >= RESCAN_BYTES;
        let owner = if due { lock(&self.folder) } else { None };
        if owner.is_some() {
            written.size = size(&self.path);
            let full = written.size > 0 && written.size + bytes > SEGMENT_BYTES;
            // One that could not be rotated is tried again with the next line.
            if full && self.rotate().is_ok() {
                written.size = 0;
            }
        }
        let mut options = OpenOptions::new();
        let file = open(options.append(true).create(true), &self.path);
        if file.and_then(|mut file| file.write_all(chunk)).is_err() {
            return;
        }
        written.size += bytes;
        written.unmeasured += bytes;
        if owner.is_some() {
            prune(&self.folder);
            written.unmeasured = 0;
        }
    }

    fn numbered(&self, number: i64) -> PathBuf {
        let mut path = self.path.clone().into_os_string();
        path.push(format!(".{number}"));
        path.into()
    }

    fn rotate(&self) -> io::Result<()> {
        let latest = self.numbered(1);
        if is_file(&latest) {
            let mut number = now();
            while fs::symlink_metadata(self.numbered(number)).is_ok() {
                number += 1;
            }
            fs::rename(&latest, self.numbered(number))?;
        } else if fs::symlink_metadata(&latest).is_ok() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        fs::rename(&self.path, &latest)
    }
}

fn is_name(text: &str) -> bool {
    static NAME: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new("^[a-z][a-z0-9_]{0,39}$").ok());
    NAME.as_ref().is_some_and(|name| name.find(text).is_some())
}

/// The last `count` lines of a log, with the ones of its newest segments when it is short.
pub fn tail(path: &Path, count: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for file in std::iter::once(path.to_owned()).chain(segments(path)) {
        if lines.len() >= count {
            break;
        }
        let mut bytes = Vec::new();
        let read = open(OpenOptions::new().read(true), &file)
            .and_then(|mut file| file.read_to_end(&mut bytes));
        if read.is_ok() {
            let text = String::from_utf8_lossy(&bytes);
            let older = text.split('\n').filter(|line| !line.is_empty());
            lines.splice(0..0, older.map(str::to_owned));
        }
    }
    lines.split_off(lines.len().saturating_sub(count))
}
