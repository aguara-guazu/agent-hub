//! The vectors of the entities, kept in step with what is written. Triggers of the database leave
//! a hint for each write; only the first time a model is used is the whole memory read.

use hub_js::{JsValue, parse_date};
use hub_store::{Param, Row, Transaction, vector};

use crate::ai::{AiConfig, Infer, NATIVE_EMBEDDING_MODEL};
use crate::data::{js, list, object};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::module::{JobFailure, JobRun};
use crate::sql::{count, exists, flag, one, text, texts, write};
use crate::store::Store;

const ELIGIBLE: &str =
    "e.data->>'memory_state' IS NOT 'archived' AND e.data->>'merged_into' IS NULL";
/// The fragments of a recording or an image get their vector with their file.
pub(super) const NEEDS_TEXT_VECTOR: &str =
    "COALESCE(f.metadata->>'media_embedding','false') NOT IN ('true','1',1)";
const RECENTLY: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now','-5 minutes')";
const RETRY_MS: i64 = 300_000;
const RECONCILE_BATCH: usize = 250;
const EMBEDDING_BATCH: usize = 8;

/// The models in use, to which a hint for every model is copied.
pub fn catalog_models(sql: &Transaction<'_>, models: &[&str]) -> Result<()> {
    let models: Vec<&str> = models.iter().copied().filter(|m| !m.is_empty()).collect();
    if !models.is_empty() {
        sql.query(
            "INSERT INTO index_models(model) SELECT value FROM json_each($1) WHERE true ON \
             CONFLICT(model) DO NOTHING",
            &[list(models)],
        )?;
    }
    Ok(())
}

/// Copies to each model the hints left for all of them.
fn materialize(sql: &Transaction<'_>, model: &str) -> Result<()> {
    catalog_models(sql, &[model])?;
    for (table, key) in [
        ("entity_index_dirty", "entity_id"),
        ("version_index_dirty", "version_id"),
    ] {
        sql.query(
            &format!(
                "INSERT INTO {table}({key},model,generation,changed_at) SELECT \
                 d.{key},m.model,d.generation,d.changed_at FROM {table} d JOIN (SELECT $1 AS \
                 model UNION ALL SELECT model FROM index_models WHERE model<>$1) m WHERE \
                 d.model='*' ON CONFLICT({key},model) DO UPDATE SET \
                 generation=MAX({table}.generation,excluded.generation),\
                 changed_at=excluded.changed_at"
            ),
            &[model.into()],
        )?;
        sql.query(&format!("DELETE FROM {table} WHERE model='*'"), &[])?;
    }
    Ok(())
}

fn reconciled(sql: &Transaction<'_>, table: &str, model: &str) -> Result<bool> {
    let query = format!("SELECT 1 FROM {table} WHERE model=$1 LIMIT 1");
    exists(sql, &query, &[model.into()])
}

/// Hints for the versions older than the triggers, once for each model.
async fn reconcile_versions(store: &Store, model: &str) -> Result<()> {
    let db = &store.context.db;
    let mut cursor = String::new();
    loop {
        let (model, after) = (model.to_owned(), cursor);
        let versions = write(db, move |sql| {
            let query = format!(
                "SELECT DISTINCT s.current_version_id AS id FROM sources s WHERE \
                 s.current_version_id>$2 AND s.status='active' AND s.current_version_id IS NOT \
                 NULL AND EXISTS(SELECT 1 FROM fragments f WHERE f.version_id=s.current_version_id \
                 AND {NEEDS_TEXT_VECTOR} AND NOT EXISTS(SELECT 1 FROM embeddings emb WHERE \
                 emb.fragment_id=f.id AND emb.model=$1)) ORDER BY s.current_version_id LIMIT \
                 {RECONCILE_BATCH}"
            );
            let rows = sql.query(&query, &[model.as_str().into(), after.into()])?;
            let versions = texts(&rows, "id");
            if !versions.is_empty() {
                sql.query(
                    "INSERT INTO version_index_dirty(version_id,model,generation,changed_at) \
                     SELECT value,$1,COALESCE((SELECT generation FROM version_index_generation \
                     WHERE version_id=value),0),now() FROM json_each($2) WHERE true ON \
                     CONFLICT(version_id,model) DO UPDATE SET \
                     generation=MAX(version_index_dirty.generation,excluded.generation),\
                     changed_at=excluded.changed_at",
                    &[model.into(), list(&versions)],
                )?;
            }
            Ok(versions)
        })
        .await?;
        db.shrink_memory();
        match versions.last() {
            Some(last) if versions.len() == RECONCILE_BATCH => cursor = last.clone(),
            _ => return Ok(()),
        }
    }
}

