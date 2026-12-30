//! The search box of the interface: everything the memory has, one result for each entity.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::memory::{KINDS, id, instant};
use hub_contracts::schema::{Schema, number, object, one_of, string};
use hub_js::JsValue;
use hub_store::{Param, Transaction};
use serde_json::Value;

use super::{BEST, Ranking, vector_params, words};
use crate::ai::{AiConfig, Embeddings, QueryVectors};
use crate::cancel::Cancel;
use crate::data::{Data, js, list, object as value};
use crate::error::{Error, Result};
use crate::module::{JobFailure, Scope};
use crate::projects::entities::require_entity;
use crate::sql::{count, json, one, text, texts};
use crate::store::Store;

/// The model has this long to turn the words into a vector: without it, the words alone answer.
const PATIENCE: Duration = Duration::from_secs(8);
/// Beyond this distance the meaning has nothing to do with it.
const FAR: f64 = 0.85;

static INPUT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("query", string().trim().max(2000).default("")),
        ("kind", one_of(&KINDS).optional()),
        ("project_id", id().optional()),
        ("from", instant().optional()),
        ("limit", number().int().min(1).max(50).default(20)),
        ("offset", number().int().min(0).max(1000).default(0)),
    ])
    .strict()
});

/// The entity `e` with the filters `$1` to `$3`.
fn entity_scope() -> String {
    let scope = Scope(None);
    format!(
        "{} AND e.data->>'merged_into' IS NULL AND e.data->>'review_state' IS NOT 'rejected' AND \
         NOT EXISTS(SELECT 1 FROM sources s WHERE s.entity_id=e.id AND s.status<>'active') AND \
         NOT EXISTS(SELECT 1 FROM sources s WHERE s.entity_id=e.id AND {}) AND ($1 IS NULL OR \
         e.kind=$1) AND ($3 IS NULL OR e.updated_at>=ts($3)) AND ($2 IS NULL OR \
         (e.kind='project' AND e.id=$2) OR EXISTS(SELECT 1 FROM links l WHERE l.from_id=e.id AND \
         l.type='project' AND l.to_id=$2))",
        scope.entity("e.id"),
        scope.hides_part_of("s.current_version_id")
    )
}

/// The fragment `f` of the entity `e` with the same filters.
fn fragment_scope() -> String {
    let scope = Scope(None);
    format!(
        "{} AND {} AND ($1 IS NULL OR e.kind=$1) AND ($3 IS NULL OR e.updated_at>=ts($3)) AND \
         ($2 IS NULL OR EXISTS(SELECT 1 FROM fragment_projects fp WHERE fp.fragment_id=f.id AND \
         fp.project_id=$2))",
        scope.entity("e.id"),
        scope.fragment("f.id")
    )
}

fn newest(sql: &Transaction<'_>, params: &[Param]) -> Result<Vec<String>> {
    let query = format!(
        "SELECT 'entity:'||e.id AS key FROM entities e WHERE {} ORDER BY e.updated_at DESC,e.id \
         LIMIT {BEST}",
        entity_scope()
    );
    Ok(texts(&sql.query(&query, params)?, "key"))
}

