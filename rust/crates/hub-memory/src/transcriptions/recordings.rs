//! Registry of the meetings recorded on this computer.
//!
//! The desktop app writes each track to a directory of its own; registering copies the audio under
//! `<memory>/recordings/<id>/` and queues the `recording` job. The audio is kept for
//! `retention_days` and then removed, while the transcript stays.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use hub_contracts::error::check;
use hub_contracts::memory::{ID, INSTANT};
use hub_contracts::parse;
use hub_contracts::schema::{
    Schema, any, array, boolean, number, object, partial_record, preprocess, string,
};
use hub_js::path::is_absolute;
use hub_js::{JsValue, parse_date};
use hub_store::Transaction;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::data::{js, object as value};
use crate::error::{Error, Result};
use crate::jobs::enqueue;
use crate::projects::entities::link;
use crate::sql::{self, one, read_blocking, write_blocking};
use crate::store::Store;

const TRACKS: [&str; 2] = ["mic", "system"];
const LIST_LIMIT: u32 = 200;
const MAX_HINTS: u32 = 12_000;

const ACTIVE_JOB: &str = "EXISTS(SELECT 1 FROM jobs j WHERE j.kind='recording' AND \
     j.payload->>'recording_id'=recordings.id AND j.state IN ('queued','running','waiting'))";
/// The instant at which the audio of a recording is due.
pub const AUDIO_DUE_AT: &str = "COALESCE(audio_retry_at,audio_expires_at)";

/// Recordings whose audio still has to be removed some day.
pub fn audio_pending() -> String {
    format!("audio_deleted_at IS NULL AND audio_expires_at IS NOT NULL AND NOT {ACTIVE_JOB}")
}

fn settings_fields() -> Vec<(&'static str, Schema)> {
    vec![
        ("enabled", boolean().optional()),
        ("notify", boolean().optional()),
        ("lead_minutes", number().int().min(0).max(30).optional()),
        ("retention_days", number().int().min(1).max(365).optional()),
    ]
}

pub static SETTINGS_PATCH: LazyLock<Schema> = LazyLock::new(|| object(settings_fields()).strict());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RecordingSettings {
    pub enabled: bool,
    pub notify: bool,
    pub lead_minutes: u32,
    pub retention_days: u32,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            notify: true,
            lead_minutes: 2,
            retention_days: 30,
        }
    }
}

impl RecordingSettings {
    /// `stored` as the settings table keeps it, with the defaults for what it lacks.
    fn from_stored(stored: Option<&Value>) -> Result<Self> {
        let empty = json!({});
        let parsed = parse(&SETTINGS_PATCH, Some(stored.unwrap_or(&empty)))?;
        Ok(parsed)
    }

    pub fn load(sql: &Transaction<'_>) -> Result<Self> {
        let row = one(sql, "SELECT value FROM settings WHERE key='recording'", &[])?;
        let stored = row.as_ref().map_or(Ok(None), |row| row.json("value"))?;
        Self::from_stored(stored.map(|value| value.to_serde()).as_ref())
    }

    /// Merges `patch`, already validated, into what is stored.
    pub fn save(sql: &Transaction<'_>, patch: &Value) -> Result<Self> {
        let query = "INSERT INTO settings(key,value) VALUES('recording',$1) ON CONFLICT(key) \
                     DO UPDATE SET value=json_patch(settings.value,excluded.value) RETURNING value";
        let row = one(sql, query, &[patch.to_string().into()])?;
        let stored = row.as_ref().map_or(Ok(None), |row| row.json("value"))?;
        Self::from_stored(stored.map(|value| value.to_serde()).as_ref())
    }

    pub fn to_js(self) -> JsValue {
        value([
            ("enabled", js(self.enabled)),
            ("notify", js(self.notify)),
            ("lead_minutes", js(self.lead_minutes)),
            ("retention_days", js(self.retention_days)),
        ])
    }
}

fn attendee() -> Schema {
    object(vec![
        ("email", string().email().optional()),
        ("name", string().max(300).optional()),
        ("self", boolean().optional()),
        ("response", string().max(40).optional()),
    ])
    .strict()
}

/// The calendar event a recording belongs to.
pub fn event_schema() -> Schema {
    object(vec![
        ("connector_id", ID.clone()),
        ("calendar", string().min(1).max(500)),
        ("event_id", string().min(1).max(500)),
        ("title", string().max(500)),
        ("start", INSTANT.clone().nullable()),
        ("end", INSTANT.clone().nullable()),
        ("platform", string().max(40).nullable().default(Value::Null)),
        ("attendees", array(attendee()).max(500).default(json!([]))),
    ])
    .strict()
}

