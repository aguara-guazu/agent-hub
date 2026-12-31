//! `SharedPublications` of `sharing/publications.ts`: the sources, tables and tasks a shared
//! project exchanges, and their local copies. Whoever reads or writes originals is to hold them
//! locked ([`crate::store::Store::with_originals`]).

mod materialize;
mod objects;
mod sync;
mod views;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_js::{JsString, JsValue, iso_string, parse_date};
use hub_net::{digest, lenient_base64, validate_payload};
use hub_store::Param;
use sha2::{Digest, Sha256};

use crate::AgentContext;
use crate::data::{Data, head, js, new_id, object, string, to_text, truthy};
use crate::error::{Error, Result};
use crate::projects::{records, sources};
use crate::sharing::policy::{field, items, member, text_of};
use crate::sharing::projects::{Book, net};
use crate::sql::{count, json, one, param, text, texts};
use crate::store::Store;

pub use materialize::apply_pending;
pub use sync::{Synced, sync_sources};

fn js_space(c: char) -> bool {
    c != '\u{85}' && (c.is_whitespace() || c == '\u{feff}')
}

/// `value` without the properties of `names`.
fn without(value: &JsValue, names: &[&str]) -> JsValue {
    let mut data = Data::new(Some(value));
    for name in names {
        data.remove(name);
    }
    data.into_value()
}

/// `content`: a publication without who sent it and what it replaces.
fn content(publication: &JsValue) -> JsValue {
    without(publication, &["previous", "agent"])
}

fn version_content(publication: &JsValue) -> JsValue {
    without(
        publication,
        &["previous", "agent", "facts", "processing_key"],
    )
}

fn fact_key(fact: &JsValue) -> String {
    let words = text_of(fact, "text");
    let words: Vec<&str> = words.split(js_space).filter(|w| !w.is_empty()).collect();
    let mut evidence = items(fact, "evidence").to_vec();
    evidence.sort_by(|a, b| number(a).total_cmp(&number(b)));
    digest(&object([
        ("text", js(words.join(" "))),
        ("category", field(fact, "category").clone()),
        ("evidence", JsValue::Array(evidence)),
    ]))
}

fn number(value: &JsValue) -> f64 {
    match value {
        JsValue::Number(number) => *number,
        _ => f64::NAN,
    }
}

/// One fact per key, the last one given, sorted by key.
fn union<'a>(facts: impl Iterator<Item = &'a JsValue>) -> JsValue {
    let mut by_key: HashMap<String, JsValue> = HashMap::new();
    for fact in facts {
        by_key.insert(fact_key(fact), fact.clone());
    }
    let mut sorted: Vec<(String, JsValue)> = by_key.into_iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    JsValue::Array(sorted.into_iter().map(|(_, fact)| fact).collect())
}

/// What the change detector keeps of the local form of a source.
fn input_hash(publication: &JsValue) -> String {
    let mut value = Data::new(Some(&content(publication)));
    let mut facts = items(publication, "facts").to_vec();
    facts.sort_by_key(fact_key);
    value.put("facts".into(), JsValue::Array(facts));
    digest(value.value())
}

fn with(value: &JsValue, key: &str, replacement: JsValue) -> JsValue {
    let mut data = Data::new(Some(value));
    data.put(key.into(), replacement);
    data.into_value()
}

/// What is shown of a file that travels with a publication.
fn description(file: &JsValue) -> JsValue {
    let copied = |name: &'static str| (name, field(file, name).clone());
    object(["filename", "mime_type", "sha256", "size"].map(copied))
}

fn strings(values: impl IntoIterator<Item = String>) -> JsValue {
    JsValue::Array(values.into_iter().map(js).collect())
}

/// `JSON.stringify`, to be bound as the text of a column.
fn stored(value: JsValue) -> Param {
    Param::Json(value)
}

fn published(key: &str, event: &str, duplicate: bool) -> JsValue {
    object([
        ("duplicate", JsValue::Bool(duplicate)),
        ("key", js(key)),
        ("event_id", js(event)),
    ])
}

/// The publications of one key that nobody superseded, as rows `{id, payload}`.
struct Heads(Vec<(String, JsValue)>);

impl Heads {
    fn ids(&self) -> JsValue {
        strings(self.0.iter().map(|(id, _)| id.clone()))
    }
}

