//! The part of a file the hub takes care of, and its digest as 1.0.x records it.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use base64::Engine as _;
use hub_js::{JsString, JsValue, KeyOrder};
use sha2::{Digest, Sha256};

use super::toml;

use crate::js::{object, text};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionKind {
    JsonValue,
    JsonPrefixedList,
    JsonHooks,
    TomlTable,
    Tree,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub kind: RegionKind,
    pub key_path: Vec<String>,
    pub prefix: String,
}

impl Region {
    pub fn new(kind: RegionKind, key_path: &[&str], prefix: &str) -> Self {
        Self {
            kind,
            key_path: key_path.iter().map(|key| (*key).to_owned()).collect(),
            prefix: prefix.to_owned(),
        }
    }

    pub fn tree() -> Self {
        Self::new(RegionKind::Tree, &[], "")
    }

    pub fn label(&self) -> String {
        let dotted = self.key_path.join(".");
        if self.kind == RegionKind::JsonPrefixedList {
            format!("{dotted}[{}*]", self.prefix)
        } else if dotted.is_empty() {
            "<archivo>".into()
        } else {
            dotted
        }
    }

    pub fn manifest_key(&self, path: &Path) -> String {
        let kind = match self.kind {
            RegionKind::JsonValue => "json_value",
            RegionKind::JsonPrefixedList => "json_prefixed_list",
            RegionKind::JsonHooks => "json_hooks",
            RegionKind::TomlTable => "toml_table",
            RegionKind::Tree => "tree",
        };
        format!(
            "{}#{kind}:{}:{}",
            path.display(),
            self.key_path.join("."),
            self.prefix
        )
    }
}

/// A file of the person that cannot be read or understood. The message carries no file content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable(pub String);

pub(crate) fn sha256(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// The `code` Node gives to an I/O failure.
pub(crate) fn error_code(error: &std::io::Error) -> &'static str {
    match error.kind() {
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::IsADirectory => "EISDIR",
        ErrorKind::NotADirectory => "ENOTDIR",
        ErrorKind::InvalidData => "EILSEQ",
        ErrorKind::ReadOnlyFilesystem => "EROFS",
        ErrorKind::StorageFull => "ENOSPC",
        _ => "desconocido",
    }
}

fn is_missing(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

pub(crate) fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|info| info.file_type().is_symlink())
}

/// The file that is read and written for a configuration path, links resolved so that they
/// survive. `None` only when nothing exists there.
pub(crate) fn config_file(path: &Path) -> Result<Option<std::path::PathBuf>, Unreadable> {
    let linked = is_symlink(path);
    let found = if linked {
        hub_js::path::realpath_sync(path)
    } else {
        Ok(path.to_path_buf())
    };
    let found = found.and_then(|real| fs::metadata(&real).map(|info| (real, info)));
    match found {
        Ok((real, info)) if info.is_file() => Ok(Some(real)),
        Ok(_) => Err(Unreadable(format!(
            "{} no apunta a un archivo regular; el hub no lo toca",
            path.display()
        ))),
        Err(error) if is_missing(&error) && !linked => Ok(None),
        Err(error) => Err(Unreadable(format!(
            "{} no se pudo leer o es un enlace roto ({}); el hub no lo toca",
            path.display(),
            error_code(&error)
        ))),
    }
}

/// Bytes of a configuration file; `None` only when it does not exist.
pub(crate) fn config_bytes(path: &Path) -> Result<Option<Vec<u8>>, Unreadable> {
    let Some(real) = config_file(path)? else {
        return Ok(None);
    };
    match fs::read(real) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(unreadable(path, &error)),
    }
}

fn unreadable(path: &Path, error: &std::io::Error) -> Unreadable {
    Unreadable(format!(
        "{} no se pudo leer ({}); el hub no lo toca",
        path.display(),
        error_code(error)
    ))
}

