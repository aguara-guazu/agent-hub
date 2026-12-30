//! Which stored files are to be read with the local models.

use hub_contracts::check;
use hub_js::JsValue;
use hub_store::Transaction;
use serde_json::Value;

use crate::data::{hash, js, object};
use crate::engines::{Engines, LocalModel};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::sql::one;
use crate::transcriptions::settings::MediaSettings;

/// Part of the key of an analysis: a change of it makes every file due again.
pub(crate) const REVISION: &str = "media-v1";

/// The models as the routes of the media name them.
pub const MODELS: [(&str, LocalModel); 7] = [
    ("ocr", LocalModel::Ocr),
    ("decoder", LocalModel::Decoder),
    ("vision", LocalModel::Vision),
    ("audio", LocalModel::Audio),
    ("speech", LocalModel::Speech),
    ("speech_small", LocalModel::SpeechSmall),
    ("diarization", LocalModel::Diarization),
];

pub fn status(engines: &dyn Engines) -> JsValue {
    object(MODELS.map(|(name, model)| (name, engines.model(model))))
}

pub(crate) fn installed(engines: &dyn Engines, model: LocalModel) -> bool {
    let status = engines.model(model);
    status.get("state") == Some(&js("ready"))
}

/// The features of `saved` whose models are here now. A file read meanwhile gets the key of what
/// was used, so that it is due again once the rest arrives.
pub(crate) fn available(
    saved: &MediaSettings,
    engines: &dyn Engines,
    decoder: bool,
) -> MediaSettings {
    let here = |model| installed(engines, model);
    MediaSettings {
        ocr: saved.ocr && here(LocalModel::Ocr),
        vision: saved.vision && here(LocalModel::Vision),
        transcription: saved.transcription && decoder && here(LocalModel::Speech),
        audio: saved.audio && decoder && here(LocalModel::Audio),
        ..saved.clone()
    }
}

pub(crate) fn processing_key(settings: &MediaSettings) -> String {
    hash(&object([
        ("revision", js(REVISION)),
        ("pdf", js(settings.pdf)),
        ("ocr", js(settings.ocr)),
        ("transcription", js(settings.transcription)),
        ("vision", js(settings.vision)),
        ("audio", js(settings.audio)),
        ("language", js(settings.language.as_str())),
    ]))
}

fn applicable(mime: &str, settings: &MediaSettings, decoder: bool) -> bool {
    let heard = settings.transcription || settings.audio;
    if mime == "application/pdf" {
        settings.pdf
    } else if mime.starts_with("image/") {
        settings.ocr || settings.vision
    } else if mime.starts_with("audio/") {
        heard
    } else {
        mime.starts_with("video/") && decoder && (settings.ocr || settings.vision || heard)
    }
}

/// What a request to read files asks for.
#[derive(Clone, Copy, Debug, Default)]
pub struct Asked<'a> {
    /// Only this current version.
    pub version: Option<&'a str>,
    pub force: bool,
    /// Nobody asked: it keeps to the preference and never restarts a job that did not complete.
    pub automatic: bool,
}

/// Queues the reading of the current files that are due, and tells how many.
pub fn queue(sql: &Transaction<'_>, engines: &dyn Engines, asked: Asked<'_>) -> Result<usize> {
    let decoder = installed(engines, LocalModel::Decoder);
    let settings = available(&MediaSettings::load(sql)?, engines, decoder);
    if asked.automatic && !settings.automatic {
        return Ok(0);
    }
    let any =
        settings.pdf || settings.ocr || settings.transcription || settings.vision || settings.audio;
    let off = "Activá el procesamiento multimedia desde Memoria → Fuentes y ajustes";
    check(asked.automatic || any, off, 409)?;
    let key = processing_key(&settings);
    let sources = sql.query(
        "SELECT s.current_version_id,v.metadata FROM sources s JOIN versions v ON \
         v.id=s.current_version_id WHERE s.status='active' AND v.metadata->'attachment' IS NOT \
         NULL AND ($1 IS NULL OR v.id=$1)",
        &[asked.version.map(str::to_owned).into()],
    )?;
    if asked.version.is_some() {
        let stale = "El archivo ya no es la versión vigente";
        check(!sources.is_empty(), stale, 409)?;
    }
    let (mut queued, mut read) = (0, false);
    for source in &sources {
        let metadata = source.json("metadata")?.unwrap_or(&JsValue::Null).clone();
        let attachment = metadata.get("attachment");
        let mime = attachment.and_then(|attachment| attachment.get("mime_type"));
        let mime = mime.map(JsValue::to_serde);
        let mime = mime.as_ref().and_then(Value::as_str).unwrap_or_default();
        let done = metadata.get("media_processing");
        let done = done.and_then(|done| done.get("key")) == Some(&js(key.as_str()));
        read = done;
        if !applicable(mime, &settings, decoder) || (!asked.force && done) {
            continue;
        }
        let version = source.text("current_version_id").unwrap_or_default();
        let dedupe = format!("media:{version}:{key}");
        let kept = "SELECT 1 FROM jobs WHERE dedupe_key=$1 AND state<>'completed' LIMIT 1";
        if asked.automatic && one(sql, kept, &[dedupe.as_str().into()])?.is_some() {
            continue;
        }
        let payload = object([
            ("version_id", js(version)),
            ("key", js(key.as_str())),
            ("settings", settings.to_js()),
            ("force", js(asked.force)),
        ]);
        enqueue(sql, "media", payload, &dedupe)?;
        queued += 1;
    }
    if asked.version.is_some() {
        let unsupported = "Ningún módulo activo admite este formato";
        check(queued > 0 || read, unsupported, 409)?;
    }
    Ok(queued)
}