impl Book<'_, '_> {
    fn heads(&self, project: &str, key: &str) -> Result<Heads> {
        let heads = self.publication_heads(project, key)?;
        Ok(Heads(
            heads.into_iter().map(|h| (h.id, h.payload)).collect(),
        ))
    }

    /// The publication a local source of the project would be, `source(...)` of the reference.
    pub fn source(
        &self,
        directory: &Path,
        project: &str,
        entity: &str,
        key: Option<&str>,
        agent: Option<&AgentContext>,
    ) -> Result<JsValue> {
        let source = one(
            self.sql,
            "SELECT s.*,e.title,e.kind,e.data FROM sources s JOIN entities e ON e.id=s.entity_id
             JOIN links l ON l.from_id=e.id AND l.type='project' AND l.to_id=$2 \
             WHERE s.entity_id=$1",
            &[entity.into(), project.into()],
        )?;
        let version = source.as_ref().map(|row| text(row, "current_version_id"));
        let message = "Publicá una fuente vinculada a este proyecto";
        let (Some(source), Some(version)) = (source, version.filter(|v| !v.is_empty())) else {
            return Err(ContractError::new(404, message).into());
        };
        let fragments = self.sql.query(
            "SELECT f.*,p.title AS speaker FROM fragments f LEFT JOIN entities p ON \
             p.id=f.speaker_id
             WHERE f.version_id=$1 AND EXISTS(SELECT 1 FROM fragment_projects fp WHERE \
             fp.fragment_id=f.id AND fp.project_id=$2) ORDER BY f.ordinal",
            &[version.as_str().into(), project.into()],
        )?;
        let kind = text(&source, "kind");
        let message = "No hay fragmentos de este proyecto para publicar";
        check(!fragments.is_empty() || kind == "event", message, 422)?;
        let original = sources::original(self.sql, directory, &version)?;
        let all = one(
            self.sql,
            "SELECT count(*) AS n FROM fragments WHERE version_id=$1",
            &[version.as_str().into()],
        )?;
        // A binary cannot be redacted in part: publishing a subset never exports its file.
        let whole = fragments.len() as f64 == count(all.as_ref(), "n");
        let attachment = original
            .get("original")
            .filter(|_| whole)
            .filter(|file| text_of(file, "format") == "agenthub-file-v1")
            .cloned();
        let known = one(
            self.sql,
            "SELECT item_key FROM shared_items WHERE project_id=$1 AND entity_id=$2",
            &[project.into(), entity.into()],
        )?;
        let part = |row: &hub_store::Row| {
            let mut part = vec![("text".into(), js(text(row, "text")))];
            let speaker = text(row, "speaker");
            if !speaker.is_empty() {
                part.push(("speaker".into(), js(speaker)));
            }
            part
        };
        let url = source.text("url").filter(|url| !url.is_empty());
        let locator = match (&attachment, url) {
            (Some(file), _) => format!("file:{}", text_of(file, "sha256")),
            (None, Some(url)) => format!("url:{url}"),
            (None, None) => {
                let spoken = |row: &hub_store::Row| {
                    let speaker = row.text("speaker").map_or(JsValue::Null, js);
                    object([("text", js(text(row, "text"))), ("speaker", speaker)])
                };
                let fragments = JsValue::Array(fragments.iter().map(spoken).collect());
                let value = object([
                    ("kind", js(kind.as_str())),
                    ("title", js(text(&source, "title"))),
                    ("fragments", fragments),
                ]);
                format!("content:{}", digest(&value))
            }
        };
        let item = known
            .map(|row| text(&row, "item_key"))
            .or_else(|| key.map(str::to_owned))
            .unwrap_or_else(|| digest(&js(locator)));
        let heads = self.heads(project, &item)?;
        let index: HashMap<String, usize> = fragments
            .iter()
            .enumerate()
            .map(|(at, row)| (text(row, "id"), at))
            .collect();
        // From its fragments: starting at the facts walks those of the whole memory for each source.
        let facts = self.sql.query(
            "SELECT e.id,e.data FROM entities e WHERE +e.kind='fact' AND e.id IN (
               SELECT ev.entity_id FROM fragments f CROSS JOIN evidence ev ON ev.fragment_id=f.id
               WHERE f.version_id=$1)
             AND COALESCE(e.data->>'stale',0) NOT IN(1,'true')
             AND COALESCE(e.data->>'review_state','pending')<>'rejected'
             ORDER BY e.data->>'stale',e.rowid",
            &[version.as_str().into()],
        )?;
        let mut shared = Vec::new();
        for fact in &facts {
            let evidence = self.sql.query(
                "SELECT fragment_id FROM evidence WHERE entity_id=$1",
                &[text(fact, "id").into()],
            )?;
            let places: Option<Vec<JsValue>> = evidence
                .iter()
                .map(|row| index.get(&text(row, "fragment_id")))
                .map(|at| at.map(|at| JsValue::Number(*at as f64)))
                .collect();
            let Some(places) = places.filter(|places| !places.is_empty()) else {
                continue;
            };
            let data = Data::new(fact.json("data")?);
            let Some(said @ JsValue::String(_)) = data.get("text") else {
                continue;
            };
            let category = data.some("category").map(to_text);
            let mut value = vec![
                ("text".into(), said.clone()),
                (
                    "category".into(),
                    js(category.unwrap_or_else(|| "finding".into())),
                ),
                ("evidence".into(), JsValue::Array(places)),
            ];
            if let Some(model @ JsValue::String(_)) = data.get("model") {
                value.push(("model".into(), model.clone()));
            }
            shared.push(JsValue::Object(value));
        }
        let said = fragments.iter().map(|row| {
            let mut value = part(row);
            if let Some(offset) = row.number("offset_ms") {
                value.push(("offset_ms".into(), JsValue::Number(offset)));
            }
            JsValue::Object(value)
        });
        let data = Data::new(source.json("data")?);
        let or_null = |name: &str| data.some(name).cloned().unwrap_or(JsValue::Null);
        let publication = object([
            ("kind", js("publication")),
            ("key", js(item)),
            ("previous", heads.ids()),
            ("title", js(text(&source, "title"))),
            ("source_kind", js(kind)),
            ("fragments", JsValue::Array(said.collect())),
            ("url", source.text("url").map_or(JsValue::Null, js)),
            ("occurred_at", or_null("occurred_at")),
            ("attachment", attachment.unwrap_or(JsValue::Null)),
            ("facts", JsValue::Array(shared)),
            (
                "agent",
                agent.map_or(JsValue::Null, |a| js(a.agent_id.as_str())),
            ),
            ("processing_key", or_null("shared_processing_key")),
        ]);
        validate_payload(&publication).map_err(net)
    }

    /// Publishes a source, or a table or task, of the project. `previous` replaces the versions
    /// it supersedes.
    pub fn publish(
        &self,
        directory: &Path,
        project: &str,
        entity: &str,
        key: Option<&str>,
        agent: Option<&AgentContext>,
        previous: Option<JsValue>,
    ) -> Result<JsValue> {
        self.member(project, true)?;
        let found = one(
            self.sql,
            "SELECT kind FROM entities WHERE id=$1",
            &[entity.into()],
        )?;
        if found.is_none_or(|row| text(&row, "kind") == "collection") {
            return self.publish_object(project, entity, key, agent);
        }
        let mut payload = self.source(directory, project, entity, key, agent)?;
        if let Some(previous) = previous {
            payload = with(&payload, "previous", previous);
        }
        let item = text_of(&payload, "key");
        let heads = self.heads(project, &item)?;
        // Another extraction adds to the same evidence: what is missing here stays.
        let version = digest(&version_content(&payload));
        let others = heads
            .0
            .iter()
            .filter(|(_, other)| digest(&version_content(other)) == version)
            .flat_map(|(_, other)| items(other, "facts"));
        let facts = union(others.chain(items(&payload, "facts")));
        payload = with(&payload, "facts", facts);
        let fingerprint = digest(&content(&payload));
        self.sql.query(
            "INSERT INTO shared_items(project_id,item_key,entity_id,heads) VALUES($1,$2,$3,'[]') \
             ON CONFLICT(project_id,item_key) DO NOTHING",
            &[project.into(), item.as_str().into(), entity.into()],
        )?;
        let same = heads
            .0
            .iter()
            .find(|(_, other)| digest(&content(other)) == fingerprint);
        if let Some((matching, _)) = same {
            let who = self.identity()?;
            let observed = one(
                self.sql,
                "SELECT id FROM shared_events WHERE project_id=$1 AND document->>'author'=$2
                 AND (id=$3 OR (payload->>'kind'='observation' AND payload->>'publication'=$3)) \
                 LIMIT 1",
                &[
                    project.into(),
                    who.public().id.as_str().into(),
                    matching.as_str().into(),
                ],
            )?;
            if observed.is_none() {
                let observation = object([
                    ("kind", js("observation")),
                    ("publication", js(matching.as_str())),
                    (
                        "agent",
                        agent.map_or(JsValue::Null, |a| js(a.agent_id.as_str())),
                    ),
                ]);
                self.append(project, &observation)?;
            }
            return Ok(published(&item, matching, true));
        }
        let event = self.append(project, &payload)?;
        let id = text_of(&event, "id");
        // Publishing never rewrites the source of the person, its private fragments or facts.
        self.sql.query(
            "UPDATE shared_items SET published_hash=$3,heads=$4 WHERE project_id=$1 AND \
             item_key=$2",
            &[
                project.into(),
                item.as_str().into(),
                fingerprint.into(),
                stored(strings([id.clone()])),
            ],
        )?;
        self.applied(&id)?;
        Ok(published(&item, &id, false))
    }

    fn applied(&self, event: &str) -> Result<()> {
        self.sql.query(
            "UPDATE shared_events SET applied=1 WHERE id=$1",
            &[event.into()],
        )?;
        Ok(())
    }

    fn applied_key(&self, project: &str, kind: &str, key: &str) -> Result<()> {
        self.sql.query(
            "UPDATE shared_events SET applied=1 WHERE project_id=$1 AND payload->>'kind'=$2 AND \
             payload->>'key'=$3",
            &[project.into(), kind.into(), key.into()],
        )?;
        Ok(())
    }

    /// Chooses one of the competing versions of `key`; every past one is kept.
    pub fn resolve(
        &self,
        directory: &Path,
        project: &str,
        key: &str,
        chosen: &str,
        agent: Option<&AgentContext>,
    ) -> Result<(JsValue, bool)> {
        let objects = self.object_heads(project, key)?;
        let shared = !objects.0.is_empty();
        let heads = match shared {
            true => objects,
            false => self.heads(project, key)?,
        };
        let message = match shared {
            true => "Versión inexistente",
            false => "Elegí una de las versiones en conflicto",
        };
        let Some((_, payload)) = heads.0.iter().find(|(id, _)| id == chosen) else {
            return Err(ContractError::new(422, message).into());
        };
        let agent = agent.map_or(JsValue::Null, |a| js(a.agent_id.as_str()));
        let next = with(&with(payload, "previous", heads.ids()), "agent", agent);
        let event = self.append(project, &next)?;
        let imported = match shared {
            true => {
                self.materialize_object(project, key)?;
                false
            }
            false => self.materialize(directory, project, key)?,
        };
        let answer = object([("event_id", field(&event, "id").clone())]);
        Ok((answer, imported))
    }
}

/// Runs `work` over the shared projects in one write transaction.
pub(crate) async fn in_transaction<T: Send + 'static>(
    store: &Store,
    work: impl FnOnce(&Book<'_, '_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let context = &store.context;
    let (vault, now) = (context.vault.clone(), context.clock.now_ms());
    crate::sql::write(&context.db, move |sql| {
        work(&Book {
            sql,
            vault: &vault,
            now_ms: now,
        })
    })
    .await
}

/// Runs `work` over the shared projects in one write transaction, with the originals locked.
pub(crate) async fn with_originals<T: Send + 'static>(
    store: &Store,
    work: impl FnOnce(&Book<'_, '_>, &Path) -> Result<T> + Send + 'static,
) -> Result<T> {
    store
        .with_originals(move |store| {
            let context = &store.context;
            let (vault, now) = (context.vault.clone(), context.clock.now_ms());
            let directory = context.directory.clone();
            crate::sql::write_blocking(&context.db, move |sql| {
                let book = Book {
                    sql,
                    vault: &vault,
                    now_ms: now,
                };
                work(&book, &directory)
            })
        })
        .await
}
