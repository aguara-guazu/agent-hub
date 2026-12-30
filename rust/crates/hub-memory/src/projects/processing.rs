//! What a version of a source goes through after it is saved: the vectors of its fragments, who
//! spoke, its project, its facts and the rules of the collections.

use std::collections::HashSet;
use std::sync::LazyLock;

use hub_contracts::memory::FIELDS;
use hub_contracts::schema::{Schema, array, json, object, one_of, record, string as text_schema};
use hub_js::{JsValue, iso_string, stringify, utf16_len};
use hub_store::{Param, Row, Transaction, vector};
use regress::Regex;
use serde_json::Value;

use crate::ai::{AiConfig, Embeddings, Extractor, Infer, Usage};
use crate::context::{Clock, SystemClock};
use crate::data::{Data, hash, head, js, list, new_id, object as value, string, truthy};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::module::{JobFailure, JobRun};
use crate::projects::entities::{check_evidence, check_projects, distinct, require_entity};
use crate::projects::index::{NEEDS_TEXT_VECTOR, catalog_models};
use crate::projects::suggestions::extraction_hash;
use crate::projects::{identities, matching, records};
use crate::sql::{count, exists, json as row_json, jsons, one, text, texts, write};
use crate::store::Store;

const EMBEDDING_BATCH: usize = 8;
/// UTF-16 units and fragments that go in one request.
const BATCH_UNITS: usize = 18_000;
const BATCH_FRAGMENTS: usize = 40;

static FACTS: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("facts", array(FACT.clone()).max(50))]).strict());
static FACT: LazyLock<Schema> = LazyLock::new(|| {
    let categories = one_of(&["summary", "decision", "commitment", "finding", "risk"]);
    let ids = || array(text_schema().uuid());
    object(vec![
        ("category", categories),
        ("text", text_schema().min(1).max(3000)),
        ("evidence_ids", ids().min(1).max(30)),
        (
            "project_ids",
            ids().max(20).default(Value::Array(Vec::new())),
        ),
    ])
    .strict()
});
static RECORDS: LazyLock<Schema> = LazyLock::new(|| {
    let record = object(vec![
        ("values", record(json())),
        ("evidence_ids", array(text_schema().uuid()).min(1).max(30)),
    ]);
    object(vec![("records", array(record.strict()).max(100))]).strict()
});

/// The current version of a source.
#[derive(Clone, Debug)]
pub struct Source {
    pub id: String,
    pub entity: String,
    pub version: String,
    pub provider: String,
    pub account: String,
    pub external_id: String,
    pub title: String,
    pub kind: String,
    pub data: Data,
}

impl Source {
    pub fn load(sql: &Transaction<'_>, version: &str) -> Result<Option<Self>> {
        let row = one(
            sql,
            "SELECT s.*,e.title,e.kind,e.data FROM sources s JOIN entities e ON e.id=s.entity_id \
             WHERE s.current_version_id=$1 AND s.status='active'",
            &[version.into()],
        )?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(Self {
            id: text(&row, "id"),
            entity: text(&row, "entity_id"),
            version: version.to_owned(),
            provider: text(&row, "provider"),
            account: text(&row, "account"),
            external_id: text(&row, "external_id"),
            title: text(&row, "title"),
            kind: text(&row, "kind"),
            data: Data::new(row.json("data")?),
        }))
    }

    /// Whether it keeps its content in this computer, by itself.
    pub fn is_private(&self) -> bool {
        self.data.get("remote_processing") == Some(&JsValue::Bool(false))
    }

    pub fn occurred_at(&self) -> JsValue {
        let known = self.data.some("occurred_at").cloned();
        known.unwrap_or(JsValue::Null)
    }

    /// Fails once another version took its place.
    pub fn check_current(&self, sql: &Transaction<'_>, message: &str) -> Result<()> {
        let query = "SELECT current_version_id FROM sources WHERE id=$1";
        let row = one(sql, query, &[self.id.as_str().into()])?;
        let current = row.as_ref().and_then(|row| row.text("current_version_id"));
        let same = current == Some(self.version.as_str());
        Ok(hub_contracts::error::check(same, message, 409)?)
    }
}

