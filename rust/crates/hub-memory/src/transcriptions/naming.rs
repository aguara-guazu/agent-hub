//! Names a model or an earlier confirmation proposes for the voices of a meeting. A proposal is
//! kept next to the voiceprint and only a person applies it.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use hub_contracts::memory::trimmed;
use hub_contracts::schema::{Schema, any, array, object, one_of, string};
use hub_js::{JsValue, stringify};
use hub_store::Transaction;
use icu_normalizer::ComposingNormalizerBorrowed;
use serde_json::Value;

use crate::ai::{AiConfig, Extractor, Infer};
use crate::data::{js, object as record};
use crate::error::Result;
use crate::module::{JobFailure, JobRun};
use crate::projects::processing::lenient;
use crate::sql::{self, one};
use crate::store::Store;
use crate::transcriptions::recordings::SPEAKER_HINTS;
use crate::transcriptions::runtime::Turn;

const INSTRUCTIONS: &str = "Review this chronological section of a meeting. Identify unresolved \
    acoustic voices only with direct evidence such as an explicit introduction, or a window_label \
    aligned to that voice corroborated by speech. 'me' is the recorder. A name merely mentioned or \
    a pinned participant is insufficient. Evidence and captions may be wrong, mixed or delayed. \
    Never guess from an attendee list or from an unknown voice. For each justified match return \
    {voice_id,name,evidence_id,confidence,reason}. Use exact candidate name or literal name in the \
    evidence. Cite an entry from this section. Reasons in Spanish. When uncertain omit the match.";
const PIECE_UNITS: usize = 6000;
const BATCH_UNITS: usize = 24_000;

static RESPONSE: LazyLock<Schema> = LazyLock::new(|| object(vec![("matches", array(any()))]));
static MATCH: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("voice_id", string()),
        ("name", string().trim().min(2).max(100)),
        ("evidence_id", string()),
        ("confidence", one_of(&["high", "medium", "low"])),
        ("reason", string().max(600)),
    ])
});

/// A name seen on the window of the call, at a millisecond of the recording.
pub struct Hint {
    offset: f64,
    name: String,
    voice: Option<u32>,
}

/// The names the meeting app showed, each with the voice of the call that was speaking then.
pub fn window_hints(directory: &Path, start: f64, system_offset: f64, turns: &[Turn]) -> Vec<Hint> {
    let raw = fs::read_to_string(directory.join("speaker-hints.json")).unwrap_or_default();
    let Ok(raw) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Ok(hints) = SPEAKER_HINTS.parse(Some(&raw)) else {
        return Vec::new();
    };
    let mut aligned = Vec::new();
    for hint in hints.as_array().into_iter().flatten() {
        let offset = hint["at"].as_f64().unwrap_or(f64::NAN) - start;
        let seconds = offset / 1000.0 - system_offset;
        if !(0.0..=3.0 * 3_600_000.0).contains(&offset) {
            continue;
        }
        // The visual indicator may lag behind the sound: a change of speaker anchors nobody.
        let nearby: Vec<&Turn> = turns
            .iter()
            .filter(|turn| turn.start < seconds + 0.4 && turn.end > seconds - 0.6)
            .collect();
        let active = nearby
            .iter()
            .find(|turn| turn.start <= seconds && turn.end >= seconds);
        let voice = active
            .map(|turn| turn.voice)
            .filter(|voice| *voice > 0 && nearby.iter().all(|turn| turn.voice == *voice));
        let name = hint["name"].as_str().unwrap_or_default().to_owned();
        aligned.push(Hint {
            offset,
            name,
            voice,
        });
    }
    aligned
}

fn canonical(name: &str) -> String {
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(trimmed(name))
        .to_lowercase()
}

#[derive(Clone)]
struct Proposal {
    voice: u32,
    email: String,
    name: String,
    person_id: Option<String>,
    confidence: String,
    reason: String,
}

