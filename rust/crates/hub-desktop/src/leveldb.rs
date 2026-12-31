//! A read-only pass over a LevelDB folder, as `log_format.md` and `table_format.md` of LevelDB
//! describe it: the logs and the tables, without the manifest and without writing or locking.
//!
//! Every write carries a sequence number, so the latest one of a key is its state, whichever file
//! it is in. Checksums are not verified: the caller validates what it takes.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

/// Far above what the Local Storage of the app holds.
const LARGEST_FILE: u64 = 64 << 20;
const LARGEST_BLOCK: usize = 32 << 20;
const LOG_BLOCK: usize = 32 << 10;
const FOOTER: usize = 48;
const MAGIC: u64 = 0xdb47_7524_8b80_fb57;
const DELETED: u8 = 0;
const VALUE: u8 = 1;

/// The last write of a key: its sequence number and its value, none when it was a removal.
pub type Latest = HashMap<Vec<u8>, (u64, Option<Vec<u8>>)>;

/// Takes one write: the key, its sequence number and the value.
type Keep<'a> = dyn FnMut(&[u8], u64, Option<&[u8]>) + 'a;
/// Takes one entry of a block.
type Each<'a> = dyn FnMut(&[u8], &[u8]) -> io::Result<()> + 'a;

/// The latest write of each key that `wanted` takes.
pub fn read(folder: &Path, wanted: &dyn Fn(&[u8]) -> bool) -> io::Result<Latest> {
    let mut latest = Latest::new();
    let mut keep = |key: &[u8], sequence: u64, value: Option<&[u8]>| {
        if wanted(key) && latest.get(key).is_none_or(|(seen, _)| *seen < sequence) {
            latest.insert(key.to_vec(), (sequence, value.map(<[u8]>::to_vec)));
        }
    };
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        let extension = path.extension().and_then(|extension| extension.to_str());
        let table = match extension {
            Some("log") => false,
            Some("ldb" | "sst") => true,
            _ => continue,
        };
        let found = fs::symlink_metadata(&path)?;
        if !found.is_file() {
            continue;
        }
        if found.len() > LARGEST_FILE {
            return Err(unreadable("a file is too large"));
        }
        let bytes = fs::read(&path)?;
        if table {
            read_table(&bytes, &mut keep)?;
        } else {
            read_log(&bytes, &mut keep);
        }
    }
    Ok(latest)
}

fn unreadable(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

/// The next `length` bytes, moving past them.
fn take<'a>(bytes: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (taken, rest) = bytes.split_at_checked(length)?;
    *bytes = rest;
    Some(taken)
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = take(bytes, 1)?[0];
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

fn prefixed<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let length = usize::try_from(varint(bytes)?).ok()?;
    take(bytes, length)
}

fn fixed32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?))
}

fn fixed64(bytes: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?))
}

/// The writes of a log. A tail that was cut ends it, as for LevelDB.
fn read_log(bytes: &[u8], keep: &mut Keep<'_>) {
    let mut record = Vec::new();
    for mut block in bytes.chunks(LOG_BLOCK) {
        // Checksum, length and type; less than that at the end of a block is filling.
        while let Some(header) = take(&mut block, 7) {
            let length = usize::from(u16::from_le_bytes([header[4], header[5]]));
            let kind = header[6];
            if kind == 0 {
                break;
            }
            let Some(fragment) = take(&mut block, length) else {
                return;
            };
            // 1 is a whole record; 2, 3 and 4 are the first, a middle and the last part.
            if kind <= 2 {
                record.clear();
            }
            record.extend_from_slice(fragment);
            if kind == 1 || kind == 4 {
                read_batch(&record, keep);
                record.clear();
            }
        }
    }
}