/// The items of `key` that have the form of `item`, and how many do not: one that is wrong does
/// not cost the others.
pub(crate) fn lenient(answer: &Value, key: &str, item: &Schema) -> (Vec<Value>, usize) {
    let given = answer[key].as_array().map(Vec::as_slice);
    let given = given.unwrap_or_default();
    let items = given.iter().map(|entry| item.parse(Some(entry)));
    let items: Vec<Value> = items.filter_map(std::result::Result::ok).collect();
    let refused = given.len() - items.len();
    (items, refused)
}

pub(crate) fn strings(value: &Value) -> Vec<String> {
    let items = value.as_array().into_iter().flatten();
    items.filter_map(Value::as_str).map(str::to_owned).collect()
}

/// Models copy a short reference better than an id, and then use it in what the person reads:
/// `reason` with every reference of `pattern` that `name` knows by its name.
pub(crate) fn readable(
    reason: &str,
    pattern: &Option<Regex>,
    name: impl Fn(&str) -> Option<String>,
) -> String {
    let (mut said, mut last) = (String::new(), 0);
    for found in pattern.iter().flat_map(|pattern| pattern.find_iter(reason)) {
        let reference = &reason[found.range()];
        said += &reason[last..found.start()];
        said += &name(reference).unwrap_or_else(|| reference.to_owned());
        last = found.end();
    }
    said + &reason[last..]
}

fn ids(row: &Row, name: &str) -> Result<Vec<String>> {
    Ok(match row.json(name)? {
        Some(JsValue::Array(items)) => items.iter().filter_map(|id| string(Some(id))).collect(),
        _ => Vec::new(),
    })
}

pub(crate) fn now() -> JsValue {
    js(iso_string(SystemClock.now_ms()))
}

fn fragments(sql: &Transaction<'_>, version: &str) -> Result<Vec<Row>> {
    Ok(sql.query(
        "SELECT f.id,f.text,f.speaker_id,f.start_time,f.end_time,f.offset_ms,f.ordinal,f.metadata,\
         COALESCE((SELECT json_group_array(fp.project_id ORDER BY fp.project_id) FROM \
         fragment_projects fp WHERE fp.fragment_id=f.id),'[]') AS \"project_ids:json\",p.title AS \
         speaker_name,p.data->>'email' AS speaker_email FROM fragments f LEFT JOIN entities p ON \
         p.id=f.speaker_id WHERE version_id=$1 ORDER BY ordinal",
        &[version.into()],
    )?)
}

fn generation(sql: &Transaction<'_>, version: &str) -> Result<f64> {
    let query = "SELECT generation FROM version_index_generation WHERE version_id=$1";
    let row = one(sql, query, &[version.into()])?;
    Ok(row.map_or(0.0, |row| count(Some(&row), "generation")))
}

/// What the whole job works on.
struct Snapshot {
    source: Source,
    fragments: Vec<Row>,
    /// Of the text of the fragments, to notice that it changed.
    generation: f64,
    /// The fragments that already have a vector of the model.
    embedded: HashSet<String>,
    /// Neither the source nor one of its projects keeps it in this computer.
    open: bool,
}

fn snapshot(sql: &Transaction<'_>, version: &str, model: &str) -> Result<Option<Snapshot>> {
    let Some(source) = Source::load(sql, version)? else {
        return Ok(None);
    };
    let private = exists(
        sql,
        "SELECT id FROM entities WHERE kind='project' AND (data->>'remote_processing') IN \
         (0,'false') AND (id IN(SELECT to_id FROM links WHERE from_id=$1 AND type='project') OR \
         id IN(SELECT fp.project_id FROM fragment_projects fp JOIN fragments f ON \
         f.id=fp.fragment_id WHERE f.version_id=$2))",
        &[source.entity.as_str().into(), version.into()],
    )?;
    let embedded = sql.query(
        "SELECT emb.fragment_id AS id FROM embeddings emb JOIN fragments f ON \
         f.id=emb.fragment_id WHERE emb.model=$1 AND f.version_id=$2",
        &[model.into(), version.into()],
    )?;
    Ok(Some(Snapshot {
        fragments: fragments(sql, version)?,
        generation: generation(sql, version)?,
        embedded: texts(&embedded, "id").into_iter().collect(),
        open: !source.is_private() && !private,
        source,
    }))
}

