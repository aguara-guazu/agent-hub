//! Names for the voices of a recorded meeting. A proposal is kept next to the voiceprint and only a
//! person applies it; a confirmed voice is a manual assignment of its fragments, which survives
//! processing the recording again.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::{IMPORT_INPUT, ImportInput, ParticipantInput};
use hub_contracts::parse;
use hub_contracts::schema::{Schema, boolean, object, one_of, string, variants};
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::data::{Data, head, js, new_id, object as value};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::projects::sources::resolve_participant;
use crate::sql::{self, one};
use crate::store::Store;

const PENDING_LIMIT: usize = 50;
const UNPROCESSED: &str = "La grabación no existe o todavía no se procesó";

pub static DECISION: LazyLock<Schema> = LazyLock::new(|| {
    let one_person = |input: &Value| {
        let given = |key: &str| input.get(key).and_then(Value::as_str).is_some();
        Ok(given("email") != given("person_id"))
    };
    let confirm = object(vec![
        ("decision", one_of(&["confirm"])),
        ("email", string().email().optional()),
        ("person_id", string().uuid().optional()),
        ("remember", boolean().optional()),
    ])
    .strict()
    .refine_with(one_person, "Elegí una persona o un correo");
    let dismiss = object(vec![("decision", one_of(&["dismiss"]))]).strict();
    variants("decision", vec![confirm, dismiss])
});

#[derive(Deserialize)]
struct Decision {
    decision: String,
    email: Option<String>,
    person_id: Option<String>,
    remember: Option<bool>,
}

/// Somebody a voice can be.
struct Candidate {
    email: String,
    name: String,
}

impl Candidate {
    fn to_js(&self) -> JsValue {
        value([
            ("email", js(self.email.as_str())),
            ("name", js(self.name.as_str())),
        ])
    }
}