fn by_words(sql: &Transaction<'_>, params: &[Param], query: &str) -> Result<Vec<String>> {
    let mut params = params.to_vec();
    params.push(query.into());
    let entities = words::matches("entities", query, &mut params);
    let fragments = words::matches("fragments", query, &mut params);
    let (entity, fragment) = (entity_scope(), fragment_scope());
    let mut candidates = vec![
        format!(
            "SELECT 'entity:'||e.id AS key,e.title,em.rank AS rank FROM entity_matches em CROSS \
             JOIN entities e ON e.rid=em.rid WHERE {entity}"
        ),
        format!(
            "SELECT 'fragment:'||f.id AS key,e.title,fm.rank AS rank FROM fragment_matches fm \
             CROSS JOIN fragments f ON f.rid=fm.rid CROSS JOIN sources s ON \
             s.current_version_id=f.version_id AND s.status='active' JOIN entities e ON \
             e.id=s.entity_id WHERE {fragment}"
        ),
    ];
    if !entities.operators {
        // The index of pieces gives more rows than those that match; the literal condition stays.
        let piece = words::piece(query).map(|piece| words::bind(&mut params, piece));
        let (titled, spoken) = match &piece {
            Some(piece) => (
                format!(
                    "FROM entities_substrings CROSS JOIN entities e ON \
                     e.rid=entities_substrings.rowid AND entities_substrings MATCH {piece}"
                ),
                format!(
                    "FROM fragments_substrings CROSS JOIN fragments f ON \
                     f.rid=fragments_substrings.rowid AND fragments_substrings MATCH {piece} CROSS \
                     JOIN sources s ON s.current_version_id=f.version_id AND s.status='active' \
                     JOIN entities e ON e.id=s.entity_id"
                ),
            ),
            None => (
                "FROM entities e".to_owned(),
                "FROM sources s CROSS JOIN fragments f ON f.version_id=s.current_version_id AND \
                 s.status='active' JOIN entities e ON e.id=s.entity_id"
                    .to_owned(),
            ),
        };
        let like = "'%'||$4||'%'";
        candidates.extend([
            format!(
                "SELECT 'entity:'||e.id AS key,e.title,NULL AS rank {titled} WHERE {entity} AND \
                 (ilike(memory_entity_text(e.title,e.data),{like}) OR ilike(e.title,{like}))"
            ),
            format!(
                "SELECT 'fragment:'||f.id AS key,e.title,NULL AS rank {spoken} WHERE {fragment} \
                 AND ilike(f.text,{like})"
            ),
            format!(
                "SELECT 'fragment:'||f.id AS key,e.title,NULL AS rank {titled} CROSS JOIN sources \
                 s ON s.entity_id=e.id AND s.status='active' CROSS JOIN fragments f ON \
                 f.version_id=s.current_version_id WHERE {fragment} AND ilike(e.title,{like})"
            ),
        ]);
    }
    let query = format!(
        "WITH entity_matches AS MATERIALIZED ({}),fragment_matches AS MATERIALIZED ({}),candidates \
         AS ({}),deduped AS (SELECT key,title,COALESCE(max(rank),0) AS rank FROM candidates GROUP \
         BY key,title) SELECT key FROM deduped ORDER BY (lower(title)=lower($4)) \
         DESC,ilike(title,'%'||$4||'%') DESC,rank DESC,key LIMIT {BEST}",
        entities.sql,
        fragments.sql,
        candidates.join(" UNION ALL ")
    );
    Ok(texts(&sql.query(&query, &params)?, "key"))
}

fn by_meaning(sql: &Transaction<'_>, params: &[Param], found: &Embeddings) -> Result<Vec<String>> {
    let mut params = params.to_vec();
    params.extend(vector_params(found));
    let query = format!(
        "WITH scored AS MATERIALIZED (SELECT 'entity:'||e.id AS key,vec_distance(emb.embedding,$4) \
         AS distance FROM entities e CROSS JOIN entity_embeddings emb ON emb.entity_id=e.id AND \
         emb.model=$5 AND emb.dimension=$6 LEFT JOIN search_entity_hashes h ON h.entity_id=e.id \
         WHERE {} AND emb.content_hash=COALESCE(h.content_hash,md5(memory_entity_text(e.title,\
         e.data))) UNION ALL SELECT 'fragment:'||f.id AS key,vec_distance(emb.embedding,$4) AS \
         distance FROM sources s JOIN entities e ON e.id=s.entity_id CROSS JOIN fragments f ON \
         f.version_id=s.current_version_id CROSS JOIN embeddings emb ON emb.fragment_id=f.id AND \
         emb.model=$5 AND emb.dimension=$6 WHERE s.status='active' AND {}) SELECT key FROM scored \
         WHERE distance<{FAR} ORDER BY distance,key LIMIT {BEST}",
        entity_scope(),
        fragment_scope()
    );
    Ok(texts(&sql.query(&query, &params)?, "key"))
}