/// Saves the vectors of `batch`, unless something changed while they were computed: then the
/// version that is current now is left to be indexed again.
fn save_vectors(
    sql: &Transaction<'_>,
    source: &Source,
    known: f64,
    batch: &[(String, String)],
    computed: &Embeddings,
    model: &str,
) -> Result<bool> {
    let query = "SELECT current_version_id,status FROM sources WHERE id=$1";
    let row = one(sql, query, &[source.id.as_str().into()])?;
    let current = row.as_ref().and_then(|row| row.text("current_version_id"));
    let active = row.as_ref().and_then(|row| row.text("status")) == Some("active");
    let mut valid = computed.model == model
        && current == Some(source.version.as_str())
        && active
        && generation(sql, &source.version)? == known;
    for (id, content) in batch {
        let same = "SELECT 1 FROM fragments WHERE id=$1 AND version_id=$2 AND text=$3";
        let version = source.version.as_str();
        let params = [id.as_str().into(), version.into(), content.as_str().into()];
        valid = valid && exists(sql, same, &params)?;
    }
    if valid {
        for ((id, _), values) in batch.iter().zip(&computed.vectors) {
            sql.query(
                "INSERT INTO embeddings(fragment_id,model,dimension,embedding) \
                 VALUES($1,$2,$3,$4) ON CONFLICT(fragment_id,model) DO UPDATE SET \
                 dimension=excluded.dimension,embedding=excluded.embedding,created_at=now()",
                &[
                    id.as_str().into(),
                    computed.model.as_str().into(),
                    (values.len() as f64).into(),
                    vector::stored(values).into(),
                ],
            )?;
        }
        catalog_models(sql, &[&computed.model])?;
    } else if let Some(current) = current {
        sql.query(
            "INSERT INTO version_index_dirty(version_id,model,generation,changed_at) \
             VALUES($1,$2,COALESCE((SELECT generation FROM version_index_generation WHERE \
             version_id=$1),0),now()) ON CONFLICT(version_id,model) DO UPDATE SET \
             generation=MAX(version_index_dirty.generation,excluded.generation),\
             changed_at=excluded.changed_at",
            &[current.into(), model.into()],
        )?;
    }
    Ok(valid)
}

fn has_media_vector(mark: Option<&JsValue>) -> bool {
    match mark {
        Some(JsValue::Bool(mark)) => *mark,
        Some(JsValue::Number(mark)) => *mark == 1.0,
        Some(JsValue::String(mark)) => ["1", "true"].map(Into::into).contains(mark),
        _ => false,
    }
}

/// The vectors of the fragments that lack them, or of all with `force`. Those of a recording or an
/// image come with their file.
async fn embed(work: &Work<'_>, snapshot: &Snapshot, force: bool) -> Result<usize, JobFailure> {
    let (store, run) = (work.store, work.run);
    let model = &work.config.embedding_model;
    let lacks = |row: &&Row| -> Result<bool> {
        let metadata = Data::new(row.json("metadata")?);
        let done = !force && snapshot.embedded.contains(&text(row, "id"));
        Ok(!has_media_vector(metadata.get("media_embedding")) && !done)
    };
    let mut pending = Vec::new();
    for row in &snapshot.fragments {
        if lacks(&row)? {
            pending.push((text(row, "id"), text(row, "text")));
        }
    }
    let known = snapshot.generation;
    let (mut embeddings, mut rejected) = (0, false);
    for batch in pending.chunks(EMBEDDING_BATCH) {
        run.check()?;
        run.progress(value([
            ("stage", js("embeddings")),
            ("embeddings", js(embeddings)),
            ("embedding_total", js(pending.len())),
        ]))
        .await?;
        let contents = batch.iter().map(|(_, text)| text.clone()).collect();
        let computed = work.infer.embed(work.config, contents, false, run.cancel());
        let computed = computed.await?;
        run.check()?;
        if computed.vectors.len() < batch.len() {
            return Err(JobFailure {
                diagnostic: Some("the engine returned fewer vectors than texts".into()),
                ..JobFailure::default()
            });
        }
        let (source, model, batch) = (snapshot.source.clone(), model.clone(), batch.to_vec());
        let size = batch.len();
        let save = move |sql: &Transaction<'_>| {
            save_vectors(sql, &source, known, &batch, &computed, &model)
        };
        match write(&store.context.db, save).await? {
            true => embeddings += size,
            false => rejected = true,
        }
        run.progress(value([
            ("stage", js("embeddings")),
            ("embeddings", js(embeddings)),
            ("total_fragments", js(snapshot.fragments.len())),
        ]))
        .await?;
    }
    if !rejected {
        let query = format!(
            "DELETE FROM version_index_dirty WHERE version_id=$1 AND model=$2 AND generation=$3 \
             AND NOT EXISTS(SELECT 1 FROM fragments f WHERE f.version_id=$1 AND \
             {NEEDS_TEXT_VECTOR} AND NOT EXISTS(SELECT 1 FROM embeddings emb WHERE \
             emb.fragment_id=f.id AND emb.model=$2))"
        );
        let version = snapshot.source.version.as_str();
        let params = vec![version.into(), model.as_str().into(), known.into()];
        let done = store.context.db.query(query, params).await;
        done.map_err(crate::Error::from)?;
    }
    Ok(embeddings)
}

