//! One `0600` JSON file per server, shared with 1.0.1: `<dir>/<server_id>.json`, version 1.
//! Records stay parsed JSON so unknown fields survive a rewrite.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hub_js::JsValue;

use super::json::{remove, set, string, text};
use hub_js::pretty;

/// How long a writer waits for the lock. It outlasts the longest request made while holding it.
pub(super) const LOCK_WAIT: Duration = Duration::from_secs(90);
const LOCK_POLL: Duration = Duration::from_millis(50);
/// Age from which a temporary file has no writer left, 1.0.1 included.
#[cfg(unix)]
const ABANDONED_AFTER: Duration = Duration::from_secs(60 * 60);

#[derive(Debug)]
pub enum StoreError {
    InvalidId(String),
    /// Another process kept the lock for the whole wait; nothing was written.
    Busy,
    Io(io::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidId(id) => write!(
                formatter,
                "id de server inválido para el almacén OAuth: {}",
                hub_js::stringify(&text(id))
            ),
            Self::Busy => formatter.write_str("almacén OAuth ocupado por otro proceso"),
            Self::Io(error) => write!(formatter, "almacén OAuth: {error}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The only way to write or delete the file of a server: it holds the lock that other processes of
/// this version respect, released on drop. 1.0.1 writes without it, so every change reads the file
/// again.
pub(super) struct Locked {
    store: OAuthStore,
    server_id: String,
    server_url: String,
    path: PathBuf,
    _held: File,
}

impl Locked {
    /// The saved record or a new one.
    pub(super) fn read(&self) -> Result<JsValue, StoreError> {
        self.store.record(&self.server_id, &self.server_url)
    }

    /// Reads, changes and replaces the file atomically.
    pub(super) async fn update(
        &mut self,
        change: impl FnOnce(&mut JsValue),
    ) -> Result<(), StoreError> {
        let mut record = self.read()?;
        set(&mut record, "server_url", text(&self.server_url));
        change(&mut record);
        set(&mut record, "updated_at", text(&now()));
        let mut suffix = [0; 4];
        getrandom::fill(&mut suffix).map_err(|_| io::Error::other("no hay una fuente de azar"))?;
        let suffix: String = suffix.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(format!(".{}.{suffix}.tmp", std::process::id()));
        let temporary = PathBuf::from(temporary);
        let filled = private_file(&temporary, true).and_then(|mut file| {
            file.write_all(pretty(&record).as_bytes())?;
            file.sync_all()
        });
        let written = match filled {
            Ok(()) => rename(&temporary, &self.path).await,
            Err(error) => Err(error),
        };
        if written.is_err() {
            // The write error is the one to report.
            let _ = fs::remove_file(&temporary);
        }
        Ok(written?)
    }

    pub(super) fn remove(&mut self) -> Result<(), StoreError> {
        match fs::remove_file(&self.path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct OAuthStore {
    dir: PathBuf,
    lock_wait: Duration,
}

impl OAuthStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            lock_wait: LOCK_WAIT,
        }
    }

    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_for(&self, server_id: &str) -> Result<PathBuf, StoreError> {
        let safe = (1..=128).contains(&server_id.len())
            && server_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
        if safe {
            Ok(self.dir.join(format!("{server_id}.json")))
        } else {
            Err(StoreError::InvalidId(server_id.to_owned()))
        }
    }

    /// `None` for a missing, unreadable, malformed or other-version file.
    pub fn read(&self, server_id: &str) -> Result<Option<JsValue>, StoreError> {
        let Ok(bytes) = fs::read(self.path_for(server_id)?) else {
            return Ok(None);
        };
        Ok(hub_js::parse(&String::from_utf8_lossy(&bytes))
            .ok()
            .filter(|record| record.get("version") == Some(&JsValue::Number(1.0))))
    }

    pub async fn delete(&self, server_id: &str) -> Result<(), StoreError> {
        // The URL only goes into a record that is written.
        self.lock(server_id, "").await?.remove()
    }

    pub fn has_tokens(&self, server_id: &str) -> Result<bool, StoreError> {
        Ok(self.nested(server_id, "tokens", "access_token")?.is_some())
    }

    /// A client registered dynamically or typed by the person.
    pub fn has_client(&self, server_id: &str) -> Result<bool, StoreError> {
        Ok(self
            .nested(server_id, "client_information", "client_id")?
            .is_some())
    }

    fn nested(
        &self,
        server_id: &str,
        key: &str,
        field: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(self
            .read(server_id)?
            .and_then(|record| string(record.get(key)?, field))
            .filter(|value| !value.is_empty()))
    }

    /// The client the person created at the provider. It drops the account of the previous one.
    pub async fn save_client_credentials(
        &self,
        server_id: &str,
        server_url: &str,
        client_id: &str,
        client_secret: Option<&str>,
    ) -> Result<(), StoreError> {
        let mut locked = self.lock(server_id, server_url).await?;
        locked
            .update(|record| {
                let mut information = JsValue::Object(Vec::new());
                set(&mut information, "client_id", text(client_id));
                if let Some(secret) = client_secret.filter(|secret| !secret.is_empty()) {
                    set(&mut information, "client_secret", text(secret));
                }
                set(record, "client_information", information);
                for key in [
                    "tokens",
                    "tokens_saved_at",
                    "code_verifier",
                    "state",
                    "pending_issuer",
                ] {
                    remove(record, key);
                }
            })
            .await
    }

    /// The saved record or a new one.
    pub(super) fn record(&self, server_id: &str, server_url: &str) -> Result<JsValue, StoreError> {
        Ok(self.read(server_id)?.unwrap_or_else(|| {
            let mut record = JsValue::Object(Vec::new());
            set(&mut record, "version", JsValue::Number(1.0));
            set(&mut record, "server_url", text(server_url));
            set(&mut record, "updated_at", text(""));
            record
        }))
    }

    pub(super) async fn lock(
        &self,
        server_id: &str,
        server_url: &str,
    ) -> Result<Locked, StoreError> {
        let path = self.path_for(server_id)?;
        let lock_path = path.with_extension("lock");
        self.create_dir()?;
        let file = private_file(&lock_path, false)?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => {
                    self.remove_abandoned(server_id);
                    return Ok(Locked {
                        store: self.clone(),
                        server_id: server_id.to_owned(),
                        server_url: server_url.to_owned(),
                        path,
                        _held: file,
                    });
                }
                Err(TryLockError::WouldBlock) if started.elapsed() < self.lock_wait => {
                    tokio::time::sleep(LOCK_POLL).await;
                }
                Err(TryLockError::WouldBlock) => return Err(StoreError::Busy),
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }
    }

    /// Removes the temporary files an interrupted write of this server left, which hold its
    /// credentials: regular files of this user, named as both versions name them, over an hour
    /// old. The caller holds the lock. Best effort.
    #[cfg(unix)]
    fn remove_abandoned(&self, server_id: &str) {
        use std::os::unix::fs::MetadataExt as _;

        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let prefix = format!("{server_id}.json.");
        let user = effective_user();
        for entry in entries.flatten() {
            let named = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .is_some_and(temporary_suffix);
            if !named {
                continue;
            }
            // Does not follow links.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let old = metadata
                .modified()
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age > ABANDONED_AFTER);
            if metadata.is_file() && metadata.uid() == user && old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Windows has no owner to compare here; the files stay.
    #[cfg(not(unix))]
    fn remove_abandoned(&self, _server_id: &str) {}

    fn create_dir(&self) -> io::Result<()> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&self.dir)
    }
}

/// `<pid>.<8 hex digits>.tmp`.
#[cfg(unix)]
fn temporary_suffix(suffix: &str) -> bool {
    let mut parts = suffix.split('.');
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let hex = |text: &str| {
        text.len() == 8
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    };
    parts.next().is_some_and(digits)
        && parts.next().is_some_and(hex)
        && parts.next() == Some("tmp")
        && parts.next().is_none()
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn effective_user() -> u32 {
    // SAFETY: `geteuid` takes no arguments, cannot fail and touches no memory.
    unsafe { libc::geteuid() }
}

/// Opens for writing a file only its owner can read. Windows keeps the ACL of the directory.
fn private_file(path: &Path, new: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true);
    if new {
        options.create_new(true);
    } else {
        options.create(true).truncate(false);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(file)
}

/// Retries the sharing violations Windows reports while another process reads the target.
async fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let mut delays = [20, 40, 80, 160, 320, 640, 1000, 1000].into_iter();
    loop {
        match fs::rename(from, to) {
            Err(error) if cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied => {
                match delays.next() {
                    Some(delay) => tokio::time::sleep(Duration::from_millis(delay)).await,
                    None => return Err(error),
                }
            }
            outcome => return outcome,
        }
    }
}

/// `new Date().toISOString()`.
pub(super) fn now() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| hub_js::iso_string(i64::try_from(elapsed.as_millis()).ok()?))
        .unwrap_or_default()
}
