//! Files kept as a source: the file itself is the original, and what the person says of it is the
//! text.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hub_contracts::error::check;
use hub_contracts::memory::{id, instant, local_path};
use hub_contracts::schema::{
    Schema, array, boolean, coerced_number, number, object, one_of, string,
};
use hub_contracts::{ContractError, schema};
use hub_js::JsValue;
use hub_store::Transaction;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::ai::{Infer, PdfPage};
use crate::cancel::Cancel;
use crate::data::{Data, js, object as value, string as text_of};
use crate::error::Result;
use crate::module::{Body, Response};
use crate::projects::entities::{distinct, link};
use crate::projects::sources::{self, FRAGMENT_UNITS, prepare_parts};
use crate::sql::{one, text};
use crate::store::Store;
use crate::transcriptions::transcript::{Part, parse_transcript, split_text};

const MAX_BYTES: usize = 25_000_000;
const MAX_TEXT_BYTES: usize = 5_000_000;
/// Limit of what is sent inside an answer.
const MAX_INLINE_BYTES: usize = 5_000_000;
const MAX_PDF_PAGES: u32 = 200;
/// The most fragments `IMPORT_INPUT` takes.
const MOST_FRAGMENTS: usize = 20_000;
const FORMAT: &str = "agenthub-file-v1";

static FILENAME: LazyLock<Schema> = LazyLock::new(|| {
    let name = string().min(1).max(255);
    name.regex(r"^[^/\\\x00-\x1f\x7f]+$")
});

fn ends_after_start(annotation: &Value) -> std::result::Result<bool, &'static str> {
    let at = |key: &str| annotation[key].as_f64();
    Ok(match (at("offset_ms"), at("end_offset_ms")) {
        (_, None) => true,
        (Some(start), Some(end)) => end >= start,
        (None, Some(_)) => false,
    })
}

fn has_one_content(input: &Value) -> std::result::Result<bool, &'static str> {
    let path = input["path"].as_str().is_some_and(|path| !path.is_empty());
    Ok(path == input["data_base64"].is_null())
}

fn is_titled(input: &Value) -> std::result::Result<bool, &'static str> {
    Ok(input["infer_metadata"] == true || !input["title"].is_null())
}

fn annotation() -> Schema {
    let side = || number().positive().max(1);
    let region = object(vec![
        ("x", number().min(0).max(1)),
        ("y", number().min(0).max(1)),
        ("width", side()),
        ("height", side()),
    ]);
    object(vec![
        ("text", string().trim().min(1).max(100_000)),
        ("offset_ms", number().int().min(0).optional()),
        ("end_offset_ms", number().int().min(0).optional()),
        ("page", number().int().positive().optional()),
        ("region", region.strict().optional()),
    ])
    .strict()
    .refine_with(ends_after_start, "El final debe ser posterior al comienzo")
}

pub static IMPORT_FILE: LazyLock<Schema> = LazyLock::new(|| {
    let encoded = u32::try_from(MAX_BYTES.div_ceil(3) * 4).unwrap_or(u32::MAX);
    object(vec![
        ("path", string().max(4000).optional()),
        ("filename", FILENAME.clone().optional()),
        ("data_base64", string().max(encoded).optional()),
        ("title", string().trim().min(1).max(500).optional()),
        ("description", string().max(100_000).default("")),
        (
            "kind",
            one_of(&["document", "meeting", "note"]).default("document"),
        ),
        ("external_id", string().min(1).max(1024).optional()),
        ("project_ids", array(id()).max(100).default(json!([]))),
        ("occurred_at", instant().optional()),
        (
            "annotations",
            array(annotation()).max(2000).default(json!([])),
        ),
        // Title, external_id and description are provisional: the worker takes them from the
        // content.
        ("infer_metadata", boolean().default(false)),
    ])
    .strict()
    .refine_with(
        has_one_content,
        "Enviá una ruta local o contenido base64, no ambos",
    )
    .refine_with(is_titled, "Indicá el título del archivo")
});
pub static GET_FILE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("version_id", id()),
        ("page", number().int().min(1).max(MAX_PDF_PAGES).optional()),
        ("include_content", boolean().default(false)),
    ])
    .strict()
});
static PAGE_PARAMS: LazyLock<Schema> = LazyLock::new(|| {
    let page = coerced_number().int().min(1).max(MAX_PDF_PAGES);
    schema::object(vec![("version", id()), ("page", page)])
});