struct Due {
    entities: bool,
    sources: Vec<String>,
    retry_at: Option<i64>,
}

/// What lacks vectors and has no job yet. After a failure it waits five minutes.
fn due(sql: &Transaction<'_>, model: &str) -> Result<Due> {
    let recent = one(
        sql,
        &format!(
            "SELECT state,updated_at FROM jobs WHERE dedupe_key=$1 AND (state IN \
             ('queued','running','waiting') OR (state IN ('failed','cancelled') AND \
             updated_at>{RECENTLY})) LIMIT 1"
        ),
        &[key(model).into()],
    )?;
    let ended = |row: &Row| ["failed", "cancelled"].contains(&text(row, "state").as_str());
    let retry = |at: &str| Some(parse_date(at)? + RETRY_MS);
    let mut retry_at = recent
        .as_ref()
        .filter(|row| ended(row))
        .and_then(|row| retry(row.text("updated_at")?));
    let pending = "SELECT 1 FROM entity_index_dirty WHERE model=$1 LIMIT 1";
    let entities = recent.is_none()
        && (!reconciled(sql, "entity_index_reconcile", model)?
            || exists(sql, pending, &[model.into()])?);
    let sources = sql.query(
        &format!(
            "SELECT q.version_id AS id FROM version_index_dirty q JOIN sources s ON \
             s.current_version_id=q.version_id AND s.status='active' WHERE q.model=$1 AND \
             EXISTS(SELECT 1 FROM fragments f WHERE f.version_id=q.version_id AND \
             {NEEDS_TEXT_VECTOR} AND NOT EXISTS(SELECT 1 FROM embeddings emb WHERE \
             emb.fragment_id=f.id AND emb.model=$1)) AND NOT EXISTS(SELECT 1 FROM jobs j WHERE \
             j.payload->>'version_id'=q.version_id AND (j.state IN ('queued','running','waiting') \
             OR (j.state IN ('failed','cancelled') AND j.updated_at>{RECENTLY}))) ORDER BY \
             q.changed_at LIMIT 8"
        ),
        &[model.into()],
    )?;
    let failed = one(
        sql,
        &format!(
            "SELECT MIN(j.updated_at) AS at FROM jobs j JOIN version_index_dirty q ON \
             q.version_id=j.payload->>'version_id' WHERE q.model=$1 AND j.kind='process' AND \
             j.state IN ('failed','cancelled') AND j.updated_at>{RECENTLY}"
        ),
        &[model.into()],
    )?;
    if let Some(at) = failed.as_ref().and_then(|row| retry(row.text("at")?)) {
        retry_at = Some(retry_at.map_or(at, |retry| retry.min(at)));
    }
    Ok(Due {
        entities,
        sources: texts(&sources, "id"),
        retry_at,
    })
}

pub fn key(model: &str) -> String {
    format!("entity-index:{model}")
}

