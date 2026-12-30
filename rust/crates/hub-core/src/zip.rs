//! The archives of a skill: a folder with its `SKILL.md` and what goes with it. Written with
//! deflate, read with or without it. Format of the APPNOTE of PKWARE, without ZIP64.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::FlushDecompress::Finish;
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc, Decompress, Status};
use hub_contracts::ContractError;
use hub_contracts::catalog::{SKILL_MD_MAX_BYTES, SKILL_ZIP_MAX_ENTRIES};
use hub_contracts::core::{SKILL_FILENAME, now_iso};
use hub_contracts::memory::trimmed;
use hub_contracts::skill_files::parse_frontmatter;
use hub_js::{JsValue, zone};
use hub_memory::data::head;
use hub_memory::error::Result;
use icu_normalizer::ComposingNormalizerBorrowed;

use crate::input::refuse;

/// All the files of a skill, together.
pub const MAX_BYTES: u64 = 50 * 1024 * 1024;

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
const UTF8: u16 = 0x0800;
const DEFLATE: u16 = 8;
const VERSION: u16 = 20;
const REGULAR_FILE: u32 = 0o100_644 << 16;

/// Name, with `/`, and content.
pub type File = (String, Vec<u8>);

fn crc(data: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(data);
    crc.sum()
}

/// Time and date of MS-DOS, in the zone of the computer.
fn dos_time() -> (u16, u16) {
    let now = hub_js::parse_date(&now_iso()).unwrap_or(0);
    let offset = zone::offset_millis(zone::system_zone(), now).unwrap_or(0);
    let text = hub_js::iso_string(now + offset).unwrap_or_default();
    let part = |from: usize, to: usize| -> u16 {
        text.get(from..to)
            .and_then(|part| part.parse().ok())
            .unwrap_or(0)
    };
    let time = part(11, 13) << 11 | part(14, 16) << 5 | part(17, 19) >> 1;
    let date = part(0, 4).saturating_sub(1980) << 9 | part(5, 7) << 5 | part(8, 10);
    (time, date)
}

fn put(out: &mut Vec<u8>, shorts: &[u16]) {
    shorts
        .iter()
        .for_each(|value| out.extend(value.to_le_bytes()));
}

fn put_long(out: &mut Vec<u8>, longs: &[u32]) {
    longs
        .iter()
        .for_each(|value| out.extend(value.to_le_bytes()));
}

pub fn build(files: &[File]) -> Result<Vec<u8>> {
    let internal = |_| ContractError::internal();
    let size = |length: usize| u32::try_from(length).map_err(|_| ContractError::internal());
    let (time, date) = dos_time();
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for (name, data) in files {
        let offset = size(out.len())?;
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data)?;
        let packed = encoder.finish()?;
        let sizes = [crc(data), size(packed.len())?, size(data.len())?];
        let length = u16::try_from(name.len()).map_err(internal)?;

        put_long(&mut out, &[LOCAL]);
        put(&mut out, &[VERSION, UTF8, DEFLATE, time, date]);
        put_long(&mut out, &sizes);
        put(&mut out, &[length, 0]);
        out.extend(name.as_bytes());
        out.extend(packed);

        put_long(&mut central, &[CENTRAL]);
        put(&mut central, &[VERSION, VERSION, UTF8, DEFLATE, time, date]);
        put_long(&mut central, &sizes);
        put(&mut central, &[length, 0, 0, 0, 0]);
        put_long(&mut central, &[REGULAR_FILE, offset]);
        central.extend(name.as_bytes());
    }
    let count = u16::try_from(files.len()).map_err(internal)?;
    let (at, length) = (size(out.len())?, size(central.len())?);
    out.extend(central);
    put_long(&mut out, &[END]);
    put(&mut out, &[0, 0, count, count]);
    put_long(&mut out, &[length, at]);
    put(&mut out, &[0]);
    Ok(out)
}

/// The files of the folder of a skill. Links and hidden files are left out: a link could lead
/// outside. `None` when the folder is not there.
pub fn collect(root: &Path) -> Result<Option<Vec<File>>> {
    if !fs::symlink_metadata(root).is_ok_and(|info| info.is_dir()) {
        return Ok(None);
    }
    let mut files = Vec::new();
    walk(root, "", &mut 0, &mut files)?;
    Ok(Some(files))
}

fn walk(folder: &Path, prefix: &str, total: &mut u64, files: &mut Vec<File>) -> Result<()> {
    let entries = fs::read_dir(folder)?;
    let mut entries: Vec<(String, PathBuf)> = entries
        .map(|entry| {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            Ok((name, entry.path()))
        })
        .collect::<std::io::Result<_>>()?;
    entries.sort_by(|(a, _), (b, _)| hub_js::sort_compare(a, b));
    for (name, path) in entries {
        if name.starts_with('.') {
            continue;
        }
        let info = fs::symlink_metadata(&path)?;
        if info.is_dir() {
            walk(&path, &format!("{prefix}{name}/"), total, files)?;
        } else if info.is_file() {
            *total += info.len();
            if *total > MAX_BYTES {
                let limit = MAX_BYTES / 1024 / 1024;
                return refuse(413, format!("la skill supera el tope de {limit} MB"));
            }
            files.push((format!("{prefix}{name}"), fs::read(&path)?));
        }
    }
    Ok(())
}

