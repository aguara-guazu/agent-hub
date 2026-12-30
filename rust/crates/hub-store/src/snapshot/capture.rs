//! The coherent cut of the databases and file trees, and the work on the copies.
//!
//! Port of `snapshot-worker.ts` and of the database passes of `snapshot.ts`. The cut runs on the
//! calling thread: writers are blocked only until the readers hold their transactions and the
//! trees are copied.

use super::format::SNAPSHOT_DATABASES;
use super::progress::CopyMeter;
use crate::locks::{
    LockOptions, SharedLock, acquire_shared_lock, is_reserved_recordings_lock_name,
    lock_database_path,
};
use crate::paths::{
    FileIdentity, database_file_identity, database_lock_path, verify_database_identity,
};
use crate::platform::stat_path;
use crate::restore::restore_state_block;
use crate::{Error, Result};
use hub_js::{JsString, JsValue, iso_string};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BACKUP_PAGES: i32 = 1024;

fn rejected(code: &str) -> Error {
    Error::rejected(code)
}

/// `new Date().toISOString()`.
pub(crate) fn now() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    iso_string(millis).unwrap_or_default()
}

pub(super) fn is_recording_id(name: &str) -> bool {
    super::format::is_snapshot_id(name)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Deadline {
    end: Instant,
    code: &'static str,
}

impl Deadline {
    pub fn new(budget: Duration, code: &'static str) -> Self {
        Self {
            end: Instant::now() + budget,
            code,
        }
    }

    pub fn check(&self) -> Result<()> {
        if Instant::now() > self.end {
            return Err(rejected(self.code));
        }
        Ok(())
    }

    fn remaining(&self) -> Result<Duration> {
        self.check()?;
        Ok(self
            .end
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1)))
    }
}

/// A connection of `DatabaseSync` defaults.
pub(super) fn open_plain(path: &Path, flags: OpenFlags) -> Result<Connection> {
    let connection = Connection::open_with_flags(path, flags)?;
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)?;
    connection.execute_batch("PRAGMA foreign_keys=ON")?;
    Ok(connection)
}

/// Opens the checkpointed image alone, without creating `-wal` or `-shm` beside it.
fn open_immutable(path: &Path) -> Result<Connection> {
    let mut uri = String::from("file:");
    let text = path.to_string_lossy();
    #[cfg(windows)]
    let text = format!("/{}", text.replace('\\', "/"));
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?immutable=1");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    open_plain(Path::new(&uri), flags)
}