fn has_extension(name: &str, extensions: &[&str]) -> bool {
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    extension.is_some_and(|own| extensions.iter().any(|one| own.eq_ignore_ascii_case(one)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Utf8,
    Utf16Little,
    Utf16Big,
}

fn byte_order_mark(data: &[u8]) -> Option<Mark> {
    match data {
        [0xef, 0xbb, 0xbf, ..] => Some(Mark::Utf8),
        [0xff, 0xfe, ..] => Some(Mark::Utf16Little),
        [0xfe, 0xff, ..] => Some(Mark::Utf16Big),
        _ => None,
    }
}

fn utf16(data: &[u8], unit: fn([u8; 2]) -> u16) -> Option<String> {
    let (pairs, rest) = data.as_chunks::<2>();
    let units = pairs.iter().map(|pair| unit(*pair));
    let decoded: std::result::Result<String, _> = char::decode_utf16(units).collect();
    decoded.ok().filter(|_| rest.is_empty())
}

/// The bytes 0x80 to 0x9f of Windows-1252; the others are the first characters of Unicode.
const WINDOWS_1252: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];

fn windows_1252(data: &[u8]) -> String {
    let char = |byte: &u8| {
        let special = byte.checked_sub(0x80).map(usize::from);
        let special = special.and_then(|at| WINDOWS_1252.get(at));
        special.copied().unwrap_or(char::from(*byte))
    };
    data.iter().map(char).collect()
}

/// Text of a file named as text, or `None` when it has to be kept as binary. Without a mark the
/// content must be UTF-8, except in the files that Notepad and Excel save in the code page of the
/// system. UTF-16 and Windows-1252 accept almost any bytes, so there a control character other than
/// a space tells a binary.
pub fn file_text(data: &[u8], name: &str) -> Option<String> {
    const TEXT: [&str; 10] = [
        "txt", "md", "csv", "tsv", "json", "yaml", "yml", "log", "vtt", "srt",
    ];
    const CODE_PAGE: [&str; 3] = ["txt", "csv", "tsv"];
    if !has_extension(name, &TEXT) || data.len() > MAX_TEXT_BYTES {
        return None;
    }
    let decoded = match byte_order_mark(data) {
        Some(Mark::Utf8) => return String::from_utf8(data[3..].to_vec()).ok(),
        Some(Mark::Utf16Little) => utf16(&data[2..], u16::from_le_bytes)?,
        Some(Mark::Utf16Big) => utf16(&data[2..], u16::from_be_bytes)?,
        None => match std::str::from_utf8(data) {
            Ok(text) => return Some(text.to_owned()),
            Err(_) if has_extension(name, &CODE_PAGE) => windows_1252(data),
            Err(_) => return None,
        },
    };
    let control = |c: char| matches!(c, '\0'..='\u{8}' | '\u{e}'..='\u{1f}' | '\u{7f}');
    Some(decoded).filter(|text| !text.contains(control))
}

/// Tells the type by the content; the name only decides what the content does not.
pub(crate) fn mime(data: &[u8], name: &str) -> &'static str {
    // The mark of UTF-16 is also how an MPEG audio frame may start.
    if byte_order_mark(data) == Some(Mark::Utf16Little) && file_text(data, name).is_some() {
        return "text/plain";
    }
    let at = |from: usize, bytes: &[u8]| {
        data.get(from..from + bytes.len())
            .is_some_and(|found| found == bytes)
    };
    match data {
        [137, b'P', b'N', b'G', 13, 10, 26, 10, ..] => "image/png",
        [255, 216, 255, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
        _ if at(0, b"RIFF") && at(8, b"WEBP") => "image/webp",
        _ if at(0, b"RIFF") && at(8, b"WAVE") => "audio/wav",
        [b'I', b'D', b'3', ..] | [255, 224..=255, ..] => "audio/mpeg",
        _ if at(0, b"OggS") => "audio/ogg",
        _ if at(0, b"fLaC") => "audio/flac",
        _ if at(4, b"ftyp") => match has_extension(name, &["m4a", "m4b"]) {
            true => "audio/mp4",
            false => "video/mp4",
        },
        [0x1a, 0x45, 0xdf, 0xa3, ..] => match has_extension(name, &["weba", "opus"]) {
            true => "audio/webm",
            false => "video/webm",
        },
        _ if at(0, b"%PDF-") => "application/pdf",
        _ if file_text(data, name).is_some() => "text/plain",
        _ => "application/octet-stream",
    }
}

fn decode(encoded: &str) -> Result<Vec<u8>, ContractError> {
    let decoded = STANDARD
        .decode(encoded)
        .ok()
        .filter(|_| !encoded.is_empty());
    let data = decoded.ok_or_else(|| ContractError::new(422, "Base64 inválido"))?;
    check(data.len() <= MAX_BYTES, "El archivo supera 25 MB", 422)?;
    Ok(data)
}

fn digest(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn filename(name: &str) -> Result<String, ContractError> {
    FILENAME.parse(Some(&Value::from(name)))?;
    Ok(name.to_owned())
}

/// Reads a file of the person. What is not a regular one is neither waited for nor read.
fn read_local(path: &Path) -> Result<Vec<u8>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let regular = |found: &fs::Metadata| {
        let size = usize::try_from(found.len()).unwrap_or(usize::MAX);
        let valid = found.is_file() && size > 0 && size <= MAX_BYTES;
        let message = "Se requiere un archivo regular de hasta 25 MB";
        check(valid, message, 422).map(|()| size)
    };
    // Windows does not open a directory. Another file may take the place of this one before it is
    // opened.
    regular(&fs::metadata(path)?)?;
    let file = options.open(path)?;
    let found = file.metadata()?;
    let size = regular(&found)?;
    let mut data = Vec::with_capacity(size + 1);
    // Another process may make it grow in the meantime.
    file.take(found.len() + 1).read_to_end(&mut data)?;
    let message = "El archivo cambió durante la lectura; reintentá";
    check(data.len() == size, message, 422)?;
    Ok(data)
}

pub(crate) struct Attachment {
    pub(crate) data: Vec<u8>,
    pub(crate) name: String,
    pub(crate) mime: &'static str,
    sha256: String,
}

impl Attachment {
    fn new(data: Vec<u8>, name: String) -> Self {
        Self {
            mime: mime(&data, &name),
            sha256: digest(&data),
            data,
            name,
        }
    }

    fn describe(&self) -> Data {
        Data::new(Some(&value([
            ("filename", js(self.name.as_str())),
            ("mime_type", js(self.mime)),
            ("size", js(self.data.len())),
            ("sha256", js(self.sha256.as_str())),
        ])))
    }
}

fn received(input: &Value) -> Result<Attachment> {
    let name = input["filename"].as_str();
    let path = input["path"].as_str().filter(|path| !path.is_empty());
    let (data, name) = if let Some(path) = path {
        let message = "Use una ruta absoluta al archivo local (en Windows, con letra de unidad: \
                       C:\\Users\\...)";
        let path = local_path(path, message, cfg!(windows))?;
        let path = Path::new(&path);
        let own = || {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        };
        let name = name.map(str::to_owned).or_else(own);
        (read_local(path)?, name.unwrap_or_default())
    } else {
        let data = decode(input["data_base64"].as_str().unwrap_or_default())?;
        let missing = || ContractError::new(422, "Indicá el nombre del archivo");
        (data, name.ok_or_else(missing)?.to_owned())
    };
    Ok(Attachment::new(data, filename(&name)?))
}

/// The active file of the memory with this content.
fn same_file(sql: &Transaction<'_>, sha256: &str) -> Result<Option<[String; 3]>> {
    let row = one(
        sql,
        "SELECT s.entity_id,s.id AS source_id,s.current_version_id FROM sources s JOIN entities e \
         ON e.id=s.entity_id WHERE s.provider='manual' AND s.account='local' AND s.status='active' \
         AND e.data->'attachment'->>'sha256'=$1 LIMIT 1",
        &[sha256.into()],
    )?;
    let names = ["entity_id", "source_id", "current_version_id"];
    Ok(row.map(|row| names.map(|name| text(&row, name))))
}

/// The answer to an import, with the links that open what was imported.
fn located(mut answer: Data, attachment: &Data) -> JsValue {
    let named = |key: &str| answer.string(key).unwrap_or_default();
    let download = format!("/api/memory/files/{}", named("version_id"));
    let local = format!("/#/memory/entities/{}", named("entity_id"));
    answer.put("attachment".into(), attachment.value().clone());
    answer.set("download_url", download);
    answer.set("local_url", local);
    answer.into_value()
}

/// The description first, then the text of the file and last what the person marked in it.
fn parts(input: &Value, file: &Attachment, attachment: &Data, title: &str) -> Vec<Part> {
    let described = |own: &Data, annotation: bool| {
        let mut metadata = own.clone();
        metadata.put("attachment".into(), attachment.value().clone());
        metadata.set("annotation", annotation);
        metadata
    };
    let description = input["description"].as_str().unwrap_or_default();
    let heading = [title, description]
        .into_iter()
        .filter(|text| !text.is_empty());
    let mut parts = vec![Part {
        text: heading.collect::<Vec<_>>().join("\n").as_str().into(),
        metadata: described(&Data::default(), true),
        ..Part::default()
    }];
    let content = match file.mime {
        "text/plain" => file_text(&file.data, &file.name).unwrap_or_default(),
        _ => String::new(),
    };
    let cut = match content.as_str() {
        "" => Vec::new(),
        text if input["kind"] == "meeting" => parse_transcript(text),
        text => split_text(text, FRAGMENT_UNITS),
    };
    // One more than the most is refused like any number past it, and each one costs a copy of the
    // description of the file: a few megabytes of short lines would take gigabytes to be refused.
    let cut = cut.into_iter().take(MOST_FRAGMENTS + 1);
    parts.extend(cut.map(|part| {
        let mut metadata = described(&part.metadata, false);
        metadata.set("source_text", true);
        Part { metadata, ..part }
    }));
    let annotations = input["annotations"].as_array().into_iter().flatten();
    parts.extend(annotations.map(|annotation| {
        let mut metadata = described(&Data::default(), true);
        for key in ["end_offset_ms", "page", "region"] {
            if !annotation[key].is_null() {
                metadata.set(key, annotation[key].clone());
            }
        }
        Part {
            text: annotation["text"].as_str().unwrap_or_default().into(),
            offset_ms: annotation["offset_ms"].as_f64(),
            metadata,
            ..Part::default()
        }
    }));
    parts
}

pub async fn import(store: &Store, input: Value, author: &str) -> Result<JsValue> {
    let author = author.to_owned();
    let read = tokio::task::spawn_blocking(move || received(&input).map(|file| (input, file)));
    let lost = |_| hub_store::Error::rejected("worker_lost");
    let (input, file) = read.await.map_err(lost)??;
    let attachment = file.describe();
    let infer = input["infer_metadata"] == true;
    if infer {
        // The inferred name no longer carries the digest: the same file again only gains projects.
        let sha256 = file.sha256.clone();
        let existing = store.read(move |sql| same_file(sql, &sha256)).await?;
        if let Some([entity, source, version]) = existing {
            let own = Data::new(Some(&JsValue::from(&input))).strings("project_ids");
            for project in distinct(&own) {
                let raw = json!({ "from_id": entity, "to_id": project, "type": "project" });
                let author = author.clone();
                let linked = store.change(move |sql| link(sql, Some(&raw), &author));
                linked.await?;
            }
            let answer = value([
                ("entity_id", js(entity)),
                ("source_id", js(source)),
                ("version_id", js(version)),
                ("duplicate", js(true)),
                ("fragments", js(0)),
            ]);
            return Ok(located(Data::new(Some(&answer)), &attachment));
        }
    }
    let kept = attachment.clone();
    let work = move |store: &Store| {
        let title = input["title"].as_str().unwrap_or(&file.name);
        let parts = parts(&input, &file, &kept, title);
        let description = &input["description"];
        // What is said of a file is context given by the person, never a verified transcript. One
        // whose metadata is inferred follows the policy of remote processing; the file never leaves.
        let mut metadata = json!({ "attachment": kept.to_map() });
        if infer {
            metadata["infer_metadata"] = json!(true);
        } else {
            metadata["remote_processing"] = json!(false);
        }
        if !infer || description != "" {
            metadata["description"] = description.clone();
        }
        let mut original = json!({ "format": FORMAT });
        for (key, item) in kept.to_map() {
            original[key] = item;
        }
        original["data_base64"] = json!(STANDARD.encode(&file.data));
        let external = input["external_id"].as_str().map(str::to_owned);
        let mut import = json!({
            "kind": input["kind"],
            "title": title,
            "external_id": external.unwrap_or_else(|| format!("file:sha256:{}", file.sha256)),
            "project_ids": input["project_ids"],
            "metadata": metadata,
            "original": original,
        });
        if !input["occurred_at"].is_null() {
            import["occurred_at"] = input["occurred_at"].clone();
        }
        let prepared = prepare_parts(&import, parts)?;
        store.ingest_locked(prepared, &author, false)
    };
    let imported = store.with_originals(work).await?;
    Ok(located(Data::new(Some(&imported.json())), &attachment))
}

pub(crate) async fn attachment(store: &Store, version: &str) -> Result<Attachment> {
    let (directory, version) = (store.context.directory.clone(), version.to_owned());
    let read = move |sql: &Transaction<'_>| sources::original(sql, &directory, &version);
    let original = store.read(read).await?;
    let file = Data::new(original.get("original"));
    let content = text_of(file.get("data_base64"));
    let content = content.filter(|_| file.string("format").as_deref() == Some(FORMAT));
    let missing = || ContractError::new(404, "Esta versión no contiene un archivo adjunto");
    let data = decode(&content.ok_or_else(missing)?)?;
    let name = filename(&file.string("filename").unwrap_or_default())?;
    let found = Attachment::new(data, name);
    let intact = file.string("sha256").as_deref() == Some(found.sha256.as_str());
    check(intact, "El archivo no coincide con su hash", 409)?;
    Ok(found)
}

/// Describes the file of a version, or one page of it as an image.
pub async fn get(
    store: &Store,
    infer: &dyn Infer,
    input: &Value,
    cancel: &Cancel,
) -> Result<JsValue> {
    let version = input["version_id"].as_str().unwrap_or_default();
    let file = attachment(store, version).await?;
    let inline = input["include_content"] == true;
    let mut answer = file.describe();
    answer.set("version_id", version);
    let mut link = format!("/api/memory/files/{version}");
    let data = if let Some(number) = page_of(input) {
        let message = "La selección de página sólo corresponde a un PDF";
        check(file.mime == "application/pdf", message, 422)?;
        let page = infer.pdf_page(file.data, number, cancel).await?;
        let message = "La página supera 5 MB; usá su enlace de descarga";
        check(
            !inline || page.image.len() <= MAX_INLINE_BYTES,
            message,
            422,
        )?;
        answer.set("source_sha256", file.sha256);
        answer.set("sha256", digest(&page.image));
        answer.set("page", page.page);
        answer.set("pages", page.pages);
        answer.set("mime_type", "image/png");
        answer.set("filename", format!("{}.page-{number}.png", file.name));
        answer.set("size", page.image.len());
        link += &format!("/pages/{number}");
        page.image
    } else {
        let message = "Para archivos de más de 5 MB usá la descarga del original";
        check(!inline || file.data.len() <= MAX_INLINE_BYTES, message, 422)?;
        file.data
    };
    answer.set("download_url", link);
    if inline {
        answer.set("data_base64", STANDARD.encode(data));
    }
    Ok(answer.into_value())
}

fn page_of(input: &Value) -> Option<u32> {
    let page = input["page"].as_f64()?;
    (1..=MAX_PDF_PAGES).find(|number| f64::from(*number) == page)
}

/// `encodeURIComponent`.
fn encoded(name: &str) -> String {
    let kept = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte);
    let byte = |byte: u8| match kept(byte) {
        true => char::from(byte).to_string(),
        false => format!("%{byte:02X}"),
    };
    name.bytes().map(byte).collect()
}

