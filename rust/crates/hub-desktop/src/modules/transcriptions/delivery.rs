//! Gives the core each recording that ended. The core copies the audio to the memory and removes the
//! folder, so what is still here was not given yet.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use super::meta::{FILE, Track};
use super::offers::Event;
use super::take::{keep_data_still, write_json};
use super::{Recordings, blocking};
use crate::modules::send;
use crate::session::Method;
use crate::update::journal::remove;

const EVENT_FILE: &str = "event.json";
/// The core refused it for good. It stays for a while, to be recovered by hand.
const REJECTED: &str = ".rejected";
const REJECTED_FOR: Duration = Duration::from_secs(30 * 86_400);

/// A track with audio. The times are in milliseconds.
struct Recorded {
    track: Track,
    born: i64,
    written: i64,
}

fn millis(time: SystemTime) -> i64 {
    let since = time.duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

/// `true` for the name that a recording gives to its folder.
pub(super) fn is_recording_id(name: &str) -> bool {
    let parts: Vec<&str> = name.split('-').collect();
    let is_hex = |part: &str| {
        part.bytes()
            .all(|it| matches!(it, b'0'..=b'9' | b'a'..=b'f'))
    };
    parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12]) && parts.into_iter().all(is_hex)
}

pub(super) fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub(super) fn has(value: &Value, name: &str) -> bool {
    let value = value.get(name);
    value.is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)) && value != "")
}

fn recorded(folder: &Path) -> Vec<Recorded> {
    let read = |track: Track| {
        let file = fs::metadata(folder.join(track.file())).ok()?;
        let written = file.modified().ok()?;
        (file.len() > 0).then(|| Recorded {
            track,
            born: millis(file.created().unwrap_or(written)),
            written: millis(written),
        })
    };
    Track::ALL.into_iter().filter_map(read).collect()
}

enum Found {
    /// There is nothing to give.
    Nothing,
    Recording(Map<String, Value>),
}

impl Recordings {
    /// Gives everything that waits. A copy of the data that is being taken goes first.
    pub(super) async fn deliver(self) {
        let mut pauses = self.0.pauses.subscribe();
        let _turn = loop {
            let _ = pauses.wait_for(|pauses| pauses.is_empty()).await;
            let turn = self.0.delivering.lock().await;
            if pauses.borrow().is_empty() {
                break turn;
            }
        };
        let (folder, memory) = (self.0.parts.folder.clone(), self.0.parts.memory.clone());
        let listed = blocking(move || {
            let lease = keep_data_still(&folder, &memory)?;
            let names = fs::read_dir(&folder).into_iter().flatten().flatten();
            let names = names.filter_map(|entry| entry.file_name().into_string().ok());
            Ok::<_, String>((lease, names.collect::<Vec<_>>()))
        });
        let Some(Ok((_lease, names))) = listed.await else {
            self.log("[backup] entrega de grabaciones pendiente");
            return;
        };
        for name in names {
            let folder = self.0.parts.folder.join(&name);
            if name.ends_with(REJECTED) {
                self.forget_rejected(folder).await;
                continue;
            }
            // The one of now is given when it ends.
            let waits = is_recording_id(&name) && self.state().current.id != name;
            if waits && let Err(error) = self.give(&name, folder).await {
                self.log(&format!("[recording] entrega de {name} pendiente: {error}"));
            }
        }
    }

    async fn forget_rejected(&self, folder: PathBuf) {
        let now = self.now();
        blocking(move || {
            let modified = fs::metadata(&folder).and_then(|file| file.modified());
            let kept = i64::try_from(REJECTED_FOR.as_millis()).unwrap_or(i64::MAX);
            if modified.is_ok_and(|modified| now - millis(modified) > kept) {
                let _ = remove(&folder);
            }
        })
        .await;
    }