/// Names the meeting app showed as speaking, with the second of the recording.
pub static SPEAKER_HINTS: LazyLock<Schema> = LazyLock::new(|| {
    array(object(vec![
        ("at", number().int().min(0)),
        ("name", string().trim().min(1).max(100)),
    ]))
    .max(MAX_HINTS)
});

/// `z.literal(1)`, which also refuses a missing value with the same text.
fn literal_one() -> Schema {
    let one = |value: &Value| Ok(value.as_f64() == Some(1.0));
    preprocess(
        |value| Some(value.unwrap_or(Value::Null)),
        any().refine_with(one, "Invalid input: expected 1"),
    )
}

static META: LazyLock<Schema> = LazyLock::new(|| {
    let track = object(vec![
        ("file", string()),
        ("started_at", INSTANT.clone().nullable()),
        ("bytes", number().int().min(0)),
        ("error", string().optional()),
        ("interrupted", string().optional()),
    ]);
    object(vec![
        ("schema", literal_one()),
        ("id", ID.clone()),
        ("title", string().trim().min(1).max(500)),
        ("event_id", string().nullable().optional()),
        ("scheduled_end", string().nullable().optional()),
        ("started_at", INSTANT.clone()),
        ("ended_at", INSTANT.clone().nullable()),
        ("tracks", partial_record(&TRACKS, track)),
        ("app_version", string().max(100).optional()),
        ("incomplete", boolean().optional()),
        ("speaker_hints", any().optional()),
    ])
});

static REGISTER: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("directory", string().min(1).max(4000)),
        ("event", event_schema().optional()),
    ])
    .strict()
});

fn file_name(track: &str) -> String {
    format!("{track}.webm")
}

fn io_failed(error: io::Error) -> Error {
    Error::Store(hub_store::Error::rejected(error.to_string()))
}

/// The row as the routes send it, without the paths of the audio.
fn view(row: &hub_store::Row) -> Result<JsValue> {
    let row = sql::json(row)?;
    let field = |name: &str| row.get(name).cloned().unwrap_or(JsValue::Null);
    let tracks = match row.get("tracks") {
        Some(JsValue::Object(entries)) => entries
            .iter()
            .map(|(name, _)| JsValue::String(name.clone()))
            .collect(),
        _ => Vec::new(),
    };
    let event = match row.get("event") {
        Some(event @ JsValue::Object(_)) => value([
            (
                "title",
                event.get("title").cloned().unwrap_or(JsValue::Null),
            ),
            (
                "platform",
                event.get("platform").cloned().unwrap_or(JsValue::Null),
            ),
        ]),
        _ => JsValue::Null,
    };
    Ok(value([
        ("id", field("id")),
        ("state", field("state")),
        ("title", field("title")),
        ("started_at", field("started_at")),
        ("ended_at", field("ended_at")),
        ("entity_id", field("entity_id")),
        ("error", field("error")),
        ("tracks", JsValue::Array(tracks)),
        ("audio_expires_at", field("audio_expires_at")),
        ("audio_deleted_at", field("audio_deleted_at")),
        ("event", event),
    ]))
}

pub fn list(sql: &Transaction<'_>) -> Result<JsValue> {
    let query = format!("SELECT * FROM recordings ORDER BY started_at DESC LIMIT {LIST_LIMIT}");
    let rows = sql.query(&query, &[])?;
    let items = rows.iter().map(view).collect::<Result<Vec<_>>>()?;
    Ok(value([("items", JsValue::Array(items))]))
}

fn found(store: &Store, id: &str) -> Result<Option<hub_store::Row>> {
    let id = id.to_owned();
    read_blocking(&store.context.db, move |sql| {
        one(sql, "SELECT * FROM recordings WHERE id=$1", &[id.into()])
    })
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        done => done,
    }
}

/// Removes the audio of one recording, keeping the meeting. Refused while its job is queued or
/// running.
pub async fn delete_audio(store: &Store, id: &str) -> Result<JsValue> {
    let id = id.to_owned();
    store
        .with_originals(move |store| {
            let key = id.clone();
            let query = format!("SELECT *,{ACTIVE_JOB} AS busy FROM recordings WHERE id=$1");
            let row = read_blocking(&store.context.db, move |sql| {
                one(sql, &query, &[key.into()])
            })?;
            let Some(row) = row else {
                check(false, "La grabación no existe", 404)?;
                return Ok(JsValue::Null);
            };
            check(
                !sql::flag(&row, "busy"),
                "La grabación todavía se está procesando",
                409,
            )?;
            remove_tree(Path::new(&sql::text(&row, "directory"))).map_err(io_failed)?;
            let row = write_blocking(&store.context.db, move |sql| {
                let query = "UPDATE recordings SET audio_deleted_at=now(),updated_at=now() WHERE \
                             id=$1 RETURNING *";
                one(sql, query, &[id.into()])
            })?;
            store.changed();
            row.as_ref().map_or(Ok(JsValue::Null), view)
        })
        .await
}

