//! The bytes of a database that nobody has open, read without `SQLite`, that could change them.

use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::files::{fail, look, sibling};
use crate::Result;
use crate::log::At;

const HEADER: usize = 32;
const FRAME_HEADER: usize = 24;
const FORMAT: u32 = 3_007_000;
const BUFFER: usize = 4 * 1024 * 1024;

fn read_at(file: &mut File, buffer: &mut [u8], offset: u64) -> Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buffer).map_err(|error| match error.kind() {
        ErrorKind::UnexpectedEof => fail("upgrade_source_changed"),
        _ => error.into(),
    })
}

fn damaged() -> crate::Error {
    fail("upgrade_wal_invalid")
}

fn big(bytes: &[u8], at: usize) -> u32 {
    let word = bytes.get(at..at + 4).and_then(|word| word.try_into().ok());
    word.map_or(0, u32::from_be_bytes)
}

/// The running checksum of a log. The magic number tells the order of the bytes it adds; the
/// stored sums are always big-endian (<https://www.sqlite.org/fileformat2.html#walformat>).
struct Sum {
    little: bool,
    a: u32,
    b: u32,
}

impl Sum {
    fn add(&mut self, bytes: &[u8]) {
        let (pairs, _) = bytes.as_chunks::<8>();
        for &[a, b, c, d, e, f, g, h] in pairs {
            let word = |bytes| {
                if self.little {
                    u32::from_le_bytes(bytes)
                } else {
                    u32::from_be_bytes(bytes)
                }
            };
            let (first, second) = (word([a, b, c, d]), word([e, f, g, h]));
            self.a = self.a.wrapping_add(first).wrapping_add(self.b);
            self.b = self.b.wrapping_add(second).wrapping_add(self.a);
        }
    }

    fn is(&self, bytes: &[u8], at: usize) -> bool {
        self.a == big(bytes, at) && self.b == big(bytes, at + 4)
    }
}

/// The pages that the committed transactions of a log leave over those of the database.
struct Committed {
    offsets: HashMap<u32, u64>,
    page: usize,
    pages: u64,
}

fn committed(
    log: &mut File,
    database: u64,
    progress: &mut dyn FnMut(u64),
) -> Result<Option<Committed>> {
    let size = log.metadata()?.len();
    if size <= HEADER as u64 {
        return Ok(None);
    }
    let mut header = [0; HEADER];
    read_at(log, &mut header, 0)?;
    let (magic, page) = (big(&header, 0), big(&header, 8));
    if !matches!(magic, 0x377f_0682 | 0x377f_0683)
        || !(512..=65_536).contains(&page)
        || !page.is_power_of_two()
        || big(&header, 4) != FORMAT
    {
        return Err(damaged());
    }
    let mut sum = Sum {
        little: magic == 0x377f_0682,
        a: 0,
        b: 0,
    };
    sum.add(header.get(..24).unwrap_or_default());
    if !sum.is(&header, 24) {
        return Err(damaged());
    }
    let page = page as usize;
    let mut frame = vec![0; FRAME_HEADER + page];
    let length = frame.len() as u64;
    let (mut offsets, mut pending) = (HashMap::new(), HashMap::new());
    let (mut pages, mut invalid, mut at) = (0, false, HEADER as u64);
    while at + length <= size {
        read_at(log, &mut frame, at)?;
        progress(at + length);
        // Another salt is what an earlier use of the file left.
        if frame.get(8..16) != header.get(16..24) {
            break;
        }
        let (number, total) = (big(&frame, 0), big(&frame, 4));
        if !invalid {
            sum.add(frame.get(..8).unwrap_or_default());
            sum.add(frame.get(FRAME_HEADER..).unwrap_or_default());
            invalid = number == 0 || !sum.is(&frame, 16);
        }
        if invalid {
            // An incomplete frame at the end of a write can be left out. With a commit of the
            // same round, even in that frame, the image is doubtful.
            if total != 0 {
                return Err(damaged());
            }
        } else {
            pending.insert(number, at + FRAME_HEADER as u64);
            if total != 0 {
                pages = u64::from(total);
                offsets.extend(pending.drain());
            }
        }
        at += length;
    }
    if pages == 0 {
        return Ok(None);
    }
    if pages * page as u64 > database + size {
        return Err(damaged());
    }
    Ok(Some(Committed {
        offsets,
        page,
        pages,
    }))
}