/// The rows in parts that fit in a request.
fn batches(rows: &[Row]) -> Vec<&[Row]> {
    let mut parts = Vec::new();
    let (mut start, mut units) = (0, 0);
    for (at, row) in rows.iter().enumerate() {
        let size = utf16_len(row.text("text").unwrap_or_default());
        let full = units + size > BATCH_UNITS || at - start >= BATCH_FRAGMENTS;
        if full && at > start {
            parts.push(&rows[start..at]);
            (start, units) = (at, 0);
        }
        units += size;
    }
    if start < rows.len() {
        parts.push(&rows[start..]);
    }
    parts
}

/// What one job works with.
#[derive(Clone, Copy)]
pub(crate) struct Work<'a> {
    pub store: &'a Store,
    pub infer: &'a dyn Infer,
    /// The settings when it started.
    pub config: &'a AiConfig,
    pub run: &'a dyn JobRun,
}

impl<'a> Work<'a> {
    pub fn extractor(&self) -> Extractor<'a> {
        Extractor {
            infer: self.infer,
            config: self.config,
            cancel: self.run.cancel(),
            run: Some(self.run),
        }
    }
}

/// The tokens so far, from every step.
#[derive(Clone, Copy, Default)]
struct Tokens {
    input: f64,
    output: f64,
}

impl Tokens {
    fn add(&mut self, usage: &Usage) {
        self.input += usage.input_tokens;
        self.output += usage.output_tokens;
    }

    fn told(self, into: &mut Data) {
        into.set("input_tokens", self.input);
        into.set("output_tokens", self.output);
    }
}

/// What a job did so far.
#[derive(Default)]
struct Totals {
    embeddings: usize,
    extracted: usize,
    /// Answers of the model without the form or the evidence they need.
    refused: usize,
    tokens: Tokens,
}

/// Where the facts of a version go.
#[derive(Clone)]
struct Facts {
    source: Source,
    /// Of the model over these fragments and their projects.
    key: String,
    /// Of this run, whose attempts go on from its last batch.
    progress_key: String,
}

impl Facts {
    /// Whether the fact cites only what the model was given in `batch`.
    fn save_one(
        &self,
        sql: &Transaction<'_>,
        fact: &Value,
        batch: &[String],
        model: &str,
    ) -> Result<Saved> {
        let source = &self.source;
        let mut evidence = strings(&fact["evidence_ids"]);
        if !evidence.iter().all(|id| batch.contains(id)) {
            return Ok(Saved::Refused);
        }
        let projects = strings(&fact["project_ids"]);
        check_evidence(sql, &evidence)?;
        check_projects(sql, &projects, false)?;
        let cited = evidence.clone();
        evidence.sort();
        let said = fact["text"].as_str().unwrap_or_default();
        let key = hash(&value([
            ("versionId", js(source.version.as_str())),
            ("processingKey", js(self.key.as_str())),
            ("category", JsValue::from(&fact["category"])),
            ("evidence", js(evidence)),
            ("text", js(said)),
        ]));
        let query = "SELECT id FROM entities WHERE kind='fact' AND data->>'dedupe_key'=$1";
        if exists(sql, query, &[key.as_str().into()])? {
            return Ok(Saved::Known);
        }
        let id = new_id();
        let data = value([
            ("text", js(said)),
            ("category", JsValue::from(&fact["category"])),
            ("review_state", js("pending")),
            ("dedupe_key", js(key)),
            ("source_version", js(source.version.as_str())),
            ("model", js(model)),
            ("prompt_version", js("v1")),
            ("occurred_at", source.occurred_at()),
            ("stale", js(false)),
        ]);
        let title = head(said, 180).to_string_lossy();
        add_fact(sql, &id, title, data, &cited)?;
        link_plain(sql, &id, &source.entity, "derived_from")?;
        // It is of the projects of its evidence. Those the model adds are only a proposal, and
        // never move a fragment.
        sql.query(
            "INSERT INTO links(id,from_id,to_id,type,data) SELECT \
             gen_random_uuid(),$1,fp.project_id,'project',json_object('inherited_from',$2) FROM \
             (SELECT DISTINCT project_id FROM fragment_projects WHERE fragment_id IN (SELECT value \
             FROM json_each($3))) fp WHERE true ON CONFLICT(from_id,to_id,type) DO NOTHING",
            &[
                id.as_str().into(),
                source.entity.as_str().into(),
                list(&cited),
            ],
        )?;
        for project in distinct(&projects) {
            sql.query(
                "INSERT INTO links(id,from_id,to_id,type,data) \
                 VALUES($1,$2,$3,'project','{\"proposed\":true}') ON CONFLICT(from_id,to_id,type) \
                 DO NOTHING",
                &[new_id().into(), id.as_str().into(), project.as_str().into()],
            )?;
        }
        Ok(Saved::New)
    }

