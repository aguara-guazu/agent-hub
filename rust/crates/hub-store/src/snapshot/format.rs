//! Manifest validation and signature.

use crate::{Error, Result, Secret};
use hmac::{Hmac, Mac};
use hub_js::{JsString, JsValue, KeyOrder, canonical, parse, parse_date};
use sha2::Sha256;
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path};

pub const MAGIC: &[u8] = b"AHUBSNAP1\n";
pub const FORMAT: &str = "agenthub-snapshot-v1";
pub const MAX_MANIFEST_BYTES: u32 = 64 * 1024 * 1024;
pub const MAX_ENTRY_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub const SNAPSHOT_DATABASES: [&str; 3] = ["memory.sqlite", "hub.db", "decisions.sqlite"];

const DIRECTORIES: [&str; 3] = ["originals", "recordings", "desktop-recordings"];
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    Zstd,
    Gzip,
}

impl Compression {
    pub fn name(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Database,
    Original,
    Recording,
}

impl EntryKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Database => "database",
            Self::Original => "original",
            Self::Recording => "recording",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
    /// `None` when the manifest does not hold a safe integer; `verify` rejects it.
    pub offset: Option<u64>,
    pub length: u64,
    pub sha256: String,
    pub raw_sha256: String,
    pub raw_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct DatabaseEntry {
    pub name: String,
    pub entry: String,
    /// The whole record, with `counts` and the inspection results.
    pub record: JsValue,
}

/// A manifest that passed the header checks. Reading it does not authenticate it.
#[derive(Debug, Clone)]
pub struct Manifest {
    /// As stored, with unknown fields: the signature covers all of them.
    pub value: JsValue,
    pub id: String,
    pub generation: String,
    pub created_at: String,
    pub compression: Compression,
    pub directories: Vec<String>,
    pub entries: Vec<Entry>,
    pub databases: Vec<DatabaseEntry>,
    /// File offset of the first entry.
    pub data_start: u64,
}

fn invalid() -> Error {
    Error::rejected("snapshot_manifest_invalid")
}

fn escape() -> Error {
    Error::rejected("snapshot_path_escape")
}

fn string(value: Option<&JsValue>) -> Option<String> {
    match value? {
        JsValue::String(text) => Some(text.to_string_lossy()),
        _ => None,
    }
}

/// `Number.isSafeInteger(x) && x >= 0`.
fn count(value: Option<&JsValue>) -> Option<u64> {
    match value? {
        JsValue::Number(x) if x.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER).contains(x) =>
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Some(*x as u64)
        }
        _ => None,
    }
}

fn truthy(value: &JsValue) -> bool {
    match value {
        JsValue::Null => false,
        JsValue::Bool(flag) => *flag,
        JsValue::Number(x) => *x != 0.0 && !x.is_nan(),
        JsValue::String(text) => !text.units().is_empty(),
        _ => true,
    }
}

pub(crate) fn is_snapshot_id(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

fn is_key_id(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Splits an entry name into components that stay inside the directory they are joined to.
///
/// Each component must also be a single plain component of a local path, which rejects the drive
/// prefixes that `Path::join` would honour on Windows.
pub fn safe_entry_name(name: &str) -> Result<Vec<&str>> {
    let drive = matches!(name.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
    if name.is_empty() || name.starts_with('/') || name.contains(['\0', '\\']) || drive {
        return Err(escape());
    }
    let parts: Vec<&str> = name.split('/').collect();
    let plain = |part: &&str| {
        let mut components = Path::new(part).components();
        matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(only)), None) if only == *part
        )
    };
    if !parts.iter().all(plain) {
        return Err(escape());
    }
    Ok(parts)
}

/// Fills `buffer` from the file; what lies past the end stays zero.
fn read_padded(file: &mut File, buffer: &mut [u8]) -> Result<()> {
    let mut filled = 0;
    while let Some(rest) = buffer.get_mut(filled..).filter(|rest| !rest.is_empty()) {
        match file.read(rest)? {
            0 => break,
            read => filled += read,
        }
    }
    Ok(())
}