fn column(connection: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn integer(connection: &Connection, sql: &str) -> Result<i64> {
    Ok(connection.query_row(sql, [], |row| row.get(0))?)
}

fn text(connection: &Connection, sql: &str) -> Result<String> {
    Ok(connection.query_row(sql, [], |row| row.get(0))?)
}

#[allow(clippy::cast_precision_loss)]
fn number(value: i64) -> JsValue {
    JsValue::Number(value as f64)
}

pub(super) struct Inspection {
    pub quick_check: String,
    pub foreign_key_check: i64,
    pub counts: Vec<(String, i64)>,
    pub schema_version: i64,
    pub sqlite_version: String,
}

impl Inspection {
    pub fn counts_value(&self) -> JsValue {
        JsValue::Object(
            self.counts
                .iter()
                .map(|(name, n)| (JsString::from(name.as_str()), number(*n)))
                .collect(),
        )
    }

    /// The fields in the order `inspectDatabase` returns them.
    pub fn fields(&self, journal_mode: &str) -> Vec<(&'static str, JsValue)> {
        let string = |value: &str| JsValue::String(value.into());
        vec![
            ("quick_check", string(&self.quick_check)),
            ("foreign_key_check", number(self.foreign_key_check)),
            ("counts", self.counts_value()),
            ("schema_version", number(self.schema_version)),
            ("sqlite_version", string(&self.sqlite_version)),
            ("journal_mode", string(journal_mode)),
        ]
    }

    /// `compareCounts`: a table missing on one side counts as empty.
    pub fn matches_counts(&self, expected: &JsValue) -> bool {
        let JsValue::Object(expected) = expected else {
            return false;
        };
        let actual = |name: &JsString| {
            self.counts
                .iter()
                .find(|(table, _)| JsString::from(table.as_str()) == *name)
                .map_or(0, |(_, n)| *n)
        };
        let listed = expected.iter().all(|(name, value)| match value {
            JsValue::Null => actual(name) == 0,
            value => *value == number(actual(name)),
        });
        listed
            && self.counts.iter().all(|(table, n)| {
                *n == 0 || {
                    let table = JsString::from(table.as_str());
                    expected.iter().any(|(name, _)| *name == table)
                }
            })
    }
}

pub(super) fn inspect_database(path: &Path) -> Result<Inspection> {
    let db = open_immutable(path)?;
    let quick_check = text(&db, "PRAGMA quick_check")?;
    let foreign_key_check = {
        let mut statement = db.prepare("PRAGMA foreign_key_check")?;
        let mut rows = statement.query([])?;
        let mut count = 0;
        while rows.next()?.is_some() {
            count += 1;
        }
        count
    };
    let mut schema_version = integer(&db, "PRAGMA user_version")?;
    // Older schemas have no version table.
    if let Ok(recorded) = integer(
        &db,
        "SELECT COALESCE(MAX(version),0) AS version FROM schema_versions",
    ) {
        schema_version = schema_version.max(recorded);
    }
    let tables = column(
        &db,
        "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' \
         ORDER BY name",
    )?;
    let counts = tables
        .into_iter()
        .map(|name| {
            let sql = format!(
                "SELECT count(*) AS n FROM \"{}\"",
                name.replace('"', "\"\"")
            );
            Ok((name, integer(&db, &sql)?))
        })
        .collect::<Result<_>>()?;
    Ok(Inspection {
        quick_check,
        foreign_key_check,
        counts,
        schema_version,
        sqlite_version: text(&db, "SELECT sqlite_version() AS version")?,
    })
}

/// Every version of the memory image must have its original among `originals`.
pub(super) fn verify_version_references(path: &Path, originals: &[&str]) -> Result<()> {
    let db = open_immutable(path)?;
    let mut statement = db.prepare("SELECT DISTINCT original_path FROM versions")?;
    let mut rows = statement.query([])?;
    let originals: std::collections::HashSet<&str> = originals.iter().copied().collect();
    while let Some(row) = rows.next()? {
        if originals.is_empty() {
            return Err(rejected("snapshot_restore_originals_missing"));
        }
        let original = row
            .get::<_, String>(0)
            .ok()
            .filter(|path| !path.is_empty())
            .ok_or_else(|| rejected("snapshot_restore_integrity_failed"))?;
        let name = format!("originals/{original}");
        super::format::safe_entry_name(&name)?;
        if !originals.contains(name.as_str()) {
            return Err(rejected("snapshot_restore_originals_missing"));
        }
    }
    Ok(())
}

/// Removes credentials and live sessions from a copy before it is archived.
pub(super) fn sanitize_database(path: &Path) -> Result<()> {
    let db = open_plain(path, OpenFlags::default())?;
    let tables = column(&db, "SELECT name FROM sqlite_schema WHERE type='table'")?;
    let has = |name: &str| tables.iter().any(|table| table == name);
    let moment = now();
    if has("api_tokens") {
        db.execute(
            "UPDATE api_tokens SET token_hash='restored-'||id, \
             revoked_at=COALESCE(revoked_at,?), last_used_at=NULL",
            [&moment],
        )?;
    }
    if has("chat_sessions") {
        let mut statement = db.prepare("PRAGMA table_info(chat_sessions)")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>("name"))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut assignments = vec![
            "key_hash='restored-'||id",
            "state='offline'",
            "closed_at=COALESCE(closed_at,?)",
        ];
        let optional = [
            ("native_id", "native_id=NULL"),
            ("process_id", "process_id=NULL"),
            ("process_started", "process_started=NULL"),
            ("lease_until", "lease_until=NULL"),
            ("gateway_session_id", "gateway_session_id=NULL"),
            ("capability", "capability='next_turn'"),
            ("orca_terminal", "orca_terminal=NULL"),
            ("team_seen", "team_seen=0"),
            ("bootstrap_sent_at", "bootstrap_sent_at=NULL"),
            ("bootstrap_attempts", "bootstrap_attempts=0"),
        ];
        assignments.extend(
            optional
                .iter()
                .filter(|(name, _)| columns.iter().any(|column| column == name))
                .map(|(_, assignment)| *assignment),
        );
        let sql = format!("UPDATE chat_sessions SET {}", assignments.join(","));
        db.execute(&sql, [&moment])?;
    }
    if has("settings") {
        db.execute(
            "DELETE FROM settings WHERE key IN ('update_admission','update_hint')",
            [],
        )?;
    }
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn copy_file(from: &Path, to: &Path, deadline: Deadline, meter: &CopyMeter<'_>) -> Result<()> {
    // `fs::copy` clones the file on volumes that support it.
    deadline.check()?;
    let bytes = fs::copy(from, to)?;
    meter.add(bytes, true);
    deadline.check()
}

#[cfg(not(target_os = "macos"))]
fn copy_file(from: &Path, to: &Path, deadline: Deadline, meter: &CopyMeter<'_>) -> Result<()> {
    use std::io::{Read, Write};
    let mut source = fs::File::open(from)?;
    let mut target = crate::durable::create_new(to)?;
    let mut buffer = vec![0; 1024 * 1024];
    let mut written = 0;
    loop {
        deadline.check()?;
        let read = source.read(&mut buffer)?;
        if read == 0 {
            meter.add(written, true);
            return Ok(());
        }
        target.write_all(buffer.get(..read).unwrap_or_default())?;
        written += read as u64;
        meter.add(written, false);
    }
}

pub(super) fn private_directory(path: &Path, recursive: bool) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    Ok(builder.create(path)?)
}

