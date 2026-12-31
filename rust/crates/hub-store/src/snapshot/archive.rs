//! Streaming reads and writes of the archive; no entry is held in memory.

use super::format::{
    Compression, Entry, MAGIC, MAX_ENTRY_BYTES, MAX_MANIFEST_BYTES, Manifest, is_authentic,
    read_header, safe_entry_name,
};
use super::progress::{Progress, SnapshotProgress, Transfer};
use crate::backup_key::{BackupAuthKey, backup_auth_keys};
use crate::error::gzip_failure;
use crate::log::At;
use crate::platform::{stat_file, stat_path};
use crate::vault::Vault;
use crate::{Error, Result, durable};
use flate2::read::MultiGzDecoder;
use hub_js::{JsValue, stringify};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const CHUNK: usize = 64 * 1024;
const ZSTD_LEVEL: i32 = 3;

fn rejected(code: &str) -> Error {
    Error::rejected(code)
}

/// Calls `each` with every chunk of `source`.
fn chunks(mut source: impl Read, mut each: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let mut buffer = vec![0; CHUNK];
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        each(buffer.get(..read).unwrap_or_default())?;
    }
}

struct Hashing<T> {
    inner: T,
    hash: Sha256,
    bytes: u64,
}

impl<T> Hashing<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            bytes: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.hash.update(data);
        self.bytes += data.len() as u64;
    }

    fn finish(self) -> (String, u64) {
        (hex::encode(self.hash.finalize()), self.bytes)
    }
}

impl<T: Read> Read for Hashing<T> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.update(buffer.get(..read).unwrap_or_default());
        Ok(read)
    }
}

impl<T: Write> Write for Hashing<T> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(data)?;
        self.update(data.get(..written).unwrap_or_default());
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Appends `source`, compressed with zstd, to the payload of an archive being built.
pub fn write_entry(
    payload: &mut File,
    name: &str,
    kind: super::EntryKind,
    offset: u64,
    source: &Path,
) -> Result<Entry> {
    write_entry_observed(payload, name, kind, offset, source, &mut |_| {})
}

/// `write_entry` reporting the uncompressed bytes of each chunk read.
pub(super) fn write_entry_observed(
    payload: &mut File,
    name: &str,
    kind: super::EntryKind,
    offset: u64,
    source: &Path,
    read: &mut dyn FnMut(u64),
) -> Result<Entry> {
    safe_entry_name(name)?;
    let mut raw = Hashing::new(File::open(source).at(source)?);
    let mut encoder = zstd::stream::write::Encoder::new(Hashing::new(payload), ZSTD_LEVEL)?;
    chunks(&mut raw, |chunk| {
        read(chunk.len() as u64);
        Ok(encoder.write_all(chunk)?)
    })?;
    let (sha256, length) = encoder.finish()?.finish();
    let (raw_sha256, raw_bytes) = raw.finish();
    Ok(Entry {
        name: name.to_owned(),
        kind,
        offset: Some(offset),
        length,
        sha256,
        raw_sha256,
        raw_bytes,
    })
}

/// Writes header, manifest and payload to a new file.
pub fn write_archive(payload: &Path, destination: &Path, manifest: &JsValue) -> Result<()> {
    write_archive_observed(payload, destination, manifest, &Progress::default())
}

pub(super) fn write_archive_observed(
    payload: &Path,
    destination: &Path,
    manifest: &JsValue,
    progress: &Progress,
) -> Result<()> {
    let body = stringify(manifest).into_bytes();
    let length = u32::try_from(body.len())
        .ok()
        .filter(|length| *length <= MAX_MANIFEST_BYTES)
        .ok_or_else(|| rejected("snapshot_manifest_invalid"))?;
    let mut out = durable::create_new(destination)?;
    out.write_all(MAGIC)?;
    out.write_all(&length.to_le_bytes())?;
    out.write_all(&body)?;
    let mut written = 0;
    chunks(File::open(payload)?, |chunk| {
        out.write_all(chunk)?;
        written += chunk.len() as u64;
        progress.emit(SnapshotProgress::Transfer(Transfer::Write, written));
        Ok(())
    })?;
    out.sync_all()?;
    Ok(())
}

/// Checks signature, entry layout and entry hashes with the keys of this installation.
pub fn verify(vault: &Vault, path: &Path, require_auth: bool) -> Result<Manifest> {
    verify_observed(vault, path, require_auth, &Progress::default())
}

pub(super) fn verify_observed(
    vault: &Vault,
    path: &Path,
    require_auth: bool,
    progress: &Progress,
) -> Result<Manifest> {
    let keys = |key_id: Option<&str>| backup_auth_keys(vault, key_id);
    verify_keyed(path, require_auth, keys, progress)
}

/// `verify` against a given set of keys.
pub fn verify_with_keys(
    path: &Path,
    keys: &[BackupAuthKey],
    require_auth: bool,
) -> Result<Manifest> {
    verify_keyed(path, require_auth, |_| Ok(keys), &Progress::default())
}

