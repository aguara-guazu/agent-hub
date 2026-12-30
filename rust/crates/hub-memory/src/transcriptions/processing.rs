//! The job that reads a stored file with the local models and adds what they found as a new
//! version of its source.

use hub_contracts::memory::IMPORT_INPUT;
use hub_contracts::{ContractError, check};
use hub_js::JsValue;
use hub_store::{Param, Transaction, vector};
use serde_json::{Value, json};

use crate::ai::NATIVE_EMBEDDING_MODEL;
use crate::data::{Data, js, object, truthy};
use crate::engines::{Engines, LocalModel};
use crate::error::Result;
use crate::module::{Job, JobFailure, JobRun};
use crate::projects::{files, sources};
use crate::redact;
use crate::sql::{one, text, texts, write_blocking};
use crate::store::Store;
use crate::transcriptions::analysis::{Analysis, MediaFile, Reader};
use crate::transcriptions::media::{REVISION, available, installed, processing_key};
use crate::transcriptions::runtime::MediaEngines;
use crate::transcriptions::settings::{MEDIA, MediaSettings};
use crate::transcriptions::transcript::Part;

const DIMENSIONS: usize = 768;

fn skipped(why: &str) -> JsValue {
    object([("skipped", js(why))])
}

/// The settings a job was queued with, refused when a model they use is no longer here.
fn validated(raw: Option<&JsValue>, engines: &dyn Engines) -> Result<MediaSettings> {
    let raw = raw.map(JsValue::to_serde);
    let settings: MediaSettings = hub_contracts::parse(&MEDIA, raw.as_ref())?;
    let here = |model| installed(engines, model);
    for (wanted, name, model) in [
        (settings.ocr, "ocr", LocalModel::Ocr),
        (settings.vision, "vision", LocalModel::Vision),
        (settings.audio, "audio", LocalModel::Audio),
    ] {
        let message = format!("Descargá el módulo {name} primero");
        check(!wanted || here(model), &message, 409)?;
    }
    let message = "Descargá el modelo de transcripción primero";
    check(
        !settings.transcription || here(LocalModel::Speech),
        message,
        409,
    )?;
    let message = "Descargá el decodificador de audio y video primero";
    let decodes = settings.transcription || settings.audio;
    check(!decodes || here(LocalModel::Decoder), message, 409)?;
    Ok(settings)
}

struct Source {
    id: String,
    entity: String,
    title: String,
}

async fn source(store: &Store, version: &str) -> Result<Option<Source>> {
    let version = version.to_owned();
    store
        .read(move |sql| {
            let query = "SELECT s.id,s.entity_id,e.title FROM sources s JOIN entities e ON \
                         e.id=s.entity_id WHERE s.current_version_id=$1 AND s.status='active'";
            Ok(one(sql, query, &[version.into()])?.map(|row| Source {
                id: text(&row, "id"),
                entity: text(&row, "entity_id"),
                title: text(&row, "title"),
            }))
        })
        .await
}

/// The stored content of a version, as an import takes it.
async fn original(store: &Store, version: &str) -> Result<Value> {
    let (directory, version) = (store.context.directory.clone(), version.to_owned());
    let read = move |sql: &Transaction<'_>| sources::original(sql, &directory, &version);
    let found = store.read(read).await?.to_serde();
    Ok(IMPORT_INPUT.parse(Some(&found))?)
}