/// Queues what is due. Returns when to look again at what failed.
pub async fn schedule(store: &Store) -> Result<Option<i64>> {
    let config = store.read(AiConfig::load).await?;
    if !config.embeddings_enabled {
        return Ok(None);
    }
    let (db, model) = (&store.context.db, config.embedding_model);
    let own = model.clone();
    let (settled, versions) = store
        .read(move |sql| {
            let known = "SELECT 1 FROM index_models WHERE model=$1";
            let known = exists(sql, known, &[own.as_str().into()])?;
            let hints = "SELECT 1 FROM entity_index_dirty WHERE model='*' UNION ALL SELECT 1 \
                         FROM version_index_dirty WHERE model='*' LIMIT 1";
            let settled = known && !exists(sql, hints, &[])?;
            Ok((settled, reconciled(sql, "version_index_reconcile", &own)?))
        })
        .await?;
    if !settled {
        let model = model.clone();
        write(db, move |sql| materialize(sql, &model)).await?;
    }
    if !versions {
        reconcile_versions(store, &model).await?;
        let query = "INSERT INTO version_index_reconcile(model) VALUES($1) ON CONFLICT(model) DO \
                     NOTHING";
        db.query(query, vec![model.as_str().into()]).await?;
    }
    let own = model.clone();
    let due = store.read(move |sql| due(sql, &own)).await?;
    let retry_at = due.retry_at;
    if due.entities || !due.sources.is_empty() {
        write(db, move |sql| {
            if due.entities {
                enqueue(sql, "index_entities", object([]), &key(&model))?;
            }
            for version in &due.sources {
                let payload = object([
                    ("version_id", js(version.as_str())),
                    ("index_only", JsValue::Bool(true)),
                ]);
                enqueue(sql, "process", payload, &format!("process:{version}"))?;
            }
            Ok(())
        })
        .await?;
    }
    Ok(retry_at)
}

struct Pending {
    entity: String,
    text: String,
    hash: String,
    generation: f64,
}

const FIELDS: &str = "e.id,substr(memory_entity_text(e.title,e.data),1,6000) AS text,\
                      md5(memory_entity_text(e.title,e.data)) AS hash";
const GENERATION: &str =
    "COALESCE((SELECT generation FROM entity_index_generation WHERE entity_id=e.id),0)";

/// The entities without a vector of `model`, up to a batch: what a person asks for in the meantime
/// advances between one batch and the next. The flag says whether it was the first reading.
fn pending(sql: &Transaction<'_>, model: &str) -> Result<(Vec<Pending>, bool)> {
    let first = !reconciled(sql, "entity_index_reconcile", model)?;
    let query = match first {
        true => format!(
            "SELECT {FIELDS},{GENERATION} AS dirty_generation FROM entities e WHERE {ELIGIBLE} \
             AND NOT EXISTS(SELECT 1 FROM entity_embeddings emb WHERE emb.entity_id=e.id AND \
             emb.model=$1 AND emb.content_hash=md5(memory_entity_text(e.title,e.data))) ORDER BY \
             e.updated_at,e.id LIMIT 64"
        ),
        false => format!(
            "SELECT {FIELDS},q.generation AS dirty_generation FROM entity_index_dirty q JOIN \
             entities e ON e.id=q.entity_id WHERE q.model=$1 AND {ELIGIBLE} ORDER BY \
             q.changed_at,e.id LIMIT 64"
        ),
    };
    let rows = sql.query(&query, &[model.into()])?;
    let row = |row: &Row| Pending {
        entity: text(row, "id"),
        text: text(row, "text"),
        hash: text(row, "hash"),
        generation: count(Some(row), "dirty_generation"),
    };
    Ok((rows.iter().map(row).collect(), first))
}

fn mark(sql: &Transaction<'_>, entity: &str, model: &str, generation: Param) -> Result<()> {
    sql.query(
        "INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at) \
         VALUES($1,$2,$3,now()) ON CONFLICT(entity_id,model) DO UPDATE SET \
         generation=MAX(entity_index_dirty.generation,excluded.generation),\
         changed_at=excluded.changed_at",
        &[entity.into(), model.into(), generation],
    )?;
    Ok(())
}