    /// Returns how many are new and how many were refused, and marks the batch as done.
    fn save(
        &self,
        sql: &Transaction<'_>,
        facts: &[Value],
        batch: &[String],
        batch_key: &str,
        model: &str,
    ) -> Result<(usize, usize)> {
        let (mut new, mut refused) = (0, 0);
        for fact in facts {
            match self.save_one(sql, fact, batch, model)? {
                Saved::New => new += 1,
                Saved::Refused => refused += 1,
                Saved::Known => {}
            }
        }
        sql.query(
            "UPDATE versions SET metadata=json_set(metadata,'$.extraction_progress',\
             json_object('key',$2,'batches',json_insert(COALESCE(CASE WHEN \
             metadata->'extraction_progress'->>'key'=$2 THEN \
             metadata->'extraction_progress'->'batches' END,'[]'),'$[#]',$3))) WHERE id=$1",
            &[
                self.source.version.as_str().into(),
                self.progress_key.as_str().into(),
                batch_key.into(),
            ],
        )?;
        Ok((new, refused))
    }
}

enum Saved {
    New,
    /// The same model already said it of the same fragments.
    Known,
    Refused,
}

/// Takes the facts of a version, unless the same model already did it over the same fragments and
/// projects. Tells whether there was something to do.
async fn take_facts(
    work: &Work<'_>,
    snapshot: &Snapshot,
    forced: Option<&str>,
    totals: &mut Totals,
) -> Result<bool, JobFailure> {
    let (store, config, run) = (work.store, work.config, work.run);
    let (source, rows) = (&snapshot.source, &snapshot.fragments);
    let key = format!(
        "{}:{}:v1:{}",
        config.extraction,
        config.extraction_model,
        extraction_hash(rows)?
    );
    let progress_key = match forced {
        Some(job) => format!("{key}:{job}"),
        None => key.clone(),
    };
    let (version, remote) = (source.version.clone(), config.extracts_remotely());
    let known = store.read(move |sql| {
        let projects = sql.query(
            "SELECT id,title FROM entities WHERE kind='project' AND data->>'merged_into' IS NULL \
             AND ($1=0 OR COALESCE(data->>'remote_processing','true') NOT IN (0,'false')) ORDER BY \
             title LIMIT 500",
            &[Param::Bool(remote)],
        )?;
        let (done, progress) = last_extraction(sql, &version)?;
        Ok((jsons(&projects)?, done, progress))
    });
    let (projects, done, progress) = known.await?;
    if forced.is_none() && done.as_ref() == Some(&key) {
        return Ok(false);
    }
    let same_run = progress.string("key").as_ref() == Some(&progress_key);
    let resumed: HashSet<String> = match same_run {
        true => progress.strings("batches").into_iter().collect(),
        false => HashSet::new(),
    };
    let facts = Facts {
        source: source.clone(),
        key,
        progress_key,
    };
    let planned = batches(rows);
    let mut processed = 0;
    let mut told = Data::new(Some(&value([
        ("stage", js("extraction")),
        ("total_batches", js(planned.len())),
        ("batch", js(0)),
        ("processed_fragments", js(0)),
        ("resumed_batches", js(resumed.len())),
        ("extracted", js(totals.extracted)),
    ])));
    totals.tokens.told(&mut told);
    run.progress(told.into_value()).await?;
    for (at, batch) in planned.into_iter().enumerate() {
        run.check()?;
        let ids = texts(batch, "id");
        let batch_key = hash(&js(ids.clone()));
        if resumed.contains(&batch_key) {
            processed += batch.len();
            continue;
        }
        run.progress(value([
            ("stage", js("extraction")),
            ("current_batch", js(at + 1)),
            ("request_started_at", now()),
        ]))
        .await?;
        let shown = |row: &Row| -> Result<JsValue> {
            let mut fragment = Data::new(Some(&row_json(row)?));
            fragment.remove("ordinal");
            Ok(fragment.into_value())
        };
        let content = value([
            ("title", js(source.title.as_str())),
            ("projects", projects.clone()),
            (
                "fragments",
                JsValue::Array(batch.iter().map(shown).collect::<Result<_>>()?),
            ),
        ]);
        let instructions = "Extract facts and brief summaries. Link projects only on identifying \
                            evidence. Proposals are reviewable. Exact evidence IDs; schema \
                            categories only.";
        let given = work.extractor().ask(instructions, content, &FACTS).await?;
        run.check()?;
        let (given_facts, malformed) = lenient(&given.answer, "facts", &FACT);
        totals.tokens.add(&given.usage);
        let (facts, model) = (facts.clone(), given.usage.model.clone());
        let save =
            move |sql: &Transaction<'_>| facts.save(sql, &given_facts, &ids, &batch_key, &model);
        let (new, refused) = write(&store.context.db, save).await?;
        totals.extracted += new;
        totals.refused += malformed + refused;
        processed += batch.len();
        let mut told = Data::new(Some(&value([
            ("stage", js("extraction")),
            ("batch", js(at + 1)),
            ("processed_fragments", js(processed)),
            ("extracted", js(totals.extracted)),
            ("extraction_rejected", js(totals.refused)),
            ("embeddings", js(totals.embeddings)),
        ])));
        totals.tokens.told(&mut told);
        told.set("model", given.usage.model);
        run.progress(told.into_value()).await?;
    }
    let query = "UPDATE versions SET metadata=json_set(json_remove(metadata,\
                 '$.extraction_progress'),'$.extraction_key',$2) WHERE id=$1";
    let params = vec![source.version.as_str().into(), facts.key.as_str().into()];
    let done = store.context.db.query(query, params).await;
    done.map_err(crate::Error::from)?;
    Ok(true)
}