fn verify_keyed<K: AsRef<[BackupAuthKey]>>(
    path: &Path,
    require_auth: bool,
    keys: impl FnOnce(Option<&str>) -> Result<K>,
    progress: &Progress,
) -> Result<Manifest> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let held = stat_file(&file)?;
    if !held.is_file {
        return Err(rejected("snapshot_format_invalid"));
    }
    let named = stat_path(path)?;
    if (held.dev, held.ino) != (named.dev, named.ino) {
        return Err(rejected("snapshot_path_changed"));
    }
    let manifest = read_header(&mut file)?;
    let key_id = match manifest.value.get("auth").and_then(|a| a.get("key_id")) {
        Some(JsValue::String(id)) => Some(id.to_string_lossy()),
        _ => None,
    };
    let authenticated = keys(key_id.as_deref())?
        .as_ref()
        .iter()
        .filter(|item| key_id.as_ref().is_none_or(|id| *id == item.generation))
        .any(|item| is_authentic(&manifest.value, &item.key));
    if require_auth && !authenticated {
        return Err(rejected("snapshot_auth_invalid"));
    }
    let mut offset = 0;
    for entry in &manifest.entries {
        let end = manifest
            .data_start
            .checked_add(offset)
            .and_then(|start| start.checked_add(entry.length));
        if entry.offset != Some(offset) || end.is_none_or(|end| end > size) {
            return Err(rejected("snapshot_entry_invalid"));
        }
        file.seek(SeekFrom::Start(manifest.data_start + offset))?;
        let mut hashed = Hashing::new(());
        chunks((&file).take(entry.length), |chunk| {
            hashed.update(chunk);
            let done = offset + hashed.bytes;
            progress.emit(SnapshotProgress::Transfer(Transfer::Verify, done));
            Ok(())
        })?;
        let (sha256, length) = hashed.finish();
        if length != entry.length || sha256 != entry.sha256 {
            return Err(rejected("snapshot_entry_hash_mismatch"));
        }
        offset += entry.length;
    }
    if manifest.data_start + offset != size {
        return Err(rejected("snapshot_trailing_data"));
    }
    Ok(manifest)
}

/// Creates the missing directories of `parts` under `root`, refusing links and non directories.
fn secure_directory(root: &Path, parts: &[&str]) -> Result<PathBuf> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let mut current = hub_js::path::resolve(root)?;
    builder.create(&current)?;
    builder.recursive(false);
    for part in parts {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(info) if info.is_dir() => {}
            Ok(_) => return Err(rejected("snapshot_path_escape")),
            Err(error) if error.kind() == ErrorKind::NotFound => builder.create(&current)?,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(current)
}

/// Decompresses one entry into the new file `target`.
pub fn extract_entry(
    archive: &mut File,
    manifest: &Manifest,
    entry: &Entry,
    target: &Path,
) -> Result<()> {
    extract_entry_observed(archive, manifest, entry, target, &Progress::default())
}

pub(super) fn extract_entry_observed(
    archive: &mut File,
    manifest: &Manifest,
    entry: &Entry,
    target: &Path,
    progress: &Progress,
) -> Result<()> {
    safe_entry_name(&entry.name)?;
    secure_directory(target.parent().unwrap_or(Path::new(".")), &[])?;
    decompress(archive, manifest, entry, target, progress)
}

/// Decompresses one entry to its name under `staging`. The name is validated before any path is
/// built from it.
pub fn stage_entry(
    archive: &mut File,
    manifest: &Manifest,
    entry: &Entry,
    staging: &Path,
) -> Result<PathBuf> {
    stage_entry_observed(archive, manifest, entry, staging, &Progress::default())
}

pub(super) fn stage_entry_observed(
    archive: &mut File,
    manifest: &Manifest,
    entry: &Entry,
    staging: &Path,
    progress: &Progress,
) -> Result<PathBuf> {
    let parts = safe_entry_name(&entry.name)?;
    let Some((last, parents)) = parts.split_last() else {
        return Err(rejected("snapshot_path_escape"));
    };
    let target = secure_directory(staging, parents)?.join(last);
    decompress(archive, manifest, entry, &target, progress)?;
    Ok(target)
}

fn decompress(
    archive: &mut File,
    manifest: &Manifest,
    entry: &Entry,
    target: &Path,
    progress: &Progress,
) -> Result<()> {
    let start = entry
        .offset
        .and_then(|offset| manifest.data_start.checked_add(offset))
        .ok_or_else(|| rejected("snapshot_entry_invalid"))?;
    let mut out = durable::create_new(target)?;
    let mut raw = Hashing::new(());
    if entry.length > 0 {
        archive.seek(SeekFrom::Start(start))?;
        let compressed = (&*archive).take(entry.length);
        let reader: Box<dyn Read + '_> = match manifest.compression {
            Compression::Zstd => Box::new(zstd::stream::read::Decoder::new(compressed)?),
            Compression::Gzip => Box::new(MultiGzDecoder::new(compressed)),
        };
        let read = chunks(reader, |chunk| {
            raw.update(chunk);
            if raw.bytes > entry.raw_bytes || raw.bytes > MAX_ENTRY_BYTES {
                return Err(rejected("snapshot_entry_too_large"));
            }
            out.write_all(chunk)?;
            progress.emit(SnapshotProgress::Transfer(Transfer::Extract, raw.bytes));
            Ok(())
        });
        match manifest.compression {
            Compression::Gzip => read.map_err(gzip_failure)?,
            Compression::Zstd => read?,
        }
    }
    out.sync_all()?;
    let (sha256, bytes) = raw.finish();
    if bytes != entry.raw_bytes || sha256 != entry.raw_sha256 {
        return Err(rejected("snapshot_restore_hash_mismatch"));
    }
    Ok(())
}