struct Entry {
    name: String,
    folder: bool,
    method: u16,
    crc: u32,
    packed: usize,
    size: usize,
    /// Of its local header.
    at: usize,
}

fn short(bytes: &[u8], at: usize) -> u16 {
    let found = bytes
        .get(at..at + 2)
        .and_then(|bytes| bytes.try_into().ok());
    found.map_or(0, u16::from_le_bytes)
}

fn long(bytes: &[u8], at: usize) -> u32 {
    let found = bytes
        .get(at..at + 4)
        .and_then(|bytes| bytes.try_into().ok());
    found.map_or(0, u32::from_le_bytes)
}

/// Why a name could be written outside its folder.
fn unsafe_name(name: &str) -> Option<&'static str> {
    let bytes = name.as_bytes();
    let drive = bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':');
    let path = name.strip_suffix('/').unwrap_or(name);
    if name.contains('\\') {
        Some("usa \\ como separador")
    } else if name.contains('\0') {
        Some("contiene NUL")
    } else if name.starts_with('/') || drive {
        Some("es absoluta")
    } else if path.split('/').any(|part| ["", ".", ".."].contains(&part)) {
        Some("sale de la carpeta o tiene segmentos vacíos")
    } else {
        None
    }
}

/// The central directory, checked whole before any content is read.
fn entries(archive: &[u8]) -> Result<Vec<Entry>> {
    const DAMAGED: &str = "el directorio central del ZIP está dañado";
    const ZIP64: &str = "ZIP64 no está soportado";
    let bad = |message: &str| refuse(422, message);
    let last = archive.len().checked_sub(22);
    let end = last.and_then(|last| {
        let first = last.saturating_sub(0xffff);
        (first..=last).rev().find(|at| long(archive, *at) == END)
    });
    let Some(end) = end else {
        return bad("el archivo no es un ZIP");
    };
    let count = short(archive, end + 10);
    let (length, start) = (long(archive, end + 12), long(archive, end + 16));
    if count == u16::MAX || length == u32::MAX || start == u32::MAX {
        return bad(ZIP64);
    }
    if short(archive, end + 4) != 0
        || short(archive, end + 6) != 0
        || short(archive, end + 8) != count
    {
        return bad("los ZIP en varias partes no están soportados");
    }
    if usize::from(count) > SKILL_ZIP_MAX_ENTRIES {
        let message = format!("el ZIP tiene más de {SKILL_ZIP_MAX_ENTRIES} entradas");
        return refuse(413, message);
    }
    let (length, start) = (length as usize, start as usize);
    if start + length > end {
        return bad(DAMAGED);
    }
    let mut found: Vec<Entry> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let (mut at, mut total) = (start, 0);
    for _ in 0..count {
        if at + 46 > end || long(archive, at) != CENTRAL {
            return bad(DAMAGED);
        }
        let lengths = [28, 30, 32].map(|field| usize::from(short(archive, at + field)));
        let next = at + 46 + lengths.iter().sum::<usize>();
        if next > end {
            return bad(DAMAGED);
        }
        let name = archive
            .get(at + 46..at + 46 + lengths[0])
            .unwrap_or_default();
        let Ok(name) = std::str::from_utf8(name) else {
            return bad("el ZIP tiene nombres de archivo que no son UTF-8");
        };
        if let Some(reason) = unsafe_name(name) {
            let name = hub_js::stringify(&JsValue::String(head(name, 200)));
            return bad(&format!("ruta insegura en el ZIP ({reason}): {name}"));
        }
        if short(archive, at + 8) & 1 != 0 {
            return bad(&format!("el ZIP tiene entradas cifradas: {name}"));
        }
        if (long(archive, at + 38) >> 16) & 0o170_000 == 0o120_000 {
            return bad(&format!("el ZIP tiene enlaces simbólicos: {name}"));
        }
        let [packed, size, local] = [20, 24, 42].map(|field| long(archive, at + field));
        if [packed, size, local].contains(&u32::MAX) {
            return bad(ZIP64);
        }
        if local as usize >= start {
            return bad(DAMAGED);
        }
        // `SKILL.md` and `skill.md` are the same file on macOS and Windows.
        let path = name.strip_suffix('/').unwrap_or(name);
        let folded = ComposingNormalizerBorrowed::new_nfc().normalize(path);
        if !seen.insert(hub_js::lower(&folded).into_owned()) {
            return bad(&format!(
                "el ZIP repite la ruta {name} (sin distinguir mayúsculas)"
            ));
        }
        total += u64::from(size);
        if total > MAX_BYTES {
            let limit = MAX_BYTES / 1024 / 1024;
            let message = format!("el contenido del ZIP supera {limit} MB descomprimido");
            return refuse(413, message);
        }
        found.push(Entry {
            name: path.to_owned(),
            folder: name.ends_with('/'),
            method: short(archive, at + 10),
            crc: long(archive, at + 16),
            packed: packed as usize,
            size: size as usize,
            at: local as usize,
        });
        at = next;
    }
    Ok(found)
}