pub(crate) fn add_fact(
    sql: &Transaction<'_>,
    id: &str,
    title: String,
    data: JsValue,
    evidence: &[String],
) -> Result<()> {
    let query = "INSERT INTO entities(id,kind,title,data) VALUES($1,'fact',$2,$3)";
    sql.query(query, &[id.into(), title.into(), Param::Json(data)])?;
    for fragment in distinct(evidence) {
        let query = "INSERT INTO evidence VALUES($1,$2)";
        sql.query(query, &[id.into(), fragment.as_str().into()])?;
    }
    Ok(())
}

pub(crate) fn link_plain(sql: &Transaction<'_>, from: &str, to: &str, kind: &str) -> Result<()> {
    let query = "INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,$4)";
    sql.query(
        query,
        &[new_id().into(), from.into(), to.into(), kind.into()],
    )?;
    Ok(())
}

/// The key of the last extraction, and what was done of one that did not end.
fn last_extraction(sql: &Transaction<'_>, version: &str) -> Result<(Option<String>, Data)> {
    let row = one(
        sql,
        "SELECT metadata->>'extraction_key' AS key,metadata->'extraction_progress' AS \
         \"progress:json\" FROM versions WHERE id=$1",
        &[version.into()],
    )?;
    let Some(row) = row else {
        return Ok((None, Data::default()));
    };
    let progress = Data::new(row.json("progress")?);
    Ok((row.text("key").map(str::to_owned), progress))
}

