//! Import of a source: its entity, its versions, its fragments and who takes part in it.

use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::memory::{
    EntityKind, FragmentInput, IMPORT_INPUT, ImportInput, ParticipantInput,
};
use hub_js::{JsValue, lower};
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use crate::data::{Data, canonical, hash, js, new_id, object, same, to_text, truthy};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::projects::entities::{
    attach_projects, audit, check_id, check_projects, distinct, require_entity, require_writable,
};
use crate::projects::people::{is_placeholder, unify_by_email};
use crate::sql::{exists, json, one, text, texts};
use crate::transcriptions::transcript::{Part, parse_transcript, split_text};

/// UTF-16 units of the fragments a plain text is cut into.
pub(crate) const FRAGMENT_UNITS: usize = 1800;

/// An import checked and cut into fragments, ready for its transaction.
pub struct Prepared {
    input: ImportInput,
    parts: Vec<Part>,
    /// The original as it is kept, one file per content.
    original: String,
    digest: String,
    key: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Imported {
    pub entity_id: String,
    pub source_id: String,
    pub version_id: String,
    /// The current version already had this content.
    pub duplicate: bool,
    pub fragments: usize,
}

impl Imported {
    pub fn json(&self) -> JsValue {
        object([
            ("entity_id", js(self.entity_id.as_str())),
            ("source_id", js(self.source_id.as_str())),
            ("version_id", js(self.version_id.as_str())),
            ("duplicate", js(self.duplicate)),
            ("fragments", js(self.fragments)),
        ])
    }
}

impl From<&FragmentInput> for Part {
    fn from(input: &FragmentInput) -> Self {
        Self {
            text: input.text.as_str().into(),
            external_id: input.external_id.clone(),
            speaker: input.speaker.clone(),
            start_time: input.start_time.clone(),
            end_time: input.end_time.clone(),
            offset_ms: input.offset_ms.map(|offset| offset as f64),
            project_ids: input.project_ids.clone(),
            metadata: Data::from(&input.metadata),
        }
    }
}

/// What makes two versions the same: the kind and the fragments. The rest of what a provider sends
/// (revisions, tags, participants) changes between reads of the same content.
fn content_key(kind: Option<&JsValue>, fragments: Option<&JsValue>) -> String {
    let or_null = |value: Option<&JsValue>| value.cloned().unwrap_or(JsValue::Null);
    hash(&object([
        ("kind", or_null(kind)),
        ("fragments", or_null(fragments)),
    ]))
}

pub fn prepare(raw: Option<&Value>) -> Result<Prepared> {
    finish(IMPORT_INPUT.parse(raw)?, None)
}

/// [`prepare`] of a content cut beforehand, whose fragments `raw` does not carry: a cut may split a
/// character in two, which the text of `raw` cannot hold.
pub fn prepare_parts(raw: &Value, parts: Vec<Part>) -> Result<Prepared> {
    let mut raw = raw.clone();
    raw["fragments"] = parts.iter().map(|part| part.value().to_serde()).collect();
    finish(IMPORT_INPUT.parse(Some(&raw))?, Some(parts))
}

fn finish(value: Value, parts: Option<Vec<Part>>) -> Result<Prepared> {
    let mut normalized = Data::new(Some(&JsValue::from(&value)));
    let input: ImportInput =
        serde_json::from_value(value).map_err(|_| ContractError::internal())?;
    let parts = if let Some(parts) = parts {
        parts
    } else if !input.fragments.is_empty() {
        input.fragments.iter().map(Part::from).collect()
    } else if input.kind == EntityKind::Meeting {
        parse_transcript(&input.text)
    } else {
        split_text(&input.text, FRAGMENT_UNITS)
    };
    let filled = !parts.is_empty() || input.kind == EntityKind::Event;
    check(filled, "El contenido está vacío", 422)?;
    let fragments = JsValue::Array(parts.iter().map(Part::value).collect());
    normalized.put("fragments".into(), fragments);
    Ok(Prepared {
        key: content_key(normalized.get("kind"), normalized.get("fragments")),
        digest: hash(normalized.value()),
        original: canonical(normalized.value()),
        input,
        parts,
    })
}

pub fn originals(directory: &Path) -> PathBuf {
    directory.join("originals")
}

/// A name the service gave: never a path that came from outside.
pub(crate) fn is_original(name: &str) -> bool {
    let hexadecimal = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    name.strip_suffix(".json")
        .is_some_and(|digest| digest.len() == 64 && digest.bytes().all(hexadecimal))
}

pub(crate) fn private_folder(path: &Path) -> Result<()> {
    let mut folders = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folders, 0o700);
    Ok(folders.recursive(true).create(path)?)
}