/// Never gives more than `limit` bytes, whatever the entry says of itself.
fn read(archive: &[u8], entry: &Entry, limit: usize) -> Result<Vec<u8>> {
    let name = &entry.name;
    let bad = |message: String| refuse(422, message);
    let too_big = || refuse(413, format!("{name} supera {} KB", limit / 1024));
    if entry.size > limit {
        return too_big();
    }
    if entry.at + 30 > archive.len() || long(archive, entry.at) != LOCAL {
        return bad(format!("la entrada {name} del ZIP está dañada"));
    }
    let lengths = [26, 28].map(|field| usize::from(short(archive, entry.at + field)));
    let start = entry.at + 30 + lengths[0] + lengths[1];
    let Some(raw) = archive.get(start..start + entry.packed) else {
        return bad(format!("la entrada {name} del ZIP está truncada"));
    };
    let mut data = Vec::new();
    match entry.method {
        0 => data.extend(raw),
        DEFLATE => {
            data.reserve_exact(limit + 1);
            let done = Decompress::new(false).decompress_vec(raw, &mut data, Finish);
            if data.len() > limit {
                return too_big();
            }
            if !matches!(done, Ok(Status::StreamEnd)) {
                return bad(format!("no se pudo descomprimir {name}"));
            }
        }
        method => {
            return bad(format!(
                "{name} usa un método de compresión no soportado ({method})"
            ));
        }
    }
    if data.len() != entry.size || crc(&data) != entry.crc {
        return bad(format!("{name} no coincide con su tamaño o CRC"));
    }
    Ok(data)
}

/// A skill read from an archive. The hub only keeps its `SKILL.md`.
pub struct Draft {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub body: String,
    /// The other files.
    pub ignored: Vec<String>,
}

/// What macOS adds to an archive.
fn junk(name: &str) -> bool {
    name == "__MACOSX"
        || name.starts_with("__MACOSX/")
        || name == ".DS_Store"
        || name.ends_with("/.DS_Store")
}

/// At the root or in a folder of the root.
fn is_skill(name: &str) -> bool {
    match name.rsplit_once('/') {
        None => name == SKILL_FILENAME,
        Some((folder, file)) => file == SKILL_FILENAME && !folder.contains('/'),
    }
}

pub fn draft(archive: &[u8]) -> Result<Draft> {
    let bad = |message: String| refuse(422, message);
    let mut files = entries(archive)?;
    files.retain(|entry| !entry.folder && !junk(&entry.name));
    let names = |entries: &[&Entry]| {
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        names.join(", ")
    };
    let found: Vec<&Entry> = files.iter().filter(|entry| is_skill(&entry.name)).collect();
    let skill = match found.as_slice() {
        [] => {
            return bad(format!(
                "el ZIP no tiene {SKILL_FILENAME} en la raíz ni en una carpeta de primer nivel"
            ));
        }
        [skill] => *skill,
        several => {
            let names = names(several);
            return bad(format!("el ZIP tiene más de un {SKILL_FILENAME}: {names}"));
        }
    };
    let prefix = skill.name.strip_suffix(SKILL_FILENAME).unwrap_or_default();
    let outside = files.iter().filter(|entry| !entry.name.starts_with(prefix));
    let outside: Vec<&Entry> = outside.take(5).collect();
    if !outside.is_empty() {
        let outside = names(&outside);
        return bad(format!(
            "todo el contenido del ZIP debe estar dentro de {prefix}; fuera: {outside}"
        ));
    }
    let Ok(text) = String::from_utf8(read(archive, skill, SKILL_MD_MAX_BYTES)?) else {
        return bad(format!("{SKILL_FILENAME} no es texto UTF-8"));
    };
    let parsed = parse_frontmatter(&text);
    if parsed.fields.is_empty() {
        return bad(format!(
            "{SKILL_FILENAME} no empieza con un frontmatter --- … ---"
        ));
    }
    let field = |name: &str| {
        let value = parsed.fields.get(name).and_then(|value| value.as_str());
        trimmed(value.unwrap_or_default()).to_owned()
    };
    let (name, description, title) = (field("name"), field("description"), field("title"));
    for (field, value) in [("name", &name), ("description", &description)] {
        if value.is_empty() {
            return bad(format!(
                "el frontmatter de {SKILL_FILENAME} no tiene {field}"
            ));
        }
    }
    let mut body = parsed.body.as_str();
    while let Some(rest) = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
    {
        body = rest;
    }
    let others = files.iter().filter(|entry| !std::ptr::eq(*entry, skill));
    let mut ignored: Vec<String> = others
        .map(|entry| entry.name[prefix.len()..].to_owned())
        .collect();
    ignored.sort_by(|a, b| hub_js::sort_compare(a, b));
    Ok(Draft {
        display_name: if title.is_empty() {
            name.clone()
        } else {
            title
        },
        name,
        description,
        body: body.to_owned(),
        ignored,
    })
}