/// Fills a collection with what a rule of the person asks for.
async fn follow(
    work: &Work<'_>,
    rule: &Row,
    source: &Source,
    rows: &[Row],
) -> Result<(), JobFailure> {
    let (store, run) = (work.store, work.run);
    let id = text(rule, "id");
    let collection = text(rule, "collection_id");
    let revision = count(Some(rule), "revision");
    let of_rule = [
        Param::from(id.as_str()),
        revision.into(),
        source.version.as_str().into(),
    ];
    let done = of_rule.to_vec();
    let owner = collection.clone();
    let fields = store
        .read(move |sql| {
            let query = "SELECT 1 FROM rule_runs WHERE rule_id=$1 AND revision=$2 AND \
                         version_id=$3";
            if exists(sql, query, &done)? {
                return Ok(None);
            }
            let collection = require_entity(sql, &owner, Some("collection"))?;
            let fields = collection.data.get("fields").map(JsValue::to_serde);
            Ok(Some(FIELDS.parse(fields.as_ref())?))
        })
        .await?;
    let Some(fields) = fields else {
        return Ok(());
    };
    let person = rule.text("person_id").filter(|id| !id.is_empty());
    let projects = ids(rule, "project_ids")?;
    let mut selected = Vec::new();
    for row in rows {
        let own = ids(row, "project_ids")?;
        let said = person.is_none_or(|person| row.text("speaker_id") == Some(person));
        if said && (projects.is_empty() || own.iter().any(|id| projects.contains(id))) {
            selected.push(row.clone());
        }
    }
    let instructions = format!(
        "Fill collection records. Fields: {}. User rule: {}",
        stringify(&JsValue::from(&fields)),
        text(rule, "instructions")
    );
    for batch in batches(&selected) {
        run.check()?;
        let own = vec![Param::from(id.as_str())];
        let query = "SELECT enabled,revision FROM rules WHERE id=$1";
        let current = store.context.db.query(query, own).await;
        let current = current.map_err(crate::Error::from)?;
        let same = |rule: &Row| {
            crate::sql::flag(rule, "enabled") && count(Some(rule), "revision") == revision
        };
        if !current.first().is_some_and(same) {
            return Ok(());
        }
        let content = value([("fragments", jsons(batch)?)]);
        let given = work
            .extractor()
            .ask(&instructions, content, &RECORDS)
            .await?;
        run.check()?;
        let given = RECORDS
            .parse(Some(&given.answer))
            .map_err(crate::Error::from)?;
        let allowed = texts(batch, "id");
        for record in given["records"].as_array().into_iter().flatten() {
            let mut evidence = strings(&record["evidence_ids"]);
            let holds = evidence.iter().all(|id| allowed.contains(id));
            let message = "La regla devolvió evidencia ajena al alcance";
            hub_contracts::error::check(holds, message, 422)?;
            evidence.sort();
            let key = hash(&value([
                ("rule", js(id.as_str())),
                ("evidence", js(evidence)),
                ("values", JsValue::from(&record["values"])),
            ]));
            let mut raw = record.clone();
            raw["idempotency_key"] = key.into();
            let (collection, origin) = (collection.clone(), format!("rule:{id}"));
            let add =
                move |sql: &Transaction<'_>| records::add(sql, &collection, Some(&raw), &origin);
            write(&store.context.db, add).await?;
        }
    }
    let query = "INSERT INTO rule_runs(rule_id,revision,version_id) VALUES($1,$2,$3) ON CONFLICT \
                 DO NOTHING";
    let done = store.context.db.query(query, of_rule.to_vec()).await;
    done.map_err(crate::Error::from)?;
    Ok(())
}

/// What a job `process` was asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    /// Again, although the same model already did it.
    pub force: bool,
    pub identity_only: bool,
    /// Only the project of a source that has none.
    pub projects_only: bool,
}

impl Asked {
    pub fn of(payload: &JsValue) -> Self {
        let asked = |key: &str| truthy(payload.get(key));
        Self {
            force: asked("force"),
            identity_only: asked("identity_only"),
            projects_only: asked("projects_only"),
        }
    }
}