/// Device and inode of the databases and locks of the profile.
type Identities = HashSet<(u64, u64)>;

/// Read by `stat`: closing a descriptor of any of them would drop the locks of this process.
fn profile_identities(databases: &[PathBuf], backups: &Path) -> Result<Identities> {
    let with = |path: &Path, suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let mut files = Vec::new();
    for database in databases {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            files.push(with(database, suffix));
        }
    }
    let mut locks = vec![
        backups.join(".snapshot.lock"),
        backups.join(".migration.lock"),
    ];
    for database in databases {
        locks.push(database_lock_path(database)?);
    }
    for lock in locks {
        let held = lock_database_path(&lock)?;
        for suffix in ["", "-journal"] {
            files.push(with(&held, suffix));
        }
        files.push(lock);
    }
    let mut found = Identities::new();
    for file in files {
        match stat_path(&file) {
            Ok(info) => {
                found.insert((info.dev, info.ino));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(found)
}

fn copy_tree(
    source: &Path,
    destination: &Path,
    profile: &Identities,
    deadline: Deadline,
    meter: &CopyMeter<'_>,
) -> Result<()> {
    if !source.exists() {
        return Ok(());
    }
    private_directory(destination, true)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        deadline.check()?;
        let name = entry.file_name();
        if name.to_str().is_some_and(is_reserved_recordings_lock_name) {
            continue;
        }
        let kind = entry.file_type()?;
        let to = destination.join(&name);
        if kind.is_symlink() {
            return Err(rejected("snapshot_symlink_unsupported"));
        }
        if kind.is_dir() {
            copy_tree(&entry.path(), &to, profile, deadline, meter)?;
        } else if kind.is_file() {
            let info = stat_path(&entry.path())?;
            if profile.contains(&(info.dev, info.ino)) {
                return Err(rejected("snapshot_profile_file_in_tree"));
            }
            copy_file(&entry.path(), &to, deadline, meter)?;
        }
    }
    Ok(())
}

/// Regular files under `root`, in name order.
pub(super) fn list_files(root: &Path) -> Result<Vec<PathBuf>> {
    list_files_observed(root, &|| {})
}

/// `list_files` calling `visited` for each directory entry.
pub(super) fn list_files_observed(root: &Path, visited: &dyn Fn()) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if !root.exists() {
        return Ok(files);
    }
    let mut entries = fs::read_dir(root)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        visited();
        let name = entry.file_name();
        if name.to_str().is_some_and(is_reserved_recordings_lock_name) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(rejected("snapshot_symlink_unsupported"));
        }
        if kind.is_dir() {
            files.append(&mut list_files_observed(&entry.path(), visited)?);
        } else if kind.is_file() {
            files.push(entry.path());
        }
    }
    Ok(files)
}

/// File trees of a profile.
#[derive(Debug, Clone)]
pub struct Targets {
    pub memory_db: PathBuf,
    pub hub_db: PathBuf,
    pub decisions_db: PathBuf,
    pub originals: PathBuf,
    pub recordings: PathBuf,
    pub desktop_recordings: Option<PathBuf>,
}

impl Targets {
    pub fn databases(&self) -> [PathBuf; 3] {
        [
            self.memory_db.clone(),
            self.hub_db.clone(),
            self.decisions_db.clone(),
        ]
    }
}

struct Source {
    name: &'static str,
    identity: FileIdentity,
}

struct Reader {
    name: &'static str,
    connection: Connection,
    journal_mode: String,
}

pub(super) struct Clone {
    pub root: PathBuf,
    pub prefix: &'static str,
    pub original: bool,
}

pub(super) struct Cut {
    // Declared before the leases so that drop closes the connections first.
    readers: Vec<Reader>,
    pub clones: Vec<Clone>,
    pub excluded_recordings: Vec<String>,
    pub absent_databases: Vec<&'static str>,
    _leases: Vec<SharedLock>,
}

pub(super) struct Copy {
    pub name: &'static str,
    pub path: PathBuf,
    pub journal_mode: String,
}