fn sent(data: Vec<u8>, mime: &str) -> Response {
    Response {
        status: 200,
        headers: Vec::new(),
        body: Body::Bytes(data),
    }
    .header("Content-Type", mime)
    .header("X-Content-Type-Options", "nosniff")
    .header("Cache-Control", "no-store")
}

pub async fn download(store: &Store, version: &str) -> Result<Response> {
    let file = attachment(store, version).await?;
    let name = format!("attachment; filename*=UTF-8''{}", encoded(&file.name));
    Ok(sent(file.data, file.mime).header("Content-Disposition", name))
}

pub async fn download_page(
    store: &Store,
    infer: &dyn Infer,
    params: &Value,
    cancel: &Cancel,
) -> Result<Response> {
    let input = PAGE_PARAMS.parse(Some(params))?;
    let file = attachment(store, input["version"].as_str().unwrap_or_default()).await?;
    let pdf = file.mime == "application/pdf";
    check(pdf, "El archivo no es un PDF", 422)?;
    let number = page_of(&input).ok_or_else(ContractError::internal)?;
    let PdfPage { image, .. } = infer.pdf_page(file.data, number, cancel).await?;
    Ok(sent(image, "image/png"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_more_fragments_are_built_than_the_import_can_refuse() {
        let lines = "a: b\n".repeat(100_000);
        let file = Attachment::new(lines.into_bytes(), "a.txt".to_owned());
        let built = parts(&json!({ "kind": "meeting" }), &file, &file.describe(), "a");
        assert_eq!(built.len(), MOST_FRAGMENTS + 2);
    }
}