/// Reads and validates the header, with the checks and error codes of `readHeader`.
pub fn read_header(file: &mut File) -> Result<Manifest> {
    file.seek(SeekFrom::Start(0))?;
    let mut magic = [0; MAGIC.len()];
    read_padded(file, &mut magic)?;
    if magic != MAGIC {
        return Err(Error::rejected("snapshot_format_invalid"));
    }
    let mut size = [0; 4];
    read_padded(file, &mut size)?;
    let length = u32::from_le_bytes(size);
    if !(2..=MAX_MANIFEST_BYTES).contains(&length) {
        return Err(invalid());
    }
    let mut data = vec![0; length as usize];
    read_padded(file, &mut data)?;
    let value = parse(&String::from_utf8_lossy(&data)).map_err(|_| invalid())?;
    let data_start = MAGIC.len() as u64 + 4 + u64::from(length);
    validate(value, data_start)
}

pub(super) fn validate(value: JsValue, data_start: u64) -> Result<Manifest> {
    let field = |key: &str| value.get(key);
    let list = |key: &str| match field(key) {
        Some(JsValue::Array(items)) => Ok(items.as_slice()),
        _ => Err(invalid()),
    };
    if string(field("format")).as_deref() != Some(FORMAT)
        || !matches!(field("version"), Some(JsValue::Number(x)) if *x == 1.0)
    {
        return Err(invalid());
    }
    let entries = list("entries")?;
    let databases = list("databases")?;
    let compression = match string(field("compression")).as_deref() {
        Some("zstd") => Compression::Zstd,
        Some("gzip") => Compression::Gzip,
        _ => return Err(invalid()),
    };
    let directories = list("directories")?;
    let uuid = |key: &str| {
        string(field(key))
            .filter(|text| is_snapshot_id(text))
            .ok_or_else(invalid)
    };
    let id = uuid("id")?;
    let generation = uuid("generation")?;
    let created_at = string(field("created_at"))
        .filter(|text| parse_date(text).is_some())
        .ok_or_else(invalid)?;
    if count(field("total_bytes")).is_none() || count(field("total_uncompressed")).is_none() {
        return Err(invalid());
    }
    let directories = validate_directories(directories)?;
    if let Some(auth) = field("auth") {
        if string(auth.get("algorithm")).as_deref() != Some("hmac-sha256")
            || string(auth.get("value")).is_none()
        {
            return Err(invalid());
        }
        if auth.get("key_id").is_some()
            && !string(auth.get("key_id")).is_some_and(|id| is_key_id(&id))
        {
            return Err(invalid());
        }
    }
    let entries = validate_entries(entries, &directories)?;
    let databases = validate_databases(databases, field("absent_databases"), &entries)?;
    Ok(Manifest {
        id,
        generation,
        created_at,
        compression,
        directories,
        entries,
        databases,
        data_start,
        value,
    })
}

fn validate_directories(directories: &[JsValue]) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for directory in directories {
        let name = string(Some(directory))
            .filter(|name| DIRECTORIES.contains(&name.as_str()) && !names.contains(name))
            .ok_or_else(invalid)?;
        names.push(name);
    }
    Ok(names)
}

fn validate_entries(entries: &[JsValue], directories: &[String]) -> Result<Vec<Entry>> {
    let mut seen: HashSet<JsString> = HashSet::new();
    let mut out = Vec::new();
    for entry in entries {
        let Some(JsValue::String(units)) = entry.get("name") else {
            return Err(invalid());
        };
        let kind = match string(entry.get("kind")).as_deref() {
            Some("database") => EntryKind::Database,
            Some("original") => EntryKind::Original,
            Some("recording") => EntryKind::Recording,
            _ => return Err(invalid()),
        };
        let name = units.to_string_lossy();
        safe_entry_name(&name)?;
        let under = |directory: &str| {
            name.strip_prefix(directory)
                .is_some_and(|rest| rest.starts_with('/'))
        };
        let placed = match kind {
            EntryKind::Database => under("databases"),
            EntryKind::Original => under("originals"),
            EntryKind::Recording => under("recordings") || under("desktop-recordings"),
        };
        if !placed
            || (kind != EntryKind::Database && !directories.iter().any(|d| under(d)))
            || !seen.insert(units.clone())
        {
            return Err(invalid());
        }
        let (Some(length), Some(raw_bytes), Some(sha256), Some(raw_sha256)) = (
            count(entry.get("length")),
            count(entry.get("raw_bytes")),
            string(entry.get("sha256")),
            string(entry.get("raw_sha256")),
        ) else {
            return Err(invalid());
        };
        out.push(Entry {
            name,
            kind,
            offset: count(entry.get("offset")),
            length,
            sha256,
            raw_sha256,
            raw_bytes,
        });
    }
    Ok(out)
}