/// Fixes one generation of the databases and copies the trees under `temp/cut`.
pub(super) fn cut(
    targets: &Targets,
    temp: &Path,
    recording_ids: &[String],
    deadline: Deadline,
    meter: &CopyMeter<'_>,
) -> Result<Cut> {
    let mut leases = Vec::new();
    let mut present = Vec::new();
    let mut absent = Vec::new();
    for (name, file) in SNAPSHOT_DATABASES.into_iter().zip(targets.databases()) {
        let identity = match fs::metadata(&file) {
            Ok(_) => Some(database_file_identity(&file)?),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let target = identity.as_ref().map_or(&file, |i| &i.path);
        let lock = database_lock_path(target)?;
        leases.push(acquire_shared_lock(&lock, LockOptions::default())?);
        if let Some(reason) = restore_state_block(target)? {
            return Err(Error::rejected(format!("restore_open_blocked:{reason}")));
        }
        match identity {
            Some(identity) => {
                verify_database_identity(&identity)?;
                present.push(Source { name, identity });
            }
            None => absent.push(name),
        }
    }
    // Every writer barrier is durable before any read transaction fixes the cut.
    let mut writers = Vec::new();
    for source in &present {
        verify_database_identity(&source.identity)?;
        let db = open_plain(&source.identity.path, OpenFlags::default())?;
        db.busy_timeout(deadline.remaining()?)?;
        verify_database_identity(&source.identity)?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        writers.push(db);
    }
    let mut readers = Vec::new();
    for source in &present {
        verify_database_identity(&source.identity)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
        let connection = open_plain(&source.identity.path, flags)?;
        connection.busy_timeout(deadline.remaining()?)?;
        verify_database_identity(&source.identity)?;
        connection.execute_batch("BEGIN")?;
        integer(&connection, "SELECT count(*) AS n FROM sqlite_schema")?;
        let journal_mode = text(&connection, "PRAGMA journal_mode")?;
        readers.push(Reader {
            name: source.name,
            connection,
            journal_mode,
        });
    }
    // The read transactions hold the generation; the write barriers go, newest first.
    while writers.pop().is_some() {}
    let databases: Vec<PathBuf> = present
        .iter()
        .map(|source| source.identity.path.clone())
        .chain(targets.databases())
        .collect();
    let backups = temp.parent().unwrap_or(temp);
    let profile = profile_identities(&databases, backups)?;
    let mut clones = Vec::new();
    for (source, prefix, original) in [
        (&targets.originals, "originals", true),
        (&targets.recordings, "recordings", false),
    ] {
        let root = temp.join("cut").join(prefix);
        let exists = source.exists();
        copy_tree(source, &root, &profile, deadline, meter)?;
        if exists {
            clones.push(Clone {
                root,
                prefix,
                original,
            });
        }
    }
    let mut excluded = Vec::new();
    if let Some(desktop) = &targets.desktop_recordings {
        let prefix = "desktop-recordings";
        let root = temp.join("cut").join(prefix);
        let exists = desktop.exists();
        private_directory(&root, true)?;
        if exists {
            for entry in fs::read_dir(desktop)? {
                let entry = entry?;
                deadline.check()?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if entry.file_type()?.is_dir()
                    && is_recording_id(&name)
                    && !recording_ids.contains(&name)
                {
                    excluded.push(name);
                }
            }
            excluded.sort();
        }
        for id in recording_ids {
            if !is_recording_id(id) {
                return Err(rejected("snapshot_recording_invalid"));
            }
            let source = desktop.join(id);
            if source.exists() {
                copy_tree(&source, &root.join(id), &profile, deadline, meter)?;
            }
        }
        if exists {
            clones.push(Clone {
                root,
                prefix,
                original: false,
            });
        }
    }
    deadline.check()?;
    Ok(Cut {
        readers,
        clones,
        excluded_recordings: excluded,
        absent_databases: absent,
        _leases: leases,
    })
}

impl Cut {
    /// Writes each database of the cut to `temp/databases`, closing its reader afterwards.
    pub fn backup(
        &mut self,
        temp: &Path,
        deadline: Deadline,
        meter: &CopyMeter<'_>,
    ) -> Result<Vec<Copy>> {
        let directory = temp.join("databases");
        private_directory(&directory, true)?;
        let mut copies = Vec::new();
        while let Some(reader) = self.readers.pop() {
            let path = directory.join(reader.name);
            {
                let mut destination = Connection::open(&path)?;
                let page = integer(&reader.connection, "PRAGMA page_size")?.unsigned_abs();
                let backup = Backup::new(&reader.connection, &mut destination)?;
                loop {
                    deadline.check()?;
                    match backup.step(BACKUP_PAGES)? {
                        StepResult::Done => break,
                        StepResult::More => {}
                        _ => thread::sleep(Duration::from_millis(25)),
                    }
                    let progress = backup.progress();
                    let done = progress.pagecount.saturating_sub(progress.remaining);
                    meter.add(u64::from(done.unsigned_abs()) * page, false);
                }
            }
            meter.add(fs::metadata(&path)?.len(), true);
            copies.push(Copy {
                name: reader.name,
                path,
                journal_mode: reader.journal_mode,
            });
        }
        copies.reverse();
        Ok(copies)
    }
}