/// How much of the memory already has a vector of `model`, and whether some part is missing.
fn coverage(sql: &Transaction<'_>, model: &str) -> Result<(JsValue, bool)> {
    let row = one(
        sql,
        "SELECT (SELECT count(*) FROM search_entity_hashes) AS entities,(SELECT count(*) FROM \
         entity_embeddings emb JOIN search_entity_hashes h ON h.entity_id=emb.entity_id AND \
         h.content_hash=emb.content_hash WHERE emb.model=$1) AS indexed_entities,(SELECT count(*) \
         FROM fragments f JOIN sources s ON s.current_version_id=f.version_id AND \
         s.status='active') AS fragments,(SELECT count(*) FROM sources s CROSS JOIN fragments f ON \
         f.version_id=s.current_version_id CROSS JOIN embeddings emb ON emb.fragment_id=f.id WHERE \
         s.status='active' AND emb.model=$1) AS indexed_fragments",
        &[model.into()],
    )?;
    let of = |name: &str| count(row.as_ref(), name);
    let missing =
        of("indexed_entities") < of("entities") || of("indexed_fragments") < of("fragments");
    Ok((row.as_ref().map_or(Ok(JsValue::Null), json)?, missing))
}

fn described(
    sql: &Transaction<'_>,
    params: &[Param],
    ranked: &[(String, f64)],
) -> Result<Vec<JsValue>> {
    let of = |kind: &str| list(ranked.iter().filter_map(|(key, _)| key.strip_prefix(kind)));
    let mut params = params.to_vec();
    params.extend([of("entity:"), of("fragment:")]);
    let state = "e.data->>'category' AS category,e.data->>'review_state' AS review_state,CASE WHEN \
                 (e.data->>'stale') IN (1,'true') THEN 'true' WHEN (e.data->>'stale') IN \
                 (0,'false') THEN 'false' END AS stale,e.updated_at";
    let query = format!(
        "SELECT c.key,c.entity_id,c.fragment_id,c.version_id,c.title,c.kind,c.preview,c.category,\
         c.review_state,c.stale,c.updated_at,c.speaker_name,(SELECT \
         COALESCE(json_group_array(json_object('id',p.id,'title',p.title) ORDER BY p.title),'[]') \
         FROM entities p WHERE {} AND p.id IN (SELECT fp.project_id FROM fragment_projects fp \
         WHERE c.fragment_id IS NOT NULL AND fp.fragment_id=c.fragment_id UNION SELECT l.to_id \
         FROM links l WHERE c.fragment_id IS NULL AND l.from_id=c.entity_id AND l.type='project' \
         UNION SELECT c.entity_id WHERE c.fragment_id IS NULL AND c.kind='project')) AS \
         \"projects:json\" FROM (SELECT 'entity:'||e.id AS key,e.id AS entity_id,NULL AS \
         fragment_id,NULL AS version_id,e.title,e.kind,substr(COALESCE(NULLIF(e.data->>'text',''),\
         NULLIF(e.data->>'description',''),e.data->>'email',''),1,1200) AS preview,{state},NULL AS \
         speaker_name FROM entities e WHERE e.id IN (SELECT value FROM json_each($4)) AND {} UNION \
         ALL SELECT 'fragment:'||f.id,e.id,f.id,f.version_id,e.title,e.kind,substr(f.text,1,1200),\
         {state},p.title FROM fragments f CROSS JOIN sources s ON \
         s.current_version_id=f.version_id AND s.status='active' JOIN entities e ON \
         e.id=s.entity_id LEFT JOIN entities p ON p.id=f.speaker_id WHERE f.id IN (SELECT value \
         FROM json_each($5)) AND {}) c",
        Scope(None).project("p.id"),
        entity_scope(),
        fragment_scope()
    );
    let rows = sql.query(&query, &params)?;
    let rows: HashMap<String, _> = rows.iter().map(|row| (text(row, "key"), row)).collect();
    let (mut seen, mut items) = (HashSet::new(), Vec::new());
    for row in ranked.iter().filter_map(|(key, _)| rows.get(key)) {
        let entity = text(row, "entity_id");
        if !seen.insert(entity.clone()) {
            continue;
        }
        let href = match (row.text("kind"), row.text("fragment_id")) {
            (Some("project"), _) => format!("/projects/{entity}"),
            (_, None) => format!("/memory/entities/{entity}"),
            (_, Some(fragment)) => {
                let version = text(row, "version_id");
                format!("/memory/entities/{entity}?version={version}&fragment={fragment}")
            }
        };
        let mut item = Data::new(Some(&json(row)?));
        item.set("href", href);
        items.push(item.into_value());
    }
    Ok(items)
}

