//! Files as the receipt of the upgrade identifies them.

use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::Path;

use crate::platform::{Stat, nanoseconds, stat_path};
use crate::{Error, Result};

pub(super) use crate::paths::sibling;

/// What SQLite leaves beside a database.
pub(super) const AUXILIARIES: [&str; 3] = ["-wal", "-shm", "-journal"];
/// The parts of a database that are kept when another takes its name, in the order of the receipt.
pub(super) const COMPONENTS: [&str; 3] = ["", "-wal", "-shm"];

pub(super) fn fail(code: &str) -> Error {
    Error::rejected(code)
}

/// An entry of a folder. A link is never followed.
pub(super) struct Entry {
    pub info: Metadata,
    stat: Stat,
}

impl Entry {
    pub fn is_file(&self) -> bool {
        self.info.is_file()
    }

    /// A file that no other name can change.
    pub fn is_single_file(&self) -> bool {
        self.is_file() && self.stat.links == 1
    }

    pub fn links(&self) -> u64 {
        self.stat.links
    }

    pub fn size(&self) -> u64 {
        self.info.len()
    }

    fn birth(&self) -> Result<String> {
        match self.info.created() {
            Ok(time) => Ok(nanoseconds(time)),
            // A file system without creation times reports zero.
            Err(error) if error.kind() == ErrorKind::Unsupported => Ok("0".to_owned()),
            Err(error) => Err(error.into()),
        }
    }

    /// `dev/ino/size/mtimeNs`.
    pub fn stamp(&self) -> Result<String> {
        let (dev, ino) = (self.stat.dev, self.stat.ino);
        let modified = nanoseconds(self.info.modified()?);
        Ok(format!("{dev}/{ino}/{}/{modified}", self.size()))
    }

    /// The stamp and the creation time.
    pub fn identity(&self) -> Result<String> {
        Ok(format!("{}/{}", self.stamp()?, self.birth()?))
    }

    /// `dev/ino/`, how every stamp of this file starts.
    pub fn place(&self) -> String {
        format!("{}/{}/", self.stat.dev, self.stat.ino)
    }
}

/// Names in the log the file that failed: the person only gets the reason.
pub(super) trait At<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T, E: Into<Error>> At<T> for Result<T, E> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|cause| {
            let cause = cause.into();
            crate::log::report(&format!("upgrade, {}", path.display()), &cause);
            cause
        })
    }
}

pub(super) fn look(path: &Path) -> Result<Option<Entry>> {
    let absent = |error: std::io::Error| match error.kind() {
        ErrorKind::NotFound => Ok(None),
        _ => Err(error).at(path),
    };
    let info = match fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(error) => return absent(error),
    };
    if info.is_symlink() {
        let stat = Stat {
            is_file: false,
            dev: 0,
            ino: 0,
            links: 0,
        };
        return Ok(Some(Entry { info, stat }));
    }
    match stat_path(path) {
        Ok(stat) => Ok(Some(Entry { info, stat })),
        Err(error) => absent(error),
    }
}

pub(super) fn is_there(path: &Path) -> Result<bool> {
    Ok(look(path)?.is_some())
}

pub(super) fn any_auxiliary(file: &Path) -> Result<bool> {
    for suffix in AUXILIARIES {
        if is_there(&sibling(file, suffix))? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn stamp(path: &Path) -> Result<Option<String>> {
    match look(path)? {
        None => Ok(None),
        Some(entry) if entry.is_file() => Ok(Some(entry.stamp()?)),
        Some(_) => Err(fail("upgrade_not_regular")),
    }
}

/// What tells that a database did not change: itself and its write-ahead log.
pub(super) fn origin(file: &Path) -> Result<String> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        if look(&sibling(file, suffix))?.is_some_and(|entry| !entry.is_single_file()) {
            return Err(fail("upgrade_ambiguous_source"));
        }
    }
    if is_there(&sibling(file, "-journal"))? {
        return Err(fail("upgrade_pending_journal"));
    }
    let quoted =
        |stamp: Option<String>| stamp.map_or("null".to_owned(), |stamp| format!("\"{stamp}\""));
    let (own, log) = (stamp(file)?, stamp(&sibling(file, "-wal"))?);
    Ok(format!("[{},{}]", quoted(own), quoted(log)))
}

/// `dev/ino/birthtimeNs` of a folder, when the file system gives the three.
pub(super) fn stage_identity(work: &Path) -> Result<Option<String>> {
    let Some(entry) = look(work)?.filter(|entry| entry.info.is_dir()) else {
        return Ok(None);
    };
    let birth = entry.birth()?;
    let known = entry.stat.dev != 0 && entry.stat.ino != 0 && birth != "0";
    Ok(known.then(|| format!("{}{birth}", entry.place())))
}