/// The bytes as text without the BOM that Windows PowerShell 5.1 writes. A file that is not
/// UTF-8 is not edited, as writing it back would change the bytes of the person.
pub(crate) fn decode(path: &Path, bytes: Vec<u8>) -> Result<String, Unreadable> {
    let content =
        String::from_utf8(bytes).map_err(|_| unreadable(path, &ErrorKind::InvalidData.into()))?;
    Ok(content
        .strip_prefix('\u{feff}')
        .unwrap_or(&content)
        .to_owned())
}

pub(crate) fn config_text(path: &Path) -> Result<Option<String>, Unreadable> {
    config_bytes(path)?
        .map(|bytes| decode(path, bytes))
        .transpose()
}

/// The failure of a JSON file, with the position and without the text of the parser.
pub(crate) fn parse_failure(path: &Path, content: &str, error: &hub_js::Error) -> Unreadable {
    let position = match error {
        hub_js::Error::Syntax { offset } => content.get(..*offset).map(|before| {
            let row = before.split('\n').count();
            let column = before
                .rsplit('\n')
                .next()
                .map_or(0, |line| line.encode_utf16().count());
            format!(", fila {row}, columna {}", column + 1)
        }),
        _ => None,
    };
    Unreadable(format!(
        "{} no es JSON válido (json_parse_error{})",
        path.display(),
        position.unwrap_or_default()
    ))
}

fn parse_config(path: &Path, content: &str) -> Result<JsValue, Unreadable> {
    if content.trim().is_empty() {
        return Ok(JsValue::Object(Vec::new()));
    }
    hub_js::parse(content).map_err(|error| parse_failure(path, content, &error))
}

fn dig<'a>(mut value: &'a JsValue, key_path: &[String]) -> Option<&'a JsValue> {
    for key in key_path {
        value = value.get(key)?;
    }
    Some(value)
}

/// The text of a hook command, with the script of `-EncodedCommand` decoded next to it.
fn hook_text(command: &str) -> String {
    let lower = command.to_ascii_lowercase();
    let encoded = lower.find("-encodedcommand").and_then(|at| {
        let rest = command.get(at + "-encodedcommand".len()..)?;
        let word = rest.trim_start();
        if word.len() == rest.len() {
            return None;
        }
        let end = word
            .find(|c: char| !(c.is_ascii_alphanumeric() || "+/=".contains(c)))
            .unwrap_or(word.len());
        word.get(..end)
    });
    let decoded = encoded.and_then(|word| {
        let engine = base64::engine::general_purpose::GeneralPurpose::new(
            &base64::alphabet::STANDARD,
            base64::engine::GeneralPurposeConfig::new()
                .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
                .with_decode_allow_trailing_bits(true),
        );
        let bytes = engine.decode(word).ok()?;
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        Some(String::from_utf16_lossy(&units))
    });
    match decoded {
        Some(script) => format!("{command}\n{script}"),
        None => command.to_owned(),
    }
}

pub(crate) fn is_hub_hook(group: &JsValue) -> bool {
    let Some(JsValue::Array(hooks)) = group.get("hooks") else {
        return false;
    };
    hooks.iter().any(is_hub_command)
}

/// One hook of a group.
pub(crate) fn is_hub_command(hook: &JsValue) -> bool {
    hook.get("command")
        .and_then(JsValue::as_str_units)
        .map(JsString::to_string_lossy)
        .is_some_and(|command| hook_text(&command).contains("--agenthub-memory-hook"))
}