    async fn give(&self, name: &str, folder: PathBuf) -> Result<(), String> {
        let (own, id, at) = (self.clone(), name.to_owned(), folder.clone());
        let found = blocking(move || own.read_recording(&id, &at));
        let mut meta = match found.await.ok_or("sin respuesta")?? {
            Found::Nothing => return Ok(()),
            Found::Recording(meta) => meta,
        };
        let is_set = |meta: &Map<String, Value>, name: &str| {
            meta.get(name)
                .is_some_and(|value| !value.is_null() && value != false)
        };
        if !is_set(&meta, "calendar_event") && is_set(&meta, "match_calendar_on_save") {
            self.0.asking.round().await;
            let began = meta.get("started_at").and_then(Value::as_str);
            let began = began.and_then(hub_js::parse_date);
            let mut choices = began.map_or_else(Vec::new, |began| self.state().offers.at(began));
            if let Some(event) = choices.pop().filter(|_| choices.is_empty()) {
                meta.insert("calendar_event".to_owned(), event.to_value());
                meta.insert("event_id".to_owned(), event.optional("event_id").into());
                meta.insert("scheduled_end".to_owned(), event.optional("end").into());
                if !event.title().is_empty() {
                    meta.insert("title".to_owned(), event.title().into());
                }
            }
        }
        let title = meta.get("title").and_then(Value::as_str);
        let title = title.unwrap_or_default().to_owned();
        let event = meta.get("calendar_event").and_then(Event::read);
        let at = folder.clone();
        let saved = blocking(move || {
            write_json(&at.join(FILE), &Value::Object(meta)).map_err(|it| it.to_string())?;
            let kept = || read_json(&at.join(EVENT_FILE));
            Ok::<_, String>(event.map(|event| event.stored()).or_else(kept))
        });
        let event = saved.await.ok_or("sin respuesta")??;
        let status = self.post(&folder, event.as_ref()).await?;
        let status = match event {
            // An event that the core does not take must not cost the recording.
            Some(_) if status == 422 => self.post(&folder, None).await?,
            _ => status,
        };
        self.log(&format!("[recording] entrega de {name}: HTTP {status}"));
        if matches!(status, 400 | 409 | 422) {
            let mut rejected = folder.clone().into_os_string();
            rejected.push(REJECTED);
            let moved = blocking(move || fs::rename(folder, rejected)).await;
            moved.ok_or("sin respuesta")?.map_err(|it| it.to_string())?;
            let texts = &self.0.parts.texts;
            let body = texts.text("recording.rejectedBody", &[("title", &title)]);
            let title = self.say("recording.rejectedTitle");
            self.tell_with(&self.state(), title, body, super::Click::Nothing);
        }
        Ok(())
    }

    async fn post(&self, folder: &Path, event: Option<&Value>) -> Result<u16, String> {
        let mut body = json!({ "directory": folder });
        if let Some(event) = event {
            body["event"] = event.clone();
        }
        let host = &*self.0.parts.host;
        let answered = send(host, Method::POST, "/api/memory/recordings", &body).await?;
        Ok(answered.status)
    }

    /// One without an end was cut: it ended when its last piece was written. Without a readable
    /// `meta.json` the times of the files tell when it was.
    fn read_recording(&self, id: &str, folder: &Path) -> Result<Found, String> {
        let tracks = recorded(folder);
        let (Some(first), Some(last)) = (
            tracks.iter().map(|track| track.born).min(),
            tracks.iter().map(|track| track.written).max(),
        ) else {
            return remove(folder)
                .map(|()| Found::Nothing)
                .map_err(|it| it.to_string());
        };
        let stored = read_json(&folder.join(FILE)).filter(|meta| {
            meta.get("id").and_then(Value::as_str) == Some(id)
                && has(meta, "started_at")
                && has(meta, "tracks")
        });
        let mut meta = match stored {
            Some(Value::Object(meta)) => meta,
            _ => {
                let of = |track: &Recorded| {
                    let began = hub_js::iso_string(track.born);
                    let meta =
                        json!({ "file": track.track.file(), "started_at": began, "bytes": 0 });
                    (track.track.name().to_owned(), meta)
                };
                let tracks: Map<String, Value> = tracks.iter().map(of).collect();
                let meta = json!({
                    "schema": 1,
                    "id": id,
                    "title": self.title(first),
                    "event_id": null,
                    "scheduled_end": null,
                    "started_at": hub_js::iso_string(first),
                    "ended_at": null,
                    "tracks": tracks,
                    "app_version": self.0.parts.version,
                    "incomplete": true,
                });
                meta.as_object().cloned().unwrap_or_default()
            }
        };
        if meta
            .get("ended_at")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            meta.insert("incomplete".to_owned(), true.into());
            meta.insert("ended_at".to_owned(), hub_js::iso_string(last).into());
        }
        Ok(Found::Recording(meta))
    }
}