fn validate_databases(
    databases: &[JsValue],
    absent: Option<&JsValue>,
    entries: &[Entry],
) -> Result<Vec<DatabaseEntry>> {
    let known = |value: Option<&JsValue>| {
        string(value)
            .filter(|name| SNAPSHOT_DATABASES.contains(&name.as_str()))
            .ok_or_else(invalid)
    };
    let absent = match absent {
        None | Some(JsValue::Null) => Vec::new(),
        Some(JsValue::Array(names)) => names
            .iter()
            .map(|name| known(Some(name)))
            .collect::<Result<Vec<_>>>()?,
        Some(_) => return Err(invalid()),
    };
    let present = databases
        .iter()
        .map(|database| known(database.get("name")))
        .collect::<Result<Vec<_>>>()?;
    let distinct: HashSet<&String> = present.iter().chain(&absent).collect();
    if distinct.len() != present.len() + absent.len() || distinct.len() != SNAPSHOT_DATABASES.len()
    {
        return Err(invalid());
    }
    databases
        .iter()
        .zip(present)
        .map(|(record, name)| {
            let entry = string(record.get("entry")).ok_or_else(invalid)?;
            let listed = entries
                .iter()
                .any(|item| item.name == entry && item.kind == EntryKind::Database);
            if !listed
                || string(record.get("sha256")).is_none()
                || string(record.get("raw_sha256")).is_none()
                || entry != format!("databases/{name}")
            {
                return Err(invalid());
            }
            Ok(DatabaseEntry {
                name,
                entry,
                record: record.clone(),
            })
        })
        .collect()
}

fn unsigned(manifest: &JsValue) -> JsValue {
    match manifest {
        JsValue::Object(fields) => {
            let auth = JsString::from("auth");
            JsValue::Object(
                fields
                    .iter()
                    .filter(|(key, _)| *key != auth)
                    .cloned()
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

fn digest(manifest: &JsValue, key: &[u8; 32], order: KeyOrder) -> Result<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key)
        .map_err(|_| Error::rejected("snapshot_auth_invalid"))?;
    mac.update(canonical(manifest, order).as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

fn signing_source(key_id: &str) -> &'static str {
    if key_id.starts_with("local_") {
        "vault"
    } else if key_id == "env" {
        "env"
    } else {
        "keychain"
    }
}

/// The hexadecimal signature of a manifest, ignoring any `auth` it already has.
pub fn sign(manifest: &JsValue, key: &Secret<[u8; 32]>) -> Result<String> {
    digest(&unsigned(manifest), key.expose(), KeyOrder::Locale)
}

/// `verifyAuth`. The stored signature is compared as text, so only lower case hex matches.
///
/// Key order by UTF-16 code units is accepted besides the collation order 1.0.1 signs with.
pub fn is_authentic(manifest: &JsValue, key: &Secret<[u8; 32]>) -> bool {
    let auth = |name: &str| manifest.get("auth").and_then(|auth| auth.get(name));
    if string(auth("algorithm")).as_deref() != Some("hmac-sha256") {
        return false;
    }
    let Some(value) = string(auth("value")).filter(|value| !value.is_empty()) else {
        return false;
    };
    if let Some(signing) = manifest.get("signing_key").filter(|v| truthy(v)) {
        let Some(key_id) = string(auth("key_id")).filter(|id| !id.is_empty()) else {
            return false;
        };
        if string(signing.get("id")).as_deref() != Some(key_id.as_str())
            || string(signing.get("source")).as_deref() != Some(signing_source(&key_id))
        {
            return false;
        }
    }
    let unsigned = unsigned(manifest);
    [KeyOrder::Locale, KeyOrder::CodeUnits]
        .into_iter()
        .any(|order| {
            digest(&unsigned, key.expose(), order).is_ok_and(|expected| {
                expected.len() == value.len()
                    && expected
                        .bytes()
                        .zip(value.bytes())
                        .fold(0, |diff, (a, b)| diff | (a ^ b))
                        == 0
            })
        })
}
