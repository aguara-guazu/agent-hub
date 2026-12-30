//! Operations on a database file that other crates need.
//!
//! None of them opens the file outside SQLite: on POSIX, closing any descriptor of a file drops
//! every lock the process holds on it (<https://www.sqlite.org/howtocorrupt.html>, 2.2).

use crate::gate::{GateOptions, GatedDatabase};
use crate::{Error, Result, durable};
use rusqlite::Connection;
use rusqlite::backup::{Backup, StepResult};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

pub fn exists(file: &Path) -> Result<bool> {
    Ok(file.try_exists()?)
}

/// Bytes of the database and of its WAL.
pub fn size(file: &Path) -> Result<u64> {
    let mut wal = file.as_os_str().to_owned();
    wal.push("-wal");
    let length = |path: &Path| match fs::metadata(path) {
        Ok(info) => Ok(info.len()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
        Err(error) => Err(Error::from(error)),
    };
    Ok(length(file)? + length(Path::new(&wal))?)
}

/// Writes a consistent image of the live database, WAL included, to the new file `target`.
pub fn copy(file: &Path, target: &Path) -> Result<()> {
    let options = GateOptions {
        read_only: true,
        busy_timeout: crate::DEFAULT_BUSY_TIMEOUT,
    };
    let source = GatedDatabase::open(file, options)?;
    drop(durable::create_new(target)?);
    let copied = backup_into(&source, target);
    if copied.is_err() {
        // The failure of the copy is the one reported.
        let _ = fs::remove_file(target);
    }
    copied
}

/// `PRAGMA quick_check` on a connection of its own, which `cancelled` interrupts. An intact file
/// answers a single `ok`.
pub fn quick_check(file: &Path, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Vec<String>> {
    let options = GateOptions {
        read_only: true,
        busy_timeout: crate::DEFAULT_BUSY_TIMEOUT,
    };
    let database = GatedDatabase::open(file, options)?;
    let connection = database.connection()?;
    let interrupt = connection.get_interrupt_handle();
    let (finished, waiting) = channel::<()>();
    thread::scope(|scope| {
        scope.spawn(move || {
            let every = Duration::from_millis(100);
            while waiting.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                if cancelled() {
                    interrupt.interrupt();
                }
            }
        });
        let _finished = finished;
        let mut statement = connection.prepare("PRAGMA quick_check")?;
        let rows = statement.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

fn backup_into(source: &GatedDatabase, target: &Path) -> Result<()> {
    let mut destination = Connection::open(target)?;
    let backup = Backup::new(source.connection()?, &mut destination)?;
    // A single step reads one snapshot: writers of a WAL database neither wait nor restart it.
    let deadline = Instant::now() + crate::DEFAULT_BUSY_TIMEOUT;
    loop {
        match backup.step(-1)? {
            StepResult::Done => return Ok(()),
            _ if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                return Err(Error::Sqlite {
                    message: "database is locked".to_owned(),
                    errcode: Some(rusqlite::ffi::SQLITE_BUSY),
                });
            }
        }
    }
}

/// SHA-256 of an image of the database, taken in the directory `work`.
pub fn sha256(file: &Path, work: &Path) -> Result<String> {
    let image = work.join(format!(".image-{}.sqlite", uuid::Uuid::new_v4().simple()));
    let digest = copy(file, &image).and_then(|()| {
        let mut source = File::open(&image)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                return Ok(hex::encode(hash.finalize_reset()));
            }
            hash.update(buffer.get(..read).unwrap_or_default());
        }
    });
    let _ = fs::remove_file(&image);
    digest
}