/// What the new version is made of and what is told once it is stored.
struct Version {
    input: Value,
    parts: Vec<Part>,
    vectors: Vec<Option<Vec<f64>>>,
    key: String,
    told: Vec<(&'static str, JsValue)>,
}

fn version(
    mut input: Value,
    analysis: Analysis,
    title: &str,
    (key, settings, previous): (String, &MediaSettings, &str),
    processed_at: String,
) -> Result<Version> {
    let parsed: hub_contracts::memory::ImportInput =
        serde_json::from_value(input.clone()).map_err(|_| ContractError::internal())?;
    let attachment = input["metadata"]["attachment"].clone();
    let redacting = input["metadata"]["redact_secrets"] == true;
    let generated = |fragment: &&hub_contracts::memory::FragmentInput| {
        let marked = fragment.metadata.get("generated").map(JsValue::from);
        !truthy(marked.as_ref())
    };
    let mut parts: Vec<Part> = parsed
        .fragments
        .iter()
        .filter(generated)
        .map(Part::from)
        .collect();

    let pages = analysis.parts.iter().filter_map(|part| {
        let count = part.metadata.get("page_count");
        count.and_then(|count| count.to_serde().as_f64())
    });
    let pages = pages.fold(0.0, f64::max);
    let of_kind = |kind: &str| {
        let is = |part: &&crate::transcriptions::analysis::MediaPart| {
            part.metadata.string("generated").as_deref() == Some(kind)
        };
        analysis.parts.iter().filter(is).count()
    };
    let embedded = analysis.parts.iter().filter(|part| part.vector.is_some());
    let warnings = analysis.warnings.clone();
    let listed: JsValue = JsValue::Array(warnings.iter().map(|one| js(one.as_str())).collect());
    let count = analysis.parts.len();
    let told = vec![
        ("generated_parts", js(count)),
        ("media_warnings", listed),
        ("pdf_pages", js(pages)),
        ("pdf_text_parts", js(of_kind("pdf_text"))),
        ("ocr_parts", js(of_kind("ocr"))),
        ("transcription_parts", js(of_kind("transcription"))),
        ("media_embeddings", js(embedded.count())),
    ];

    let mut vectors = Vec::with_capacity(count);
    for (index, part) in analysis.parts.into_iter().enumerate() {
        let mut said = part.text;
        if redacting {
            said = redact::mail(&said.to_string_lossy()).0.as_str().into();
        }
        let mut data = part.metadata;
        if !attachment.is_null() {
            data.set("attachment", attachment.clone());
        }
        data.set("annotation", false);
        data.set("analysis_key", key.as_str());
        data.set("analysis_part", index);
        data.set("review_state", "pending");
        parts.push(Part {
            text: said,
            external_id: None,
            speaker: None,
            start_time: None,
            end_time: None,
            offset_ms: part.offset_ms,
            project_ids: None,
            metadata: data,
        });
        vectors.push(part.vector);
    }

    input["title"] = json!(title);
    let processing = json!({
        "key": key,
        "revision": REVISION,
        "settings": settings.to_js().to_serde(),
        "processed_at": processed_at,
        "generated_parts": count,
        "warnings": warnings,
        "previous_version": previous,
    });
    input["metadata"]["media_processing"] = processing;
    Ok(Version {
        input,
        parts,
        vectors,
        key,
        told,
    })
}

/// Stores the version and its vectors, only while the version that was read is the current one.
async fn save(store: &Store, made: Version, source: Source, read: String) -> Result<JsValue> {
    store
        .with_originals(move |store| {
            let directory = store.context.directory.clone();
            let saved = write_blocking(&store.context.db, move |sql| {
                let query = "SELECT current_version_id,status FROM sources WHERE id=$1";
                let current = one(sql, query, &[source.id.as_str().into()])?;
                let same = current.is_some_and(|row| {
                    text(&row, "current_version_id") == read && text(&row, "status") == "active"
                });
                let message = "El archivo cambió durante el procesamiento; se conservaron sus \
                               nuevas versiones";
                check(same, message, 409)?;
                let query = "SELECT to_id FROM links WHERE from_id=$1 AND type='project'";
                let inherited = sql.query(query, &[source.entity.as_str().into()])?;
                let mut input = made.input;
                input["project_ids"] = json!(texts(&inherited, "to_id"));
                let prepared = sources::prepare_parts(&input, made.parts)?;
                let actor = "worker:media";
                let saved = sources::ingest(sql, &directory, &prepared, actor, true)?;

                let query = "SELECT id,metadata FROM fragments WHERE version_id=$1";
                for row in sql.query(query, &[saved.version_id.as_str().into()])? {
                    let data = Data::new(row.json("metadata")?);
                    let ours = data.string("analysis_key").as_deref() == Some(made.key.as_str());
                    if !ours || !data.truthy("media_embedding") {
                        continue;
                    }
                    let index = data.get("analysis_part").map(JsValue::to_serde);
                    let index = index.and_then(|index| index.as_u64());
                    let embedding = index
                        .and_then(|index| made.vectors.get(usize::try_from(index).ok()?))
                        .and_then(Option::as_ref)
                        .filter(|vector| {
                            vector.len() == DIMENSIONS
                                && vector.iter().all(|value| value.is_finite())
                        });
                    let message = "Embedding multimedia incompleto";
                    check(embedding.is_some(), message, 422)?;
                    sql.query(
                        "INSERT INTO embeddings(fragment_id,model,dimension,embedding) \
                         VALUES($1,$2,768,$3) ON CONFLICT(fragment_id,model) DO UPDATE SET \
                         embedding=excluded.embedding,created_at=now()",
                        &[
                            text(&row, "id").into(),
                            NATIVE_EMBEDDING_MODEL.into(),
                            embedding.map_or(Param::Null, |values| vector::stored(values).into()),
                        ],
                    )?;
                }
                let mut told = vec![
                    ("stage", js("complete")),
                    ("entity_id", js(saved.entity_id.as_str())),
                    ("version_id", js(saved.version_id.as_str())),
                ];
                told.extend(made.told);
                Ok(JsValue::Object(
                    told.into_iter()
                        .map(|(key, value)| (key.into(), value))
                        .collect(),
                ))
            })?;
            store.changed();
            Ok(saved)
        })
        .await
}

/// Runs a `media` job and returns what it tells of its end.
pub async fn run(
    store: &Store,
    engines: &dyn Engines,
    runtime: &dyn MediaEngines,
    job: &Job,
    run: &dyn JobRun,
) -> std::result::Result<JsValue, JobFailure> {
    let asked = |name: &str| {
        let value = job.payload.get(name).and_then(JsValue::as_str_units);
        value
            .map(|value| value.to_string_lossy())
            .unwrap_or_default()
    };
    let (read, key) = (asked("version_id"), asked("key"));
    let force = job.payload.get("force") == Some(&js(true));
    let Some(found) = source(store, &read).await? else {
        return Ok(skipped("historical_version"));
    };
    let saved = store.read(MediaSettings::load).await?;
    let decoder = installed(engines, LocalModel::Decoder);
    if processing_key(&available(&saved, engines, decoder)) != key {
        return Ok(skipped("settings_changed"));
    }
    let settings = validated(job.payload.get("settings"), engines)?;
    let input = original(store, &read).await?;
    if !force && input["metadata"]["media_processing"]["key"] == key.as_str() {
        return Ok(skipped("already_processed"));
    }
    run.progress(object([
        ("source_title", js(found.title.as_str())),
        ("entity_id", js(found.entity.as_str())),
        ("version_id", js(read.as_str())),
        ("provider", js("local")),
        ("stage", js("preparing")),
    ]))
    .await?;
    let file = files::attachment(store, &read).await?;
    let reader = Reader {
        engines: runtime,
        settings: &settings,
        run,
    };
    let file = MediaFile {
        data: &file.data,
        mime: file.mime,
    };
    let analysis = reader.read(file).await?;
    let now = store.context.clock.now_ms();
    let processed_at = hub_js::iso_string(now).unwrap_or_default();
    let title = found.title.clone();
    let made = version(
        input,
        analysis,
        &title,
        (key, &settings, &read),
        processed_at,
    )?;
    run.check()?;
    Ok(save(store, made, found, read).await?)
}