/// Written once per content. A transaction that fails leaves the file for the maintenance.
fn keep_original(directory: &Path, name: &str, content: &str) -> Result<()> {
    let directory = originals(directory);
    private_folder(&directory)?;
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let created = options
        .write(true)
        .create_new(true)
        .open(directory.join(name));
    match created {
        Ok(mut file) => Ok(file.write_all(content.as_bytes())?),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The original of a version, as it was imported.
pub fn original(sql: &Transaction<'_>, directory: &Path, version: &str) -> Result<JsValue> {
    check_id(version)?;
    let query = "SELECT original_path FROM versions WHERE id=$1";
    let missing = || ContractError::new(404, "Versión inexistente");
    let row = one(sql, query, &[version.into()])?.ok_or_else(missing)?;
    let name = text(&row, "original_path");
    check(is_original(&name), "Ruta de original inválida", 422)?;
    let content = fs::read_to_string(originals(directory).join(name))?;
    Ok(hub_js::parse(&content)?)
}

/// Whether the current version has this content. One stored before the keys existed gets its own
/// from the original, so that an unchanged source does not get a new version.
fn is_current(
    sql: &Transaction<'_>,
    directory: &Path,
    version: Option<&str>,
    key: &str,
) -> Result<bool> {
    let Some(version) = version else {
        return Ok(false);
    };
    let row = one(
        sql,
        "SELECT original_path,metadata->>'content_key' AS content_key FROM versions WHERE id=$1",
        &[version.into()],
    )?;
    let Some(row) = row else {
        return Ok(false);
    };
    let name = text(&row, "original_path");
    let mut stored = text(&row, "content_key");
    if stored.is_empty() && is_original(&name) {
        let content = match fs::read_to_string(originals(directory).join(name)) {
            Ok(content) => content,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let content = hub_js::parse(&content)?;
        stored = content_key(content.get("kind"), content.get("fragments"));
        sql.query(
            "UPDATE versions SET metadata=json_set(metadata,'$.content_key',$2) WHERE id=$1",
            &[version.into(), stored.as_str().into()],
        )?;
    }
    Ok(stored == key)
}

/// The entity and the source this import belongs to.
fn source_of(sql: &Transaction<'_>, input: &ImportInput) -> Result<Row> {
    let account = [
        Param::from(input.provider.as_str()),
        input.account.as_str().into(),
        input.external_id.as_str().into(),
    ];
    let known = one(
        sql,
        "SELECT * FROM sources WHERE provider=$1 AND account=$2 AND external_id=$3",
        &account,
    )?;
    let mut data = Data::from(&input.metadata);
    data.set("occurred_at", input.occurred_at.clone());
    data.set("timezone", input.timezone.clone());
    data.set("provider", input.provider.as_str());
    let kind = to_text(&js(serde_json::to_value(input.kind).unwrap_or_default()));
    if let Some(source) = known {
        let entity = require_writable(sql, &text(&source, "entity_id"), None)?;
        let message = "El ID externo ya pertenece a otro tipo de fuente";
        check(entity.kind == kind, message, 409)?;
        sql.query(
            "UPDATE entities SET title=CASE WHEN (data->>'manual_title') IN (1,'true') THEN title \
             ELSE $2 END,data=jsonb_merge(data,$3),updated_at=clock_timestamp() WHERE id=$1",
            &[
                entity.id.into(),
                input.title.as_str().into(),
                (&data).into(),
            ],
        )?;
        return Ok(source);
    }
    let entity = new_id();
    sql.query(
        "INSERT INTO entities(id,kind,title,data) VALUES($1,$2,$3,$4)",
        &[
            entity.as_str().into(),
            kind.into(),
            input.title.as_str().into(),
            (&data).into(),
        ],
    )?;
    let [provider, account, external] = account;
    let source = one(
        sql,
        "INSERT INTO sources(id,entity_id,provider,account,external_id,url,connector_id) \
         VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING *",
        &[
            new_id().into(),
            entity.into(),
            provider,
            account,
            external,
            input.url.clone().into(),
            input.connector_id.clone().into(),
        ],
    )?;
    Ok(source.ok_or_else(|| hub_store::Error::rejected("empty_returning"))?)
}

/// Fragments of the previous version whose project or speaker the person chose.
struct Corrections(Vec<Row>);

impl Corrections {
    fn of(sql: &Transaction<'_>, version: Option<&str>) -> Result<Self> {
        let Some(version) = version else {
            return Ok(Self(Vec::new()));
        };
        let rows = sql.query(
            "SELECT f.*,COALESCE((SELECT json_group_array(fp.project_id) FROM fragment_projects fp \
             WHERE fp.fragment_id=f.id),'[]') AS \"project_ids:json\" FROM fragments f WHERE \
             f.version_id=$1 AND (f.metadata->>'manual_assignment') IN (1,'true')",
            &[version.into()],
        )?;
        Ok(Self(rows))
    }

    /// The only correction this fragment continues; none when there is a doubt.
    fn for_part(&self, provider: &str, parts: &[Part], part: &Part) -> Result<Option<&Row>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let own_text = JsValue::String(part.text.clone());
        let external = part.external_id.as_deref().filter(|id| !id.is_empty());
        let unique = |same: &dyn Fn(&&Part) -> bool| parts.iter().filter(same).count() == 1;
        let unique_external =
            external.is_some() && unique(&|other| other.external_id == part.external_id);
        let was = part
            .metadata
            .get("original_text")
            .filter(|text| truthy(Some(text)));
        let tab = part.metadata.get("tab");
        let moved = |old: &Data, old_text: &JsValue| {
            provider == "google"
                && was.is_some()
                && !old.truthy("external_id")
                && same(old.get("tab"), tab)
                && same(Some(old_text), was)
                && unique(&|other| {
                    same(other.metadata.get("original_text"), was)
                        && same(other.metadata.get("tab"), tab)
                })
        };
        let speaker = part.speaker.as_deref().map_or(JsValue::Null, js);
        let mut found = None;
        for row in &self.0 {
            let old = Data::new(row.json("metadata")?);
            let old_text = js(text(row, "text"));
            let continues = (unique_external && old.string("external_id") == part.external_id)
                || (external.is_none()
                    && old_text == own_text
                    && same(old.get("speaker_label"), Some(&speaker)))
                || moved(&old, &old_text);
            if continues && found.replace(row).is_some() {
                return Ok(None);
            }
        }
        Ok(found)
    }
}

/// Runs in the transaction of [`crate::store::Store::ingest`], with the originals locked.
/// Projects merged into others stay valid here: what is imported keeps its history.
pub fn ingest(
    sql: &Transaction<'_>,
    directory: &Path,
    prepared: &Prepared,
    actor: &str,
    index_only: bool,
) -> Result<Imported> {
    let Prepared { input, parts, .. } = prepared;
    check_projects(sql, &input.project_ids, false)?;
    let source = source_of(sql, input)?;
    let (source_id, entity) = (text(&source, "id"), text(&source, "entity_id"));
    let previous = source.text("current_version_id");
    attach_projects(sql, &entity, &input.project_ids, false)?;
    let inherited = texts(
        &sql.query(
            "SELECT to_id FROM links WHERE from_id=$1 AND type='project'",
            &[entity.as_str().into()],
        )?,
        "to_id",
    );
    // Who takes part may be known better even when the text did not change.
    let mut people: HashMap<String, String> = HashMap::new();
    for person in &input.participants {
        let id = resolve_participant(sql, input, person)?;
        people.insert(person.external_id.clone(), id);
    }
    let mut imported = Imported {
        entity_id: entity.clone(),
        source_id: source_id.clone(),
        version_id: String::new(),
        duplicate: false,
        fragments: parts.len(),
    };
    if let Some(version) = previous
        && is_current(sql, directory, previous, &prepared.key)?
    {
        let query = "UPDATE sources SET synced_at=now(),status='active' WHERE id=$1";
        sql.query(query, &[source_id.into()])?;
        imported.version_id = version.to_owned();
        imported.duplicate = true;
        return Ok(imported);
    }
    let existing = one(
        sql,
        "SELECT id FROM versions WHERE source_id=$1 AND (content_hash=$2 OR \
         metadata->>'content_key'=$3) ORDER BY created_at DESC LIMIT 1",
        &[
            source_id.as_str().into(),
            prepared.digest.as_str().into(),
            prepared.key.as_str().into(),
        ],
    )?;
    let existing = existing.map(|row| text(&row, "id"));
    if existing.is_some() && existing.as_deref() == previous {
        let query = "UPDATE sources SET synced_at=now(),status='active' WHERE id=$1";
        sql.query(query, &[source_id.into()])?;
        imported.version_id = existing.unwrap_or_default();
        imported.duplicate = true;
        return Ok(imported);
    }
    let version = existing.clone().unwrap_or_else(new_id);
    imported.version_id.clone_from(&version);
    if existing.is_none() {
        let name = format!("{}.json", prepared.digest);
        keep_original(directory, &name, &prepared.original)?;
        let mut metadata = Data::from(&input.metadata);
        metadata.set("content_key", prepared.key.as_str());
        sql.query(
            "INSERT INTO versions(id,source_id,content_hash,original_path,metadata) \
             VALUES($1,$2,$3,$4,$5)",
            &[
                version.as_str().into(),
                source_id.as_str().into(),
                prepared.digest.as_str().into(),
                name.into(),
                (&metadata).into(),
            ],
        )?;
        let corrections = Corrections::of(sql, previous)?;
        for (ordinal, part) in parts.iter().enumerate() {
            let correction = corrections.for_part(&input.provider, parts, part)?;
            let at = Place {
                entity: &entity,
                version: &version,
                ordinal,
                inherited: &inherited,
            };
            add_fragment(sql, input, part, correction, &mut people, &at)?;
        }
    }
    sql.query(
        "UPDATE sources SET current_version_id=$2,url=COALESCE($3,url),status='active',\
         synced_at=now() WHERE id=$1",
        &[
            source_id.as_str().into(),
            version.as_str().into(),
            input.url.clone().into(),
        ],
    )?;
    if let Some(previous) = previous.filter(|previous| *previous != version) {
        mark_stale(sql, previous, true)?;
        // A version that is current again is not extracted twice: its facts stop being stale.
        if existing.is_some() {
            mark_stale(sql, &version, false)?;
        }
    }
    let before = object([("previous_version", previous.map_or(JsValue::Null, js))]);
    let after = object([
        ("version_id", js(version.as_str())),
        ("fragments", js(parts.len())),
    ]);
    audit(sql, &entity, "imported", actor, before, after)?;
    let mut payload = Data::new(Some(&object([("version_id", js(version.as_str()))])));
    if index_only {
        payload.set("index_only", true);
    }
    enqueue(
        sql,
        "process",
        payload.into_value(),
        &format!("process:{version}"),
    )?;
    // An attachment has nothing to describe until its text was read.
    let wanted = input.metadata.get("infer_metadata") == Some(&Value::Bool(true));
    let annotation = |part: &Part| part.metadata.get("annotation") == Some(&JsValue::Bool(true));
    let undescribed = "SELECT 1 FROM entities WHERE id=$1 AND (data->>'inferred_metadata') IS NULL";
    if wanted && !parts.iter().all(annotation) && exists(sql, undescribed, &[entity.into()])? {
        let payload = object([("version_id", js(version.as_str()))]);
        enqueue(
            sql,
            "describe_source",
            payload,
            &format!("describe:{version}"),
        )?;
    }
    Ok(imported)
}

/// Where a fragment goes.
struct Place<'a> {
    entity: &'a str,
    version: &'a str,
    ordinal: usize,
    /// Projects of the source.
    inherited: &'a [String],
}

fn add_fragment(
    sql: &Transaction<'_>,
    input: &ImportInput,
    part: &Part,
    correction: Option<&Row>,
    people: &mut HashMap<String, String>,
    at: &Place<'_>,
) -> Result<()> {
    let label = part
        .speaker
        .as_deref()
        .filter(|speaker| !speaker.is_empty());
    let mut speaker = None;
    if let Some(label) = label {
        speaker = people.get(label).cloned();
        if speaker.is_none() {
            // A name in the text only means someone within this source.
            let person = ParticipantInput {
                external_id: format!("{}:speaker:{label}", input.external_id),
                name: label.to_owned(),
                email: None,
                person_id: None,
                identity_verified: false,
                email_status: None,
                email_source: None,
                email_candidates: None,
            };
            let id = resolve_participant(sql, input, &person)?;
            people.insert(label.to_owned(), id.clone());
            speaker = Some(id);
        }
    }
    let corrected = match correction {
        Some(row) => {
            speaker = row.text("speaker_id").map(str::to_owned);
            let projects = Data::new(Some(&json(row)?)).strings("project_ids");
            Some(projects)
        }
        None => None,
    };
    let explicit = corrected.is_some() || part.project_ids.is_some();
    let projects = corrected
        .or_else(|| part.project_ids.clone())
        .unwrap_or_else(|| at.inherited.to_vec());
    check_projects(sql, &projects, false)?;
    let mut metadata = part.metadata.clone();
    metadata.set("external_id", part.external_id.clone());
    metadata.set("explicit_projects", explicit);
    metadata.set("speaker_label", part.speaker.clone());
    if let Some(row) = correction {
        metadata.set("manual_assignment", true);
        metadata.set("corrected_from", text(row, "id"));
    }
    let id = new_id();
    sql.query(
        "INSERT INTO fragments(id,version_id,ordinal,text,speaker_id,start_time,end_time,\
         offset_ms,metadata) VALUES($1,$2,$3,$4,$5,ts($6),ts($7),$8,$9)",
        &[
            id.as_str().into(),
            at.version.into(),
            Param::Number(at.ordinal as f64),
            part.text.to_string_lossy().into(),
            speaker.clone().into(),
            part.start_time.clone().into(),
            part.end_time.clone().into(),
            part.offset_ms.into(),
            (&metadata).into(),
        ],
    )?;
    for project in distinct(&projects) {
        sql.query(
            "INSERT INTO fragment_projects VALUES($1,$2)",
            &[id.as_str().into(), project.as_str().into()],
        )?;
    }
    attach_projects(sql, at.entity, &projects, false)?;
    if let Some(speaker) = speaker {
        sql.query(
            "INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'participant') ON CONFLICT \
             DO NOTHING",
            &[new_id().into(), at.entity.into(), speaker.into()],
        )?;
    }
    Ok(())
}

/// Marks the facts that quote a version.
fn mark_stale(sql: &Transaction<'_>, version: &str, stale: bool) -> Result<()> {
    sql.query(
        "UPDATE entities SET data=jsonb_merge(data,$2) WHERE id IN (SELECT ev.entity_id FROM \
         evidence ev JOIN fragments f ON f.id=ev.fragment_id WHERE f.version_id=$1)",
        &[version.into(), Param::Json(object([("stale", js(stale))]))],
    )?;
    Ok(())
}

/// The profile of someone a provider names, created the first time.
pub fn resolve_participant(
    sql: &Transaction<'_>,
    input: &ImportInput,
    person: &ParticipantInput,
) -> Result<String> {
    let actor = format!("connector:{}", input.provider);
    let account = || {
        [
            Param::from(input.provider.as_str()),
            input.account.as_str().into(),
            person.external_id.as_str().into(),
        ]
    };
    let existing = one(
        sql,
        "SELECT * FROM identities WHERE provider=$1 AND account=$2 AND external_id=$3",
        &account(),
    )?;
    let given = person.email.as_deref().filter(|email| !email.is_empty());
    let email = person
        .email
        .as_deref()
        .map(|email| lower(email).into_owned());
    let status = match given {
        Some(_) => "verified",
        None => person.email_status.as_deref().unwrap_or("missing"),
    };
    let contact = object([
        ("email", js(email.clone())),
        ("email_status", js(status)),
        ("email_source", js(person.email_source.clone())),
        (
            "email_candidates",
            js(person.email_candidates.clone().unwrap_or_default()),
        ),
    ]);
    let Some(existing) = existing else {
        let id = match &person.person_id {
            Some(id) => require_entity(sql, id, Some("person"))?.id,
            None => {
                let name = match person.name.as_str() {
                    "" => "Participante sin identificar",
                    name => name,
                };
                let known = person.identity_verified;
                let mut data = Data::new(Some(&contact));
                data.set("identity_verified", known);
                let status = if known { "verified" } else { "unresolved" };
                data.set("identity_status", status);
                let id = new_id();
                sql.query(
                    "INSERT INTO entities(id,kind,title,data) VALUES($1,'person',$2,$3)",
                    &[id.as_str().into(), name.into(), (&data).into()],
                )?;
                id
            }
        };
        let [provider, name, external] = account();
        sql.query(
            "INSERT INTO identities(provider,account,external_id,person_id,display_name,email,\
             verified) VALUES($1,$2,$3,$4,$5,$6,$7)",
            &[
                provider,
                name,
                external,
                id.as_str().into(),
                person.name.as_str().into(),
                person.email.clone().into(),
                person.identity_verified.into(),
            ],
        )?;
        // The same email under another account belongs to the profile that already has it.
        return match email.filter(|email| !email.is_empty()) {
            Some(_) => Ok(unify_by_email(sql, &id, &actor, "provider_email", false)?.person_id),
            None => Ok(id),
        };
    };
    let entity = require_entity(sql, &text(&existing, "person_id"), Some("person"))?;
    let mut data = entity.data.clone();
    // What the provider verified replaces an inference, never a correction of the person.
    let inferred = data.string("email_source").as_deref() == Some("ai_auto_confirmed");
    let replaceable = !data.truthy("email")
        || (email.is_some() && data.string("email") == email)
        || (inferred && given.is_some());
    if !data.truthy("manual_email") && replaceable {
        data.assign(&contact);
    }
    if person.identity_verified {
        data.set("identity_verified", true);
        data.set("identity_status", "verified");
    }
    // A read without a name does not rename a profile that has one.
    let name = match is_placeholder(&person.name) && !is_placeholder(&entity.title) {
        true => &entity.title,
        false => &person.name,
    };
    let manual = data.truthy("manual_title");
    let renamed = !manual && !name.is_empty() && entity.title != *name;
    if renamed || canonical(data.value()) != canonical(entity.data.value()) {
        let title = if manual || name.is_empty() {
            &entity.title
        } else {
            name
        };
        sql.query(
            "UPDATE entities SET title=$2,data=$3,updated_at=now() WHERE id=$1",
            &[
                entity.id.as_str().into(),
                title.as_str().into(),
                (&data).into(),
            ],
        )?;
        let before = entity.data.value().clone();
        let after = data.value().clone();
        audit(sql, &entity.id, "identity.refreshed", &actor, before, after)?;
    }
    let shown = match is_placeholder(&person.name) {
        true => existing.text("display_name").map(str::to_owned),
        false => Some(person.name.clone()),
    };
    let [provider, account, external] = account();
    sql.query(
        "UPDATE identities SET display_name=$4,email=COALESCE($5,email),verified=(verified OR $6) \
         WHERE provider=$1 AND account=$2 AND external_id=$3",
        &[
            provider,
            account,
            external,
            shown.into(),
            person.email.clone().into(),
            person.identity_verified.into(),
        ],
    )?;
    if data.truthy("email") && data.get("email") != entity.data.get("email") {
        let unified = unify_by_email(sql, &entity.id, &actor, "provider_email", false)?;
        return Ok(unified.person_id);
    }
    Ok(entity.id)
}

/// The import that replaces the text of a note, or `None` when its text did not come from an
/// import and only its data changes.
pub fn rewritten(
    sql: &Transaction<'_>,
    directory: &Path,
    id: &str,
    title: Option<&str>,
    patch: &Data,
) -> Result<Option<Prepared>> {
    check_id(id)?;
    let query = "SELECT * FROM sources WHERE entity_id=$1 AND provider='manual'";
    let Some(source) = one(sql, query, &[id.into()])? else {
        return Ok(None);
    };
    let Some(version) = source.text("current_version_id") else {
        return Ok(None);
    };
    let original = original(sql, directory, version)?.to_serde();
    let original = IMPORT_INPUT.parse(Some(&original))?;
    let body = hub_contracts::schema::string().trim().min(1).max(5_000_000);
    let body: String = parse(&body, patch.get("text").map(JsValue::to_serde).as_ref())?;
    let current = require_writable(sql, id, None)?;
    let projects = sql.query(
        "SELECT to_id FROM links WHERE from_id=$1 AND type='project'",
        &[id.into()],
    )?;
    let mut next = Data::new(Some(&JsValue::from(&original)));
    for key in ["provider", "account", "external_id"] {
        next.set(key, text(&source, key));
    }
    if let Some(title) = title {
        next.set("title", title);
    }
    next.set("text", body);
    next.set("fragments", Vec::<Value>::new());
    next.set("project_ids", texts(&projects, "to_id"));
    let mut metadata = Data::new(next.get("metadata"));
    metadata.assign(current.data.value());
    metadata.assign(patch.value());
    next.put("metadata".into(), metadata.into_value());
    prepare(Some(&next.value().to_serde())).map(Some)
}

/// Gives a fragment the projects and the speaker the person chose. `speaker` is `None` to keep it
/// and `Some(None)` to leave it without one.
pub fn assign_fragment(
    sql: &Transaction<'_>,
    fragment: &str,
    projects: &[String],
    speaker: Option<Option<&str>>,
    actor: &str,
) -> Result<JsValue> {
    check_id(fragment)?;
    let query = "SELECT * FROM fragments WHERE id=$1";
    let missing = || ContractError::new(404, "Fragmento inexistente");
    let before = one(sql, query, &[fragment.into()])?.ok_or_else(missing)?;
    check_projects(sql, projects, true)?;
    if let Some(person) = speaker.flatten().filter(|id| !id.is_empty()) {
        require_writable(sql, person, Some("person"))?;
    }
    let query = "DELETE FROM fragment_projects WHERE fragment_id=$1";
    sql.query(query, &[fragment.into()])?;
    for project in distinct(projects) {
        sql.query(
            "INSERT INTO fragment_projects VALUES($1,$2)",
            &[fragment.into(), project.as_str().into()],
        )?;
    }
    let kept = before.text("speaker_id");
    sql.query(
        "UPDATE fragments SET speaker_id=$2,metadata=jsonb_merge(metadata,\
         '{\"explicit_projects\":true,\"manual_assignment\":true}') WHERE id=$1",
        &[fragment.into(), speaker.unwrap_or(kept).into()],
    )?;
    let version = text(&before, "version_id");
    let query = "SELECT s.entity_id FROM sources s JOIN versions v ON v.source_id=s.id WHERE \
                 v.id=$1";
    let source = one(sql, query, &[version.as_str().into()])?;
    let source = source.ok_or_else(|| hub_store::Error::rejected("source_missing"))?;
    let entity = text(&source, "entity_id");
    attach_projects(sql, &entity, projects, true)?;
    let mut after = Data::new(Some(&object([
        ("fragment_id", js(fragment)),
        ("projects", js(projects.to_vec())),
    ])));
    if let Some(person) = speaker {
        after.set("person_id", person);
    }
    let after = after.into_value();
    audit(
        sql,
        &entity,
        "fragment.assigned",
        actor,
        json(&before)?,
        after,
    )?;
    let query = "DELETE FROM rule_runs WHERE version_id=$1";
    sql.query(query, &[version.as_str().into()])?;
    let payload = object([("version_id", js(version.as_str()))]);
    enqueue(sql, "process", payload, &format!("process:{version}"))?;
    Ok(object([("updated", js(true))]))
}