impl Proposal {
    /// Its members in the order 1.0.3 writes them: a candidate brings the address before the
    /// name, a remembered voice the name before the address.
    fn to_js(&self, remembered: bool) -> JsValue {
        let mut members = vec![("email", js(self.email.as_str()))];
        members.push(("name", js(self.name.as_str())));
        if remembered {
            members.reverse();
        }
        if let Some(person) = &self.person_id {
            members.push(("person_id", js(person.as_str())));
        }
        members.push(("confidence", js(self.confidence.as_str())));
        members.push(("reason", js(self.reason.as_str())));
        JsValue::Object(
            members
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }
}

fn list(value: Option<&JsValue>) -> &[JsValue] {
    match value {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

fn plain(value: &JsValue, key: &str) -> Value {
    value.get(key).map_or(Value::Null, JsValue::to_serde)
}

fn said(value: &JsValue, key: &str) -> String {
    plain(value, key).as_str().unwrap_or_default().to_owned()
}

fn voice_number(voice: &JsValue) -> Option<u32> {
    plain(voice, "voice")
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

fn numbers(value: &Value) -> Vec<f64> {
    let items = value.as_array().into_iter().flatten();
    items.filter_map(Value::as_f64).collect()
}

/// Voices that sound like a sample the person asked to remember.
fn remembered(sql: &Transaction<'_>, recording: &str, voices: &[JsValue]) -> Result<Vec<Proposal>> {
    let query = "SELECT p.id AS person,p.title AS name,j.value->'embedding' AS \"vector:json\" \
                 FROM recordings r,json_each(r.speakers) j JOIN entities p ON \
                 p.id=j.value->>'person_id' WHERE r.id<>$1 AND j.value->>'status'='confirmed' AND \
                 j.value->>'remember'=1 AND p.kind='person' AND p.data->>'merged_into' IS NULL";
    let mut references = Vec::new();
    for row in sql.query(query, &[recording.into()])? {
        let vector = row.json("vector")?.map(JsValue::to_serde);
        let vector = vector.as_ref().map(numbers).unwrap_or_default();
        references.push((sql::text(&row, "person"), sql::text(&row, "name"), vector));
    }
    let mut proposals = Vec::new();
    for voice in voices {
        let seconds = plain(voice, "seconds").as_f64().unwrap_or_default();
        let (Some(number), true) = (voice_number(voice), seconds >= 3.0) else {
            continue;
        };
        let own = numbers(&plain(voice, "embedding"));
        let mut scores: Vec<(&str, &str, f64)> = Vec::new();
        for (person, name, vector) in &references {
            if vector.is_empty() || vector.len() != own.len() {
                continue;
            }
            let score = dot(vector, &own);
            match scores.iter_mut().find(|(known, ..)| known == person) {
                Some(best) if score > best.2 => *best = (person, name, score),
                Some(_) => {}
                None if score > 0.0 => scores.push((person, name, score)),
                None => {}
            }
        }
        scores.sort_by(|a, b| b.2.total_cmp(&a.2));
        let next = scores.get(1).map_or(0.0, |next| next.2);
        let Some(&(person, name, score)) = scores.first() else {
            continue;
        };
        if score >= 0.85 && score - next >= 0.08 {
            proposals.push(Proposal {
                voice: number,
                email: String::new(),
                name: name.to_owned(),
                person_id: Some(person.to_owned()),
                confidence: "medium".into(),
                reason: "La voz se parece a una muestra que confirmaste para otras reuniones."
                    .into(),
            });
        }
    }
    Ok(proposals)
}

/// What a section of the meeting shows a model.
struct Entry {
    id: String,
    offset: f64,
    speaker: String,
    text: String,
    kind: &'static str,
}

impl Entry {
    fn to_js(&self) -> JsValue {
        record([
            ("id", js(self.id.as_str())),
            ("offset_ms", js(self.offset)),
            ("speaker", js(self.speaker.as_str())),
            ("text", js(self.text.as_str())),
            ("kind", js(self.kind)),
        ])
    }
}

/// Every word is reviewed, in pieces that fit a request.
fn batches(sql: &Transaction<'_>, entity: &str, hints: &[Hint]) -> Result<Vec<Vec<Entry>>> {
    let query = "SELECT f.offset_ms,f.text,CAST(f.metadata->>'voice' AS INTEGER) AS voice,\
                 f.metadata->>'speaker_resolution' AS resolution FROM fragments f JOIN sources s \
                 ON s.current_version_id=f.version_id WHERE s.entity_id=$1 ORDER BY f.ordinal";
    let mut entries = Vec::new();
    for (index, row) in sql.query(query, &[entity.into()])?.iter().enumerate() {
        let row = sql::json(row)?;
        let speaker = match plain(&row, "voice").as_u64() {
            Some(voice) if voice > 0 => format!("v{voice}"),
            _ if said(&row, "resolution") == "recording_owner" => "me".into(),
            _ => "unknown".into(),
        };
        let offset = plain(&row, "offset_ms").as_f64().unwrap_or_default();
        let units: Vec<u16> = said(&row, "text").encode_utf16().collect();
        for (piece, chunk) in units.chunks(PIECE_UNITS).enumerate() {
            entries.push(Entry {
                id: format!("f{}.{}", index + 1, piece * PIECE_UNITS),
                offset,
                speaker: speaker.clone(),
                text: String::from_utf16_lossy(chunk),
                kind: "speech",
            });
        }
    }
    for (index, hint) in hints.iter().enumerate() {
        let voice = hint.voice.filter(|voice| *voice > 0);
        entries.push(Entry {
            id: format!("w{}", index + 1),
            offset: hint.offset,
            speaker: voice.map_or_else(|| "unknown".into(), |voice| format!("v{voice}")),
            text: hint.name.clone(),
            kind: "window_label",
        });
    }
    entries.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    let mut batches: Vec<Vec<Entry>> = Vec::new();
    let (mut batch, mut length) = (Vec::new(), 0);
    for entry in entries {
        let size = stringify(&entry.to_js()).encode_utf16().count();
        if !batch.is_empty() && length + size > BATCH_UNITS {
            batches.push(std::mem::take(&mut batch));
            length = 0;
        }
        batch.push(entry);
        length += size;
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    Ok(batches)
}

/// Whether the meeting and its projects allow the model in use to read it.
fn reviewable(sql: &Transaction<'_>, entity: &str) -> Result<Option<AiConfig>> {
    let config = AiConfig::load(sql)?;
    if config.extraction_model.is_empty() || config.extraction == "disabled" {
        return Ok(None);
    }
    if !config.extracts_remotely() {
        return Ok(Some(config));
    }
    if !config.remote_processing_enabled {
        return Ok(None);
    }
    let query = "SELECT data FROM entities WHERE id=$1";
    let Some(row) = one(sql, query, &[entity.into()])? else {
        return Ok(None);
    };
    let data = row.json("data")?;
    if data.and_then(|data| data.get("remote_processing")) == Some(&js(false)) {
        return Ok(None);
    }
    let query = "SELECT id FROM entities WHERE kind='project' AND (data->>'remote_processing') IN \
                 (0,'false') AND (id IN(SELECT to_id FROM links WHERE from_id=$1 AND \
                 type='project') OR id IN(SELECT fp.project_id FROM fragment_projects fp JOIN \
                 fragments f ON f.id=fp.fragment_id JOIN sources s ON \
                 s.current_version_id=f.version_id WHERE s.entity_id=$1))";
    let closed = sql.query(query, &[entity.into()])?;
    Ok(closed.is_empty().then_some(config))
}

/// The recording as the review starts, with what its review needs.
struct Subject {
    entity: String,
    version: String,
    title: String,
    /// Unresolved voices.
    voices: Vec<JsValue>,
    /// Name and address of who a voice can be.
    candidates: Vec<(String, String)>,
}

fn version_of(sql: &Transaction<'_>, entity: &str) -> Result<String> {
    let query = "SELECT current_version_id FROM sources WHERE entity_id=$1";
    let row = one(sql, query, &[entity.into()])?;
    Ok(row.map_or_else(String::new, |row| sql::text(&row, "current_version_id")))
}

fn subject(sql: &Transaction<'_>, recording: &str) -> Result<Option<Subject>> {
    let query = "SELECT * FROM recordings WHERE id=$1";
    let Some(row) = one(sql, query, &[recording.into()])? else {
        return Ok(None);
    };
    let entity = sql::text(&row, "entity_id");
    let row = sql::json(&row)?;
    let speakers = list(row.get("speakers"));
    let voices: Vec<JsValue> = speakers
        .iter()
        .filter(|voice| said(voice, "status") == "unresolved")
        .cloned()
        .collect();
    if entity.is_empty() || voices.is_empty() {
        return Ok(None);
    }
    let owned = speakers.iter().any(|voice| said(voice, "status") == "self");
    let invited = row.get("event").map(|event| list(event.get("attendees")));
    let candidates = invited
        .unwrap_or_default()
        .iter()
        .filter(|one| !said(one, "email").is_empty())
        .filter(|one| !(owned && one.get("self") == Some(&js(true))))
        .map(|one| {
            let email = said(one, "email");
            let name = Some(said(one, "name")).filter(|name| !name.is_empty());
            (name.unwrap_or_else(|| email.clone()), email.to_lowercase())
        })
        .collect();
    Ok(Some(Subject {
        version: version_of(sql, &entity)?,
        title: said(&row, "title"),
        entity,
        voices,
        candidates,
    }))
}

/// The one candidate of that name; none when two share it.
fn candidate<'a>(candidates: &'a [(String, String)], name: &str) -> Option<&'a (String, String)> {
    let wanted = canonical(name);
    let mut found = candidates.iter().filter(|one| canonical(&one.0) == wanted);
    let first = found.next();
    first.filter(|_| found.next().is_none())
}

fn proposed(
    voice: u32,
    name: &str,
    candidates: &[(String, String)],
    confidence: &str,
    reason: &str,
) -> Proposal {
    let known = candidate(candidates, name);
    Proposal {
        voice,
        email: known.map_or_else(String::new, |one| one.1.clone()),
        name: known.map_or_else(|| name.to_owned(), |one| one.0.clone()),
        person_id: None,
        confidence: confidence.to_owned(),
        reason: reason.to_owned(),
    }
}

/// Proposes a name for each unresolved voice and returns what the job tells about it.
pub async fn propose(
    store: &Store,
    infer: &dyn Infer,
    run: &dyn JobRun,
    recording: &str,
    hints: &[Hint],
) -> Result<Vec<(&'static str, JsValue)>, JobFailure> {
    let id = recording.to_owned();
    let found = store.read(move |sql| subject(sql, &id)).await?;
    let Some(found) = found else {
        return Ok(vec![("voice_proposals", js(0))]);
    };
    let (id, voices) = (recording.to_owned(), found.voices.clone());
    let mut evidence = store.read(move |sql| remembered(sql, &id, &voices)).await?;
    let from_memory = evidence.len();
    for voice in &found.voices {
        let Some(number) = voice_number(voice) else {
            continue;
        };
        let mut seen = HashSet::new();
        let anchored = hints.iter().filter(|hint| hint.voice == Some(number));
        for hint in anchored.clone() {
            if !seen.insert(hint.name.as_str()) {
                continue;
            }
            let same: Vec<f64> = anchored
                .clone()
                .filter(|other| other.name == hint.name)
                .map(|other| other.offset)
                .collect();
            let apart = same.last().unwrap_or(&0.0) - same.first().unwrap_or(&0.0);
            if same.len() < 2 || apart < 1500.0 {
                continue;
            }
            let reason =
                "La ventana de la llamada mostró este nombre en varios momentos de esta voz.";
            let name = &hint.name;
            evidence.push(proposed(number, name, &found.candidates, "medium", reason));
        }
    }
    let (entity, aligned) = (found.entity.clone(), hints);
    let entries = {
        let entity = entity.clone();
        let hints: Vec<Hint> = aligned
            .iter()
            .map(|hint| Hint {
                offset: hint.offset,
                name: hint.name.clone(),
                voice: hint.voice,
            })
            .collect();
        store.read(move |sql| batches(sql, &entity, &hints)).await?
    };
    let candidates: Vec<JsValue> = found
        .candidates
        .iter()
        .map(|(name, email)| record([("email", js(email.as_str())), ("name", js(name.as_str()))]))
        .collect();
    let labels: Vec<JsValue> = found
        .voices
        .iter()
        .filter_map(voice_number)
        .map(|voice| js(format!("v{voice}").as_str()))
        .collect();
    let mut from_model = Vec::new();
    let (mut reviewed, mut interrupted) = (0, false);
    for batch in &entries {
        run.check()?;
        let entity = entity.clone();
        let allowed = store.read(move |sql| reviewable(sql, &entity)).await?;
        let Some(config) = allowed else {
            break;
        };
        let content = record([
            ("title", js(found.title.as_str())),
            ("candidates", JsValue::Array(candidates.clone())),
            ("voices", JsValue::Array(labels.clone())),
            (
                "entries",
                JsValue::Array(batch.iter().map(Entry::to_js).collect()),
            ),
        ]);
        let asked = Extractor {
            infer,
            config: &config,
            cancel: run.cancel(),
            run: None,
        };
        let answer = asked.ask(INSTRUCTIONS, content, &RESPONSE).await;
        let Ok(given) = answer else {
            interrupted = true;
            break;
        };
        let answer = given.answer;
        reviewed += 1;
        for item in lenient(&answer, "matches", &MATCH).0 {
            let said = |key: &str| item[key].as_str().unwrap_or_default();
            let voice = found
                .voices
                .iter()
                .filter_map(voice_number)
                .find(|voice| format!("v{voice}") == said("voice_id"));
            let anchor = batch.iter().find(|entry| entry.id == said("evidence_id"));
            let (Some(voice), Some(anchor)) = (voice, anchor) else {
                continue;
            };
            let name = said("name");
            let literal = canonical(&anchor.text).contains(&canonical(name));
            if anchor.speaker != said("voice_id")
                || (candidate(&found.candidates, name).is_none() && !literal)
            {
                continue;
            }
            let (confidence, reason) = (said("confidence"), said("reason"));
            from_model.push(proposed(voice, name, &found.candidates, confidence, reason));
        }
    }
    run.check()?;
    // A section that was not reviewed may contradict an earlier one.
    if reviewed == entries.len() {
        evidence.append(&mut from_model);
    }
    let (id, version) = (recording.to_owned(), found.version.clone());
    let work = move |sql: &Transaction<'_>| save(sql, &id, &version, &evidence, from_memory);
    let Some(proposals) = crate::sql::write(&store.context.db, work).await? else {
        return Ok(vec![("voice_proposals", js(0))]);
    };
    let mut told = vec![
        ("voice_proposals", js(proposals)),
        ("voice_sections_reviewed", js(reviewed)),
    ];
    if interrupted {
        told.push(("voice_naming", js("failed")));
    }
    Ok(told)
}

/// Writes the proposals the evidence agrees on. `None` when the meeting changed meanwhile.
fn save(
    sql: &Transaction<'_>,
    recording: &str,
    reviewed: &str,
    evidence: &[Proposal],
    from_memory: usize,
) -> Result<Option<usize>> {
    let query = "SELECT r.speakers,s.current_version_id FROM recordings r JOIN sources s ON \
                 s.entity_id=r.entity_id WHERE r.id=$1 AND r.state='ready'";
    let Some(row) = one(sql, query, &[recording.into()])? else {
        return Ok(None);
    };
    if sql::text(&row, "current_version_id") != reviewed {
        return Ok(None);
    }
    let mut speakers = row.json("speakers")?.cloned().unwrap_or(JsValue::Null);
    let mut proposals = 0;
    if let JsValue::Array(voices) = &mut speakers {
        for voice in voices {
            if said(voice, "status") != "unresolved" {
                continue;
            }
            let number = voice_number(voice);
            let matches: Vec<(usize, &Proposal)> = evidence
                .iter()
                .enumerate()
                .filter(|(_, proposal)| Some(proposal.voice) == number)
                .collect();
            let names: HashSet<String> = matches
                .iter()
                .map(|(_, one)| canonical(&one.name))
                .collect();
            let chosen = matches
                .iter()
                .find(|(_, one)| one.person_id.is_some())
                .or_else(|| matches.iter().find(|(_, one)| one.confidence == "high"))
                .or_else(|| matches.first())
                .filter(|_| names.len() == 1);
            let JsValue::Object(members) = voice else {
                continue;
            };
            let at = members
                .iter()
                .position(|(key, _)| *key == "proposal".into());
            match chosen {
                Some((index, proposal)) => {
                    let value = proposal.to_js(*index < from_memory);
                    match at {
                        Some(at) => members[at].1 = value,
                        None => members.push(("proposal".into(), value)),
                    }
                    proposals += 1;
                }
                None => {
                    if let Some(at) = at {
                        members.remove(at);
                    }
                }
            }
        }
    }
    let params = [recording.into(), stringify(&speakers).into()];
    let query = "UPDATE recordings SET speakers=$2,updated_at=now() WHERE id=$1";
    sql.query(query, &params)?;
    Ok(Some(proposals))
}