/// A recording whose job ended without reaching a final state is marked as failed, and the audio
/// past its retention is removed. Returns how many were removed.
pub async fn sweep(store: &Store) -> Result<u32> {
    store
        .with_originals(|store| {
            let db = &store.context.db;
            write_blocking(db, |sql| {
                let query = format!(
                    "UPDATE recordings SET state='failed',error=COALESCE(error,'El \
                     procesamiento de la grabación se interrumpió'),updated_at=now() WHERE state \
                     IN ('queued','processing') AND NOT {ACTIVE_JOB} AND \
                     updated_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-5 minutes')"
                );
                sql.query(&query, &[])?;
                Ok(())
            })?;
            let query = format!(
                "SELECT * FROM recordings WHERE {} AND {AUDIO_DUE_AT}<now()",
                audio_pending()
            );
            let due = read_blocking(db, move |sql| Ok(sql.query(&query, &[])?))?;
            let mut removed = 0;
            for row in &due {
                let id = sql::text(row, "id");
                // A directory that stays is tried again instead of being reported as removed.
                let gone = remove_tree(Path::new(&sql::text(row, "directory"))).is_ok();
                let query = if gone {
                    "UPDATE recordings SET audio_deleted_at=now(),audio_retry_at=NULL,\
                     updated_at=now() WHERE id=$1"
                } else {
                    "UPDATE recordings SET audio_retry_at=strftime('%Y-%m-%dT%H:%M:%fZ','now',\
                     '+5 minutes'),updated_at=now() WHERE id=$1"
                };
                write_blocking(db, move |sql| {
                    sql.query(query, &[id.into()])?;
                    Ok(())
                })?;
                removed += u32::from(gone);
            }
            Ok(removed)
        })
        .await
}

/// Links the meeting of a recording to its calendar event once the calendar sync has imported it.
pub(crate) async fn link_events(store: &Store) -> Result<()> {
    let pending = store
        .read(|sql| {
            Ok(sql.query(
                "SELECT r.entity_id AS meeting,s.entity_id AS event FROM recordings r JOIN sources \
                 s ON s.provider='google' AND s.account=r.event->>'connector_id' AND \
                 s.external_id='calendar:'||(r.event->>'calendar')||':'||(r.event->>'event_id') \
                 WHERE r.entity_id IS NOT NULL AND r.event IS NOT NULL AND NOT EXISTS(SELECT 1 \
                 FROM links l WHERE l.from_id=r.entity_id AND l.type='calendar_event')",
                &[],
            )?)
        })
        .await?;
    for row in &pending {
        let input = json!({
            "from_id": sql::text(row, "meeting"),
            "to_id": sql::text(row, "event"),
            "type": "calendar_event",
        });
        store
            .change(move |sql| link(sql, Some(&input), "recording"))
            .await?;
    }
    Ok(())
}

/// Removes the audio that is due, links what waits for its calendar event and returns when the
/// next audio expires, in Unix milliseconds.
pub async fn schedule(store: &Store) -> Result<Option<i64>> {
    sweep(store).await?;
    link_events(store).await?;
    let next = store.read(|sql| {
        let query = format!(
            "SELECT MIN({AUDIO_DUE_AT}) AS at FROM recordings WHERE {}",
            audio_pending()
        );
        Ok(sql.query(&query, &[])?)
    });
    let rows = next.await?;
    Ok(rows
        .first()
        .and_then(|row| row.text("at"))
        .and_then(parse_date))
}

fn queue(store: &Store, id: &str) -> Result<()> {
    let payload = value([("recording_id", js(id))]);
    let key = format!("recording:{id}");
    write_blocking(&store.context.db, move |sql| {
        enqueue(sql, "recording", payload, &key)?;
        Ok(())
    })?;
    store.changed();
    Ok(())
}

/// Removes the known files of a registered directory, and the directory when nothing else is left.
fn discard(source: &Path) {
    let names = ["meta.json".to_owned(), "event.json".to_owned()];
    for name in names.into_iter().chain(TRACKS.map(file_name)) {
        let _ = fs::remove_file(source.join(name));
    }
    let _ = fs::remove_dir(source);
}

fn private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

fn private_file(path: &Path, content: &str) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(content.as_bytes())
}

/// Copies a finished recording under the memory directory, stores its row and queues its
/// processing. A second delivery of the same recording queues the job again when it never started
/// and removes the source. Only the known files of the source directory are read and deleted.
pub async fn register(store: &Store, request: Option<Value>) -> Result<JsValue> {
    store
        .with_originals(move |store| register_locked(store, request.as_ref()))
        .await
}