/// What the meaning gives, or why it gives nothing.
async fn meaning(
    store: &Store,
    queries: &QueryVectors,
    config: &AiConfig,
    query: &str,
    params: Vec<Param>,
    cancel: &Cancel,
) -> (&'static str, JsValue, Vec<String>) {
    let (stop, stopping) = Cancel::pair();
    let now = store.context.clock.now_ms();
    let vector = cancel.or(queries.embed(config, query, now, &stopping));
    let vector = tokio::time::timeout(PATIENCE, vector).await;
    stop.cancel();
    let found = match vector.ok().flatten() {
        Some(Ok(found)) => found,
        Some(Err(JobFailure {
            error: Some(error), ..
        })) if error.status == 409 => return ("not_configured", JsValue::Null, Vec::new()),
        _ => return ("unavailable", JsValue::Null, Vec::new()),
    };
    let work = move |sql: &Transaction<'_>| {
        let keys = by_meaning(sql, &params, &found)?;
        Ok((keys, coverage(sql, &found.model)?))
    };
    match store.read(work).await {
        Ok((keys, (coverage, true))) => ("indexing", coverage, keys),
        Ok((keys, (coverage, false))) => ("ready", coverage, keys),
        Err(_) => ("unavailable", JsValue::Null, Vec::new()),
    }
}

pub async fn search(
    store: &Store,
    queries: &QueryVectors,
    raw: Option<&Value>,
    cancel: &Cancel,
) -> Result<JsValue> {
    let input = INPUT.parse(raw)?;
    let given = |key: &str| input[key].as_str().map(str::to_owned);
    let project = given("project_id");
    let params: Vec<Param> = vec![
        given("kind").into(),
        project.clone().into(),
        given("from").into(),
    ];
    let known = move |sql: &Transaction<'_>| {
        if let Some(project) = &project {
            require_entity(sql, project, Some("project"))?;
        }
        AiConfig::load(sql)
    };
    let config = store.read(known).await?;
    let query = given("query").unwrap_or_default();
    let mut ranking = Ranking::default();
    let (mut status, mut coverage) = ("not_requested", JsValue::Null);
    if query.is_empty() {
        let params = params.clone();
        ranking.add(store.read(move |sql| newest(sql, &params)).await?);
    } else {
        let (own, words) = (params.clone(), query.clone());
        let words = store.read(move |sql| by_words(sql, &own, &words));
        let meaning = meaning(store, queries, &config, &query, params.clone(), cancel);
        let (words, meaning) = tokio::join!(words, meaning);
        if cancel.is_cancelled() {
            return Err(Error::from(ContractError::internal()));
        }
        ranking.add(meaning.2);
        ranking.add(words?);
        (status, coverage) = (meaning.0, meaning.1);
    }
    let ranked = ranking.sorted();
    let items = store
        .read(move |sql| described(sql, &params, &ranked))
        .await?;
    let at = |key: &str| input[key].as_f64().unwrap_or_default() as usize;
    let (total, limit, offset) = (items.len(), at("limit"), at("offset"));
    let page = items.into_iter().skip(offset).take(limit).collect();
    Ok(value([
        ("items", JsValue::Array(page)),
        ("total", js(total)),
        ("limit", js(limit)),
        ("offset", js(offset)),
        ("semantic_status", js(status)),
        ("coverage", coverage),
        ("has_more", js(offset + limit < total)),
    ]))
}