/// The hash of what the database holds: the same before and after its log is written to it.
pub(super) fn logical_digest(file: &Path, progress: &mut dyn FnMut(u64)) -> Result<String> {
    let mut database = File::open(file).at(file)?;
    let base = database.metadata()?.len();
    let log = sibling(file, "-wal");
    let mut log = match File::open(&log) {
        Ok(log) => Some(log),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error).at(&log),
    };
    let mut scanned = 0;
    let image = match &mut log {
        Some(log) => committed(log, base, &mut |bytes| {
            scanned = bytes;
            progress(bytes);
        })?,
        None => None,
    };
    let size = image
        .as_ref()
        .map_or(base, |image| image.pages * image.page as u64);
    let mut hash = Sha256::new();
    let mut buffer = vec![0; BUFFER];
    let mut at = 0;
    while at < size {
        let length = usize::try_from(size - at).map_or(BUFFER, |left| left.min(BUFFER));
        let chunk = buffer.get_mut(..length).unwrap_or_default();
        let own = usize::try_from(base.saturating_sub(at)).map_or(length, |own| own.min(length));
        read_at(&mut database, chunk.get_mut(..own).unwrap_or_default(), at)?;
        if let (Some(image), Some(log)) = (&image, &mut log) {
            for (index, page) in chunk.chunks_mut(image.page).enumerate() {
                let start = index * image.page;
                let number = (at + start as u64) / image.page as u64 + 1;
                let offset = u32::try_from(number)
                    .ok()
                    .and_then(|number| image.offsets.get(&number));
                match offset {
                    Some(offset) => read_at(log, page, *offset)?,
                    None if start + image.page > own => return Err(damaged()),
                    None => {}
                }
            }
        }
        hash.update(&*chunk);
        at += length as u64;
        progress(scanned + at);
    }
    Ok(hex::encode(hash.finalize()))
}

/// The hash of the files of a database, each after its size.
pub(super) fn files_digest(file: &Path, progress: &mut dyn FnMut(u64)) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    let mut bytes = 0;
    for suffix in ["", "-wal"] {
        let path = sibling(file, suffix);
        let size = look(&path)?.map_or(0, |entry| entry.size());
        hash.update(format!("{size}:"));
        if size == 0 {
            continue;
        }
        let mut file = File::open(&path).at(&path)?;
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hash.update(buffer.get(..read).unwrap_or_default());
            bytes += read as u64;
            progress(bytes);
        }
    }
    Ok(hex::encode(hash.finalize()))
}

/// Copies a file to a name that is free, sharing its blocks where the file system can.
#[cfg(unix)]
pub(super) fn copy(from: &Path, to: &Path, _: &mut dyn FnMut(u64)) -> Result<()> {
    // What fails of a copy does not say which of the two it was.
    File::open(from).at(from)?;
    std::fs::copy(from, to).at(to)?;
    Ok(())
}

/// The system reserves the whole file before copying, so its size would tell nothing.
#[cfg(not(unix))]
pub(super) fn copy(from: &Path, to: &Path, progress: &mut dyn FnMut(u64)) -> Result<()> {
    use std::io::Write;
    let (mut from, mut to) = (
        File::open(from).at(from)?,
        crate::durable::create_new(to).at(to)?,
    );
    let mut buffer = vec![0; 1024 * 1024];
    let mut bytes = 0;
    loop {
        let read = from.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        to.write_all(buffer.get(..read).unwrap_or_default())?;
        bytes += read as u64;
        progress(bytes);
    }
}