/// Runs the version `version` through every step. Tells whether its facts were taken.
pub(crate) async fn process(
    work: Work<'_>,
    version: &str,
    asked: Asked,
    job: &str,
) -> Result<bool, JobFailure> {
    let Work {
        store, config, run, ..
    } = work;
    let (own, model) = (version.to_owned(), config.embedding_model.clone());
    let read = store.read(move |sql| snapshot(sql, &own, &model)).await?;
    let Some(mut snapshot) = read else {
        let skipped = value([("skipped", js("historical_version"))]);
        run.progress(skipped).await?;
        return Ok(false);
    };
    run.progress(value([
        ("entity_id", js(snapshot.source.entity.as_str())),
        ("source_title", js(snapshot.source.title.as_str())),
        ("version_id", js(version)),
        ("provider", js(config.extraction.as_str())),
        ("model", js(config.extraction_model.as_str())),
        ("total_fragments", js(snapshot.fragments.len())),
        ("stage", js("preparing")),
    ]))
    .await?;
    let remote = config.extracts_remotely();
    let chosen = !config.extraction_model.is_empty() && config.extraction != "disabled";
    let allowed = !remote || (config.remote_processing_enabled && snapshot.open);
    let (extracts, state) = match (chosen, allowed) {
        (false, _) => (false, "not_configured"),
        (_, false) => (false, "disabled_for_source"),
        _ => (true, "processed"),
    };
    if asked.projects_only {
        let mut done = Data::default();
        done.set("stage", "complete");
        if extracts {
            let matched = matching::infer(work, &snapshot.source, &snapshot.fragments).await?;
            done.assign(&matched.told());
        } else {
            done.set("project_inference", state);
        }
        done.set("extraction", state);
        run.progress(done.into_value()).await?;
        return Ok(extracts);
    }

    let mut totals = Totals::default();
    if config.embeddings_enabled && !asked.identity_only {
        totals.embeddings = embed(&work, &snapshot, asked.force).await?;
    }
    // Who spoke may be somebody known by another profile.
    let mut duplicates = false;
    if extracts {
        let named = identities::infer(work, &snapshot.source).await?;
        totals.tokens.add(&named.usage);
        totals.extracted += named.suggested;
        duplicates = named.suggested > 0 || named.applied > 0;
        let mut told = Data::new(Some(&named.told()));
        told.set("extracted", totals.extracted);
        totals.tokens.told(&mut told);
        run.progress(told.into_value()).await?;
    }
    if asked.identity_only {
        if duplicates {
            queue_duplicates(store).await?;
        }
        let mut done = Data::default();
        done.set("stage", "complete");
        totals.tokens.told(&mut done);
        done.set("extracted", totals.extracted);
        let state = match extracts {
            true => "identities_processed",
            false => state,
        };
        done.set("extraction", state);
        run.progress(done.into_value()).await?;
        return Ok(false);
    }
    if extracts {
        // Before the facts, which are of the project of their fragments.
        let assigned = match_project(&work, &snapshot, &mut totals).await?;
        if assigned {
            let version = version.to_owned();
            snapshot.fragments = store.read(move |sql| fragments(sql, &version)).await?;
        }
        let forced = asked.force.then_some(job);
        duplicates |= take_facts(&work, &snapshot, forced, &mut totals).await?;
        let rules = store.read(|sql| {
            let query = "SELECT * FROM rules WHERE enabled=1 ORDER BY created_at";
            Ok(sql.query(query, &[])?)
        });
        for rule in &rules.await? {
            follow(&work, rule, &snapshot.source, &snapshot.fragments).await?;
        }
    }
    if duplicates {
        queue_duplicates(store).await?;
    }
    let mut done = Data::default();
    done.set("stage", "complete");
    done.set("embeddings", totals.embeddings);
    done.set("extracted", totals.extracted);
    done.set("extraction_rejected", totals.refused);
    totals.tokens.told(&mut done);
    done.set("extraction", state);
    run.progress(done.into_value()).await?;
    Ok(extracts)
}

/// One pass looks at every version processed since the last one.
async fn queue_duplicates(store: &Store) -> Result<()> {
    let work =
        |sql: &Transaction<'_>| enqueue(sql, "dedupe_people", value([]), "dedupe:people").map(drop);
    store.change(work).await
}

/// Tells whether the source got a project. A model that cannot say it does not cost the source its
/// facts: the next run asks again.
async fn match_project(
    work: &Work<'_>,
    snapshot: &Snapshot,
    totals: &mut Totals,
) -> Result<bool, JobFailure> {
    let matched = matching::infer(*work, &snapshot.source, &snapshot.fragments).await;
    let (told, assigned) = match matched {
        Ok(matched) => {
            totals.tokens.add(&matched.usage);
            (matched.told(), matched.assigned())
        }
        Err(failure) => {
            let stopped = work.run.cancel().is_cancelled();
            let Some(error) = failure.error.as_ref().filter(|_| !stopped) else {
                return Err(failure);
            };
            let told = value([
                ("project_inference", js("failed")),
                ("project_error", js(error.message.as_str())),
                ("project_input_tokens", js(0)),
                ("project_output_tokens", js(0)),
            ]);
            (told, false)
        }
    };
    let mut told = Data::new(Some(&told));
    totals.tokens.told(&mut told);
    work.run.progress(told.into_value()).await?;
    Ok(assigned)
}