fn register_locked(store: &Store, request: Option<&Value>) -> Result<JsValue> {
    let input = REGISTER.parse(request)?;
    let source = PathBuf::from(input["directory"].as_str().unwrap_or_default());
    let absolute = "La carpeta de la grabación debe ser una ruta absoluta";
    check(is_absolute(&source), absolute, 422)?;
    let raw = fs::read_to_string(source.join("meta.json")).unwrap_or_default();
    check(!raw.is_empty(), "La carpeta no contiene una grabación", 404)?;
    let raw: Value = serde_json::from_str(&raw)
        .map_err(|error| Error::Store(hub_store::Error::rejected(error.to_string())))?;
    let meta = META.parse(Some(&raw))?;
    let id = meta["id"].as_str().unwrap_or_default().to_owned();
    let same = source.file_name().is_some_and(|name| name == id.as_str());
    check(same, "La carpeta no corresponde a esa grabación", 422)?;
    if let Some(row) = found(store, &id)? {
        if sql::text(&row, "state") == "queued" {
            queue(store, &id)?;
        }
        discard(&source);
        return view(&row);
    }
    let mut tracks = Vec::new();
    let mut starts = Vec::new();
    for name in TRACKS {
        let track = &meta["tracks"][name];
        let failed = track["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty());
        let Some(started) = track["started_at"].as_str().filter(|_| !failed) else {
            continue;
        };
        let Ok(found) = fs::symlink_metadata(source.join(file_name(name))) else {
            continue;
        };
        if !found.is_file() || found.len() == 0 {
            continue;
        }
        let interrupted = track["interrupted"]
            .as_str()
            .is_some_and(|why| !why.is_empty());
        let mut entry = vec![
            ("file".into(), js(file_name(name))),
            ("started_at".into(), js(started)),
            ("bytes".into(), js(found.len())),
        ];
        if meta["incomplete"] == json!(true) || interrupted {
            entry.push(("incomplete".into(), js(true)));
        }
        starts.extend(hub_js::parse_date(started));
        tracks.push((name.into(), JsValue::Object(entry)));
    }
    let first = starts.iter().copied().min();
    let Some(first) = first else {
        check(false, "La grabación no tiene audio", 422)?;
        return Ok(JsValue::Null);
    };
    // A computer that slept reports a span longer than the audio, and an interrupted recording
    // has no end at all.
    let ended = meta["ended_at"]
        .as_str()
        .and_then(hub_js::parse_date)
        .unwrap_or_default()
        .max(first + 1000);
    let directory = store.context.directory.join("recordings").join(&id);
    private_directory(&directory).map_err(io_failed)?;
    for name in TRACKS {
        if tracks.iter().any(|(key, _)| *key == name.into()) {
            let file = file_name(name);
            fs::copy(source.join(&file), directory.join(&file)).map_err(io_failed)?;
        }
    }
    if let Ok(hints) = SPEAKER_HINTS.parse(meta.get("speaker_hints"))
        && hints.as_array().is_some_and(|hints| !hints.is_empty())
    {
        let text = hub_js::stringify(&JsValue::from(&hints));
        private_file(&directory.join("speaker-hints.json"), &text).map_err(io_failed)?;
    }
    let settings = read_blocking(&store.context.db, RecordingSettings::load)?;
    let expires = store.context.clock.now_ms() + i64::from(settings.retention_days) * 86_400_000;
    let event = input.get("event");
    let title = event
        .and_then(|event| event["title"].as_str())
        .map(hub_contracts::memory::trimmed)
        .filter(|title| !title.is_empty())
        .or_else(|| meta["title"].as_str())
        .unwrap_or_default()
        .to_owned();
    let iso = |millis| hub_js::iso_string(millis).unwrap_or_default();
    let params = [
        id.clone().into(),
        title.into(),
        event.map_or(hub_store::Param::Null, |event| {
            hub_store::Param::Json(JsValue::from(event))
        }),
        iso(first).into(),
        iso(ended).into(),
        directory.to_string_lossy().into_owned().into(),
        hub_store::Param::Json(JsValue::Object(tracks)),
        iso(expires).into(),
    ];
    let row = write_blocking(&store.context.db, move |sql| {
        let query = "INSERT INTO recordings(id,title,event,started_at,ended_at,directory,tracks,\
                     audio_expires_at) VALUES($1,$2,$3,ts($4),ts($5),$6,$7,ts($8)) RETURNING *";
        one(sql, query, &params)
    })?;
    queue(store, &id)?;
    discard(&source);
    row.as_ref().map_or(Ok(JsValue::Null), view)
}