/// A `WriteBatch`: the sequence of its first write, how many and the writes.
fn read_batch(mut batch: &[u8], keep: &mut Keep<'_>) {
    let Some(header) = take(&mut batch, 12) else {
        return;
    };
    let (Some(first), Some(count)) = (fixed64(header), fixed32(&header[8..])) else {
        return;
    };
    for number in 0..u64::from(count) {
        let Some(kind) = take(&mut batch, 1).map(|kind| kind[0]) else {
            return;
        };
        let Some(key) = prefixed(&mut batch) else {
            return;
        };
        let value = match kind {
            VALUE => match prefixed(&mut batch) {
                Some(value) => Some(value),
                None => return,
            },
            DELETED => None,
            _ => return,
        };
        keep(key, first.saturating_add(number), value);
    }
}

fn read_table(bytes: &[u8], keep: &mut Keep<'_>) -> io::Result<()> {
    let footer = bytes
        .len()
        .checked_sub(FOOTER)
        .map(|start| &bytes[start..])
        .filter(|footer| fixed64(&footer[FOOTER - 8..]) == Some(MAGIC))
        .ok_or_else(|| unreadable("not a table"))?;
    // The handle of the metaindex comes first and is not used.
    let mut handles = footer;
    handle(&mut handles)?;
    let index = block(bytes, handle(&mut handles)?)?;
    entries(&index, &mut |_, mut place| {
        let data = block(bytes, handle(&mut place)?)?;
        entries(&data, &mut |key, value| {
            // The key of the person followed by its sequence and kind.
            let at = key.len().checked_sub(8);
            let at = at.ok_or_else(|| unreadable("a key without sequence"))?;
            let tag = fixed64(&key[at..]).unwrap_or_default();
            let value = (tag & 0xff == u64::from(VALUE)).then_some(value);
            keep(&key[..at], tag >> 8, value);
            Ok(())
        })
    })
}

/// The offset and the size of a block.
fn handle(bytes: &mut &[u8]) -> io::Result<(usize, usize)> {
    let mut number = || varint(bytes).and_then(|value| usize::try_from(value).ok());
    match (number(), number()) {
        (Some(offset), Some(size)) => Ok((offset, size)),
        _ => Err(unreadable("a broken handle")),
    }
}

/// The contents of a block, which is followed by how it is compressed.
fn block(bytes: &[u8], (offset, size): (usize, usize)) -> io::Result<Vec<u8>> {
    let end = offset.checked_add(size);
    let found = end.and_then(|end| Some((bytes.get(offset..end)?, *bytes.get(end)?)));
    let (contents, compression) = found.ok_or_else(|| unreadable("a block out of the table"))?;
    match compression {
        0 => Ok(contents.to_vec()),
        1 => {
            let length = snap::raw::decompress_len(contents).map_err(io::Error::other)?;
            if length > LARGEST_BLOCK {
                return Err(unreadable("a block is too large"));
            }
            let mut decoder = snap::raw::Decoder::new();
            decoder.decompress_vec(contents).map_err(io::Error::other)
        }
        _ => Err(unreadable("a compression that is not known")),
    }
}

/// The entries of a block: each key shares its start with the one before it, and the positions
/// to restart that sharing are at the end.
fn entries(block: &[u8], each: &mut Each<'_>) -> io::Result<()> {
    let broken = || unreadable("a broken block");
    let restarts = block
        .len()
        .checked_sub(4)
        .and_then(|at| fixed32(&block[at..]));
    let trailer = restarts
        .and_then(|count| usize::try_from(count).ok())
        .and_then(|count| count.checked_add(1)?.checked_mul(4));
    let end = trailer.and_then(|trailer| block.len().checked_sub(trailer));
    let mut left = &block[..end.ok_or_else(broken)?];
    let mut key = Vec::new();
    while !left.is_empty() {
        let mut number = || varint(&mut left).and_then(|value| usize::try_from(value).ok());
        let (shared, added, length) = (number(), number(), number());
        let (Some(shared), Some(added), Some(length)) = (shared, added, length) else {
            return Err(broken());
        };
        if shared > key.len() {
            return Err(broken());
        }
        key.truncate(shared);
        key.extend_from_slice(take(&mut left, added).ok_or_else(broken)?);
        each(&key, take(&mut left, length).ok_or_else(broken)?)?;
    }
    Ok(())
}