/// The part of a parsed configuration that a region owns.
fn owned(document: &JsValue, region: &Region) -> Option<JsValue> {
    let found = dig(document, &region.key_path);
    match region.kind {
        RegionKind::JsonValue => found.cloned(),
        RegionKind::JsonHooks => {
            let JsValue::Object(events) = found? else {
                return None;
            };
            let mine: Vec<_> = events
                .iter()
                .filter_map(|(event, groups)| {
                    let JsValue::Array(groups) = groups else {
                        return None;
                    };
                    let own: Vec<_> = groups.iter().filter(|g| is_hub_hook(g)).cloned().collect();
                    (!own.is_empty()).then(|| (event.clone(), JsValue::Array(own)))
                })
                .collect();
            (!mine.is_empty()).then_some(JsValue::Object(mine))
        }
        RegionKind::JsonPrefixedList => {
            let JsValue::Array(items) = found? else {
                return None;
            };
            let prefix: Vec<u16> = region.prefix.encode_utf16().collect();
            let mut mine: Vec<JsString> = items
                .iter()
                .filter_map(JsValue::as_str_units)
                .filter(|item| item.units().starts_with(&prefix))
                .cloned()
                .collect();
            mine.sort();
            (!mine.is_empty())
                .then(|| JsValue::Array(mine.into_iter().map(JsValue::String).collect()))
        }
        RegionKind::TomlTable | RegionKind::Tree => None,
    }
}

/// Fingerprint of a file, a link or a directory of files.
fn tree(path: &Path) -> Result<Option<JsValue>, Unreadable> {
    let failed = |error: std::io::Error| unreadable(path, &error);
    let link = |path: &Path| {
        fs::read_link(path)
            .map(|target| target.to_string_lossy().into_owned())
            .map_err(failed)
    };
    let Ok(info) = fs::symlink_metadata(path) else {
        return Ok(None);
    };
    if info.file_type().is_symlink() {
        return Ok(Some(object([("symlink", text(&link(path)?))])));
    }
    if !info.is_dir() {
        let digest = sha256(&fs::read(path).map_err(failed)?);
        return Ok(Some(object([("file", text(&digest))])));
    }
    let mut entries = Vec::new();
    for (relative, child) in files_under(path).map_err(failed)? {
        let digest = if is_symlink(&child) {
            format!("symlink:{}", link(&child)?)
        } else {
            sha256(&fs::read(&child).map_err(failed)?)
        };
        entries.push((JsString::from(relative.as_str()), text(&digest)));
    }
    Ok(Some(object([("tree", JsValue::Object(entries))])))
}

/// Every file and link below a directory, with its path relative to it, `/` separated. Links are
/// not followed.
pub(crate) fn files_under(root: &Path) -> std::io::Result<Vec<(String, std::path::PathBuf)>> {
    let mut found = Vec::new();
    let mut pending = vec![(String::new(), root.to_path_buf())];
    while let Some((prefix, directory)) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let relative = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type()?.is_dir() {
                pending.push((format!("{relative}/"), entry.path()));
            } else {
                found.push((relative, entry.path()));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The content of a region on disk; `None` when there is nothing of the hub there.
pub fn read_region(path: &Path, region: &Region) -> Result<Option<JsValue>, Unreadable> {
    if region.kind == RegionKind::Tree {
        return tree(path);
    }
    let Some(content) = config_text(path)? else {
        return Ok(None);
    };
    parsed_region(path, &content, region)
}

fn parsed_region(
    path: &Path,
    content: &str,
    region: &Region,
) -> Result<Option<JsValue>, Unreadable> {
    if region.kind == RegionKind::TomlTable {
        return Ok(toml::lookup(&toml::parse(path, content)?, &region.key_path));
    }
    Ok(owned(&parse_config(path, content)?, region))
}

pub fn digest(value: Option<&JsValue>) -> Option<String> {
    match value {
        None | Some(JsValue::Null) => None,
        Some(value) => Some(sha256(
            hub_js::canonical(value, KeyOrder::CodeUnits).as_bytes(),
        )),
    }
}

pub fn region_digest(path: &Path, region: &Region) -> Result<Option<String>, Unreadable> {
    Ok(digest(read_region(path, region)?.as_ref()))
}

/// The digest a region has once a file holds `content`.
pub(crate) fn content_digest(
    path: &Path,
    content: &str,
    region: &Region,
) -> Result<Option<String>, Unreadable> {
    if region.kind == RegionKind::Tree {
        let file = object([("file", text(&sha256(content.as_bytes())))]);
        return Ok(digest(Some(&file)));
    }
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    Ok(digest(parsed_region(path, content, region)?.as_ref()))
}