/// Saves the vector of `row`, unless the entity changed while it was computed.
fn save(
    sql: &Transaction<'_>,
    row: &Pending,
    values: &[f64],
    computed: &str,
    wanted: &str,
) -> Result<bool> {
    let current = one(
        sql,
        &format!(
            "SELECT md5(memory_entity_text(e.title,e.data)) AS hash,{GENERATION} AS \
             generation,({ELIGIBLE}) AS eligible FROM entities e WHERE e.id=$1"
        ),
        &[row.entity.as_str().into()],
    )?;
    let Some(current) = current else {
        return Ok(false);
    };
    let generation = count(Some(&current), "generation");
    let unchanged = flag(&current, "eligible")
        && text(&current, "hash") == row.hash
        && generation == row.generation;
    if computed != wanted || !unchanged {
        mark(sql, &row.entity, wanted, generation.into())?;
        return Ok(false);
    }
    let entity: Param = row.entity.as_str().into();
    sql.query(
        "INSERT INTO entity_embeddings(entity_id,model,dimension,embedding,content_hash) \
         VALUES($1,$2,$3,$4,$5) ON CONFLICT(entity_id,model) DO UPDATE SET \
         dimension=excluded.dimension,embedding=excluded.embedding,\
         content_hash=excluded.content_hash,created_at=now()",
        &[
            entity.clone(),
            computed.into(),
            (values.len() as f64).into(),
            vector::stored(values).into(),
            row.hash.as_str().into(),
        ],
    )?;
    sql.query(
        "DELETE FROM entity_index_dirty WHERE entity_id=$1 AND model=$2 AND generation=$3",
        &[entity, computed.into(), row.generation.into()],
    )?;
    Ok(true)
}

/// The job `index_entities`: one batch of entities.
pub async fn index(store: &Store, infer: &dyn Infer, run: &dyn JobRun) -> Result<(), JobFailure> {
    let config = store.read(AiConfig::load).await?;
    let done = |indexed: usize| {
        object([
            ("stage", js("complete")),
            ("embeddings", JsValue::Number(indexed as f64)),
        ])
    };
    if !config.embeddings_enabled {
        return run.progress(done(0)).await;
    }
    let (db, model) = (&store.context.db, config.embedding_model.clone());
    let own = model.clone();
    let (mut rows, first) = store.read(move |sql| pending(sql, &own)).await?;
    if first && rows.is_empty() {
        let query = "INSERT INTO entity_index_reconcile(model) VALUES($1) ON CONFLICT(model) DO \
                     NOTHING";
        let saved = db.query(query, vec![model.into()]).await;
        saved.map_err(crate::Error::from)?;
        return run.progress(done(0)).await;
    }
    let provider = match model == NATIVE_EMBEDDING_MODEL {
        true => "EmbeddingGemma 2",
        false => "ollama",
    };
    run.progress(object([
        ("source_title", js("Índice de búsqueda local")),
        ("provider", js(provider)),
        ("model", js(model.as_str())),
        ("stage", js("embeddings")),
        ("embedding_total", JsValue::Number(rows.len() as f64)),
    ]))
    .await?;
    let mut indexed = 0;
    while !rows.is_empty() {
        let rest = rows.split_off(rows.len().min(EMBEDDING_BATCH));
        let batch = std::mem::replace(&mut rows, rest);
        run.check()?;
        let texts = batch.iter().map(|row| row.text.clone()).collect();
        let result = infer.embed(&config, texts, false, run.cancel()).await?;
        run.check()?;
        if result.vectors.len() < batch.len() {
            return Err(JobFailure {
                diagnostic: Some("the engine returned fewer vectors than texts".into()),
                ..JobFailure::default()
            });
        }
        let wanted = model.clone();
        indexed += write(db, move |sql| {
            let mut written = 0;
            for (row, values) in batch.iter().zip(&result.vectors) {
                if save(sql, row, values, &result.model, &wanted)? {
                    written += 1;
                }
            }
            if written > 0 {
                catalog_models(sql, &[&result.model])?;
            }
            Ok(written)
        })
        .await?;
        let progress = object([("embeddings", JsValue::Number(indexed as f64))]);
        run.progress(progress).await?;
    }
    run.progress(done(indexed)).await
}