fn entries(value: Option<&JsValue>) -> &[JsValue] {
    match value {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

fn is(value: &JsValue, key: &str, expected: &str) -> bool {
    value.get(key) == Some(&js(expected))
}

fn number(value: &JsValue, key: &str) -> Option<f64> {
    match value.get(key) {
        Some(JsValue::Number(number)) => Some(*number),
        _ => None,
    }
}

fn text(value: &JsValue, key: &str) -> Option<String> {
    let found = value.get(key).map(JsValue::to_serde);
    let found = found.as_ref().and_then(Value::as_str);
    found.filter(|text| !text.is_empty()).map(str::to_owned)
}

fn column(row: &Row, name: &str) -> Result<JsValue> {
    Ok(row.json(name)?.unwrap_or(&JsValue::Null).clone())
}

/// The invitees of the event. Who records is one of them only when the microphone was not
/// attributed to them.
fn candidates(row: &Row) -> Result<Vec<Candidate>> {
    let speakers = column(row, "speakers")?;
    let owned = entries(Some(&speakers))
        .iter()
        .any(|voice| is(voice, "status", "self"));
    let event = column(row, "event")?;
    let invited = entries(event.get("attendees")).iter().filter_map(|one| {
        let email = text(one, "email")?;
        if owned && one.get("self") == Some(&js(true)) {
            return None;
        }
        Some(Candidate {
            name: text(one, "name").unwrap_or_else(|| email.clone()),
            email: email.to_lowercase(),
        })
    });
    Ok(invited.collect())
}

/// Number of the voice and text of every fragment of the current version of a meeting.
fn fragments(sql: &Transaction<'_>, entity: &str) -> Result<Vec<Row>> {
    let query = "SELECT f.text,CAST(f.metadata->>'voice' AS INTEGER) AS voice FROM fragments f \
                 JOIN sources s ON s.current_version_id=f.version_id WHERE s.entity_id=$1 ORDER \
                 BY f.ordinal";
    Ok(sql.query(query, &[entity.into()])?)
}

/// Voices still without a name, newest meeting first, each with its proposal, a sample of what it
/// said and the invitees to choose from.
pub fn pending(sql: &Transaction<'_>) -> Result<JsValue> {
    let query = "SELECT * FROM recordings WHERE state='ready' AND entity_id IS NOT NULL ORDER BY \
                 started_at DESC LIMIT 100";
    let mut items = Vec::new();
    'rows: for row in sql.query(query, &[])? {
        let speakers = column(&row, "speakers")?;
        let unresolved: Vec<&JsValue> = entries(Some(&speakers))
            .iter()
            .filter(|voice| is(voice, "status", "unresolved"))
            .collect();
        if unresolved.is_empty() {
            continue;
        }
        let entity = sql::text(&row, "entity_id");
        let spoken = fragments(sql, &entity)?;
        let invited = candidates(&row)?;
        let shown = sql::json(&row)?;
        let field = |name: &str| shown.get(name).cloned().unwrap_or(JsValue::Null);
        for voice in unresolved {
            let numbered = number(voice, "voice");
            let sample = spoken.iter().find(|fragment| {
                let found = sql::json(fragment).ok();
                found.and_then(|found| number(&found, "voice")) == numbered
            });
            let sample = sample
                .map(|fragment| sql::text(fragment, "text"))
                .filter(|text| !text.is_empty());
            let Some(sample) = sample else {
                continue;
            };
            let seconds = number(voice, "seconds").unwrap_or_default();
            items.push(value([
                ("recording_id", field("id")),
                ("entity_id", field("entity_id")),
                ("title", field("title")),
                ("started_at", field("started_at")),
                (
                    "voice",
                    voice.get("voice").cloned().unwrap_or(JsValue::Null),
                ),
                // Halves go up, as `Math.round` does with what is never negative.
                ("seconds", JsValue::Number((seconds + 0.5).floor())),
                ("sample", JsValue::String(head(&sample, 200))),
                (
                    "proposal",
                    voice.get("proposal").cloned().unwrap_or(JsValue::Null),
                ),
                (
                    "candidates",
                    JsValue::Array(invited.iter().map(Candidate::to_js).collect()),
                ),
            ]));
            if items.len() >= PENDING_LIMIT {
                break 'rows;
            }
        }
    }
    Ok(value([("items", JsValue::Array(items))]))
}

/// Gives every fragment of a voice in one version to a person. Returns how many there were.
pub fn assign(
    sql: &Transaction<'_>,
    entity: &str,
    version: &str,
    voice: u32,
    person: &str,
) -> Result<usize> {
    let query = "UPDATE fragments SET speaker_id=$2,metadata=jsonb_merge(metadata,\
                 '{\"manual_assignment\":true,\"speaker_resolution\":\"confirmed_voice\"}') WHERE \
                 version_id=$1 AND CAST(metadata->>'voice' AS INTEGER)=$3 RETURNING id";
    let params = [version.into(), person.into(), Param::Number(voice.into())];
    let updated = sql.query(query, &params)?;
    sql.query(
        "INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'participant') ON CONFLICT DO \
         NOTHING",
        &[new_id().into(), entity.into(), person.into()],
    )?;
    Ok(updated.len())
}

fn recording(sql: &Transaction<'_>, id: &str) -> Result<Row> {
    let query = "SELECT * FROM recordings WHERE id=$1";
    let row = one(sql, query, &[id.into()])?;
    let processed = row.filter(|row| !sql::text(row, "entity_id").is_empty());
    Ok(processed.ok_or_else(|| ContractError::new(404, UNPROCESSED))?)
}

/// The person of an invited address, creating them on their first appearance.
fn invitee(sql: &Transaction<'_>, candidate: &Candidate) -> Result<String> {
    let external = format!("recording-voice:{}", candidate.email);
    let from: ImportInput = parse(
        &IMPORT_INPUT,
        Some(&json!({ "external_id": external, "kind": "meeting", "title": "-" })),
    )?;
    let person = ParticipantInput {
        external_id: external.clone(),
        name: candidate.name.clone(),
        email: Some(candidate.email.clone()),
        person_id: None,
        identity_verified: false,
        email_status: None,
        email_source: None,
        email_candidates: None,
    };
    resolve_participant(sql, &from, &person)?;
    let query = "SELECT person_id FROM identities WHERE provider='manual' AND account='local' AND \
                 external_id=$1";
    let found = one(sql, query, &[external.into()])?;
    let found = found.map(|row| sql::text(&row, "person_id"));
    let found = found.filter(|person| !person.is_empty());
    Ok(found.ok_or_else(|| ContractError::new(409, "No se pudo resolver la persona"))?)
}

/// Confirms who a voice is, or leaves it unnamed. Confirming assigns every fragment of the voice in
/// the current version of the meeting.
pub async fn decide(store: &Store, id: &str, voice: u32, body: Option<&Value>) -> Result<JsValue> {
    let input: Decision = parse(&DECISION, body)?;
    let email = match input.decision.as_str() {
        "confirm" => input.email.map(|email| email.to_lowercase()),
        _ => None,
    };
    let chosen = input.person_id.filter(|_| input.decision == "confirm");
    let recorded = id.to_owned();
    let (person, candidate) = store
        .read(move |sql| {
            let known = recording(sql, &recorded)?;
            let invited = match &email {
                Some(email) => {
                    let found = candidates(&known)?;
                    found.into_iter().find(|one| one.email == *email)
                }
                None => None,
            };
            let Some(chosen) = chosen else {
                if email.is_some() {
                    let absent = "Esa persona no figura entre los invitados de la reunión";
                    check(invited.is_some(), absent, 422)?;
                }
                return Ok((None, invited));
            };
            let query = "SELECT id,title FROM entities WHERE id=$1 AND kind='person' AND \
                         data->>'merged_into' IS NULL";
            let person = one(sql, query, &[chosen.into()])?;
            let gone = "La persona seleccionada ya no está disponible";
            let person = person.ok_or_else(|| ContractError::new(422, gone))?;
            let candidate = Candidate {
                email: String::new(),
                name: sql::text(&person, "title"),
            };
            Ok((Some(sql::text(&person, "id")), Some(candidate)))
        })
        .await?;
    let person = match (person, &candidate) {
        (None, Some(candidate)) => {
            let invited = Candidate {
                email: candidate.email.clone(),
                name: candidate.name.clone(),
            };
            Some(store.change(move |sql| invitee(sql, &invited)).await?)
        }
        (person, _) => person,
    };
    let (id, remember) = (id.to_owned(), input.remember == Some(true));
    // The list of voices is read and written together, so that a proposal or another decision saved
    // meanwhile is not overwritten.
    store
        .change(move |sql| {
            let row = recording(sql, &id)?;
            let busy = "La grabación se está procesando; probá de nuevo en un momento";
            check(sql::text(&row, "state") == "ready", busy, 409)?;
            let mut speakers = entries(Some(&column(&row, "speakers")?)).to_vec();
            let found = speakers.iter().position(|one| {
                number(one, "voice") == Some(voice.into()) && !is(one, "status", "self")
            });
            let absent = || ContractError::new(404, "Esa voz no existe en la grabación");
            let at = found.ok_or_else(absent)?;
            let entity = sql::text(&row, "entity_id");
            let mut chosen = Data::new(speakers.get(at));
            let mut updated = 0;
            let status = match (&person, &candidate) {
                (Some(person), Some(candidate)) => {
                    let query = "SELECT current_version_id FROM sources WHERE entity_id=$1";
                    let version = one(sql, query, &[entity.as_str().into()])?;
                    let version = version.map(|row| sql::text(&row, "current_version_id"));
                    let version = version.filter(|version| !version.is_empty());
                    let gone = "La reunión ya no tiene una versión vigente";
                    let version = version.ok_or_else(|| ContractError::new(409, gone))?;
                    updated = assign(sql, &entity, &version, voice, person)?;
                    chosen.set("status", "confirmed");
                    chosen.set("remember", remember);
                    chosen.set("person_id", person.as_str());
                    chosen.set("label", candidate.name.as_str());
                    let query = "DELETE FROM rule_runs WHERE version_id=$1";
                    sql.query(query, &[version.as_str().into()])?;
                    let payload = value([("version_id", js(version.as_str()))]);
                    enqueue(sql, "process", payload, &format!("process:{version}"))?;
                    "confirmed"
                }
                _ => {
                    chosen.set("status", "dismissed");
                    "dismissed"
                }
            };
            if let Some(slot) = speakers.get_mut(at) {
                *slot = chosen.into_value();
            }
            let stored = hub_js::stringify(&JsValue::Array(speakers));
            sql.query(
                "UPDATE recordings SET speakers=$2,updated_at=now() WHERE id=$1",
                &[id.as_str().into(), stored.into()],
            )?;
            let mut answer = vec![("updated", js(updated)), ("status", js(status))];
            if let Some(person) = person {
                answer.push(("person_id", js(person)));
            }
            let answer = answer.into_iter();
            Ok(JsValue::Object(
                answer.map(|(key, item)| (key.into(), item)).collect(),
            ))
        })
        .await
}
