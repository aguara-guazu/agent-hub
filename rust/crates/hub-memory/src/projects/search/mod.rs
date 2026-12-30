//! The search over what was said and written, by its words and by its meaning.

pub mod global;
pub mod words;

use std::cmp::Ordering;
use std::collections::HashMap;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_js::JsValue;
use hub_store::vector::normalized;
use hub_store::{Param, Transaction};
use serde_json::Value;

use crate::ai::{AiConfig, Embeddings, QueryVectors};
use crate::cancel::Cancel;
use crate::data::{js, list, object};
use crate::error::Result;
use crate::module::Scope;
use crate::projects::entities::require_entity;
use crate::projects::evidence::citation;
use crate::sql::{count, json, one, text, texts};
use crate::store::Store;

/// How many each way of searching contributes.
const BEST: usize = 200;
const OCCURRED_AT: &str = "COALESCE(f.start_time,ts(e.data->>'occurred_at'),e.created_at)";
/// Starts with the few current sources, without looking at the fragments of older versions.
const CURRENT: &str = "FROM sources s JOIN entities e ON e.id=s.entity_id CROSS JOIN fragments f \
                       ON f.version_id=s.current_version_id";
const JOINS: &str = "FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON \
                     s.id=v.source_id JOIN entities e ON e.id=s.entity_id LEFT JOIN entities p ON \
                     p.id=f.speaker_id";

/// Joins several orders into one: what is near the top of any of them goes first.
#[derive(Default)]
struct Ranking(HashMap<String, f64>);

impl Ranking {
    fn add(&mut self, keys: Vec<String>) {
        for (rank, key) in keys.into_iter().enumerate() {
            *self.0.entry(key).or_default() += 1.0 / (61 + rank) as f64;
        }
    }

    fn sorted(self) -> Vec<(String, f64)> {
        let mut ranked: Vec<(String, f64)> = self.0.into_iter().collect();
        ranked.sort_by(|(a, first), (b, second)| {
            let better = second.partial_cmp(first).unwrap_or(Ordering::Equal);
            better.then_with(|| a.cmp(b))
        });
        ranked
    }
}

/// The parameters of `vec_distance` and of the model it belongs to.
pub(crate) fn vector_params(found: &Embeddings) -> [Param; 3] {
    let vector = found.vectors.first().map(Vec::as_slice).unwrap_or_default();
    [
        Param::Vector(normalized(vector)),
        found.model.as_str().into(),
        (vector.len() as f64).into(),
    ]
}

struct Filters {
    params: Vec<Param>,
    condition: String,
}

impl Filters {
    fn new(input: &Value, scope: &Scope) -> Self {
        let mut condition = format!(
            "{} AND {} AND s.current_version_id=f.version_id AND s.status='active'",
            scope.entity("e.id"),
            scope.fragment("f.id")
        );
        let given = [
            (
                "project_id",
                "EXISTS (SELECT 1 FROM fragment_projects fp WHERE fp.fragment_id=f.id AND \
                 fp.project_id=$1)"
                    .to_owned(),
            ),
            ("person_id", "f.speaker_id=$2".to_owned()),
            ("kind", "e.kind=$3".to_owned()),
            ("provider", "s.provider=$4".to_owned()),
            ("from", format!("{OCCURRED_AT}>=ts($5)")),
            ("to", format!("{OCCURRED_AT}<=ts($6)")),
        ];
        let value = |key: &str| input[key].as_str().filter(|value| !value.is_empty());
        for (key, filter) in &given {
            if value(key).is_some() {
                condition += &format!(" AND {filter}");
            }
        }
        if input["unassigned"] == true {
            condition += " AND NOT EXISTS(SELECT 1 FROM fragment_projects fp WHERE \
                          fp.fragment_id=f.id) AND NOT EXISTS(SELECT 1 FROM links pl WHERE \
                          pl.from_id=e.id AND pl.type='project')";
        }
        let params = given.iter().map(|(key, _)| value(key).into()).collect();
        Self { params, condition }
    }

    /// The parameters and one more, `$7`.
    fn and(&self, param: impl Into<Param>) -> Vec<Param> {
        let mut params = self.params.clone();
        params.push(param.into());
        params
    }
}

fn select(scope: &Scope) -> String {
    format!(
        "SELECT f.*,e.id AS entity_id,e.title,e.kind,e.data->>'occurred_at' AS \
         occurred_at,s.url,s.provider,p.title AS speaker_name,p.data->>'email' AS \
         speaker_email,COALESCE((SELECT json_group_array(fp.project_id) FROM fragment_projects fp \
         WHERE fp.fragment_id=f.id AND {}),'[]') AS \"project_ids:json\"",
        scope.project("fp.project_id")
    )
}

fn by_meaning(sql: &Transaction<'_>, filters: &Filters, found: &Embeddings) -> Result<Vec<String>> {
    let mut params = filters.params.clone();
    params.extend(vector_params(found));
    let query = format!(
        "SELECT f.id,vec_distance(emb.embedding,$7) AS distance {CURRENT} CROSS JOIN embeddings \
         emb ON emb.fragment_id=f.id AND emb.model=$8 AND emb.dimension=$9 WHERE {} ORDER BY \
         distance,f.id LIMIT {BEST}",
        filters.condition
    );
    Ok(texts(&sql.query(&query, &params)?, "id"))
}

/// A literal match goes before any relevance: the relevance is squeezed below one.
fn by_words(sql: &Transaction<'_>, filters: &Filters, query: &str) -> Result<Vec<String>> {
    let mut params = filters.and(query);
    let found = words::matches("fragments", query, &mut params);
    let condition = &filters.condition;
    let literal = "ilike(f.text,'%' || $7 || '%')";
    let mut candidates = format!(
        "SELECT f.id,fts.rank/(1+fts.rank) + CASE WHEN {literal} THEN 1 ELSE 0 END AS score FROM \
         fts CROSS JOIN fragments f ON f.rid=fts.rid JOIN sources s ON \
         s.current_version_id=f.version_id JOIN entities e ON e.id=s.entity_id WHERE {condition}"
    );
    if !found.operators {
        // The index of pieces gives more rows than those that match; the literal condition stays.
        let piece = words::piece(query).map(|piece| words::bind(&mut params, piece));
        let (texts, titles) = match piece {
            Some(piece) => (
                format!(
                    "FROM fragments_substrings CROSS JOIN fragments f ON \
                     f.rid=fragments_substrings.rowid JOIN sources s ON \
                     s.current_version_id=f.version_id JOIN entities e ON e.id=s.entity_id WHERE \
                     fragments_substrings MATCH {piece} AND"
                ),
                format!(
                    "FROM entities_substrings CROSS JOIN entities e ON \
                     e.rid=entities_substrings.rowid CROSS JOIN sources s ON s.entity_id=e.id AND \
                     s.status='active' CROSS JOIN fragments f ON \
                     f.version_id=s.current_version_id WHERE entities_substrings MATCH {piece} AND"
                ),
            ),
            None => (
                format!("{CURRENT} WHERE"),
                "FROM entities e CROSS JOIN sources s ON s.entity_id=e.id AND s.status='active' \
                 CROSS JOIN fragments f ON f.version_id=s.current_version_id WHERE"
                    .to_owned(),
            ),
        };
        candidates += &format!(
            " UNION ALL SELECT f.id,1 AS score {texts} {condition} AND {literal} UNION ALL SELECT \
             f.id,CASE WHEN {literal} THEN 1 ELSE 0 END AS score {titles} {condition} AND \
             ilike(e.title,'%' || $7 || '%')"
        );
    }
    let query = format!(
        "WITH fts AS MATERIALIZED ({}),candidates AS ({candidates}) SELECT id,max(score) AS score \
         FROM candidates GROUP BY id ORDER BY score DESC,id LIMIT {BEST}",
        found.sql
    );
    Ok(texts(&sql.query(&query, &params)?, "id"))
}

/// Without words, every fragment within the filters, from the newest.
fn listed(sql: &Transaction<'_>, input: &Value, scope: &Scope) -> Result<(Vec<JsValue>, f64)> {
    let filters = Filters::new(input, scope);
    let condition = &filters.condition;
    let mut params = filters.and(input["limit"].as_f64());
    params.push(input["offset"].as_f64().into());
    let query = format!(
        "{} {JOINS} WHERE {condition} ORDER BY {OCCURRED_AT} DESC,f.ordinal,f.id LIMIT $7 OFFSET \
         $8",
        select(scope)
    );
    let quote = |row| Ok(citation(&json(row)?).into_value());
    let items: Result<_> = sql.query(&query, &params)?.iter().map(quote).collect();
    let query = format!("SELECT count(*) AS total {JOINS} WHERE {condition}");
    let total = count(one(sql, &query, &filters.params)?.as_ref(), "total");
    Ok((items?, total))
}

fn ranked(
    sql: &Transaction<'_>,
    input: &Value,
    scope: &Scope,
    found: Option<&Embeddings>,
) -> Result<(Vec<JsValue>, f64)> {
    let filters = Filters::new(input, scope);
    let mut ranking = Ranking::default();
    if input["mode"] != "semantic" {
        let query = input["query"].as_str().unwrap_or_default();
        ranking.add(by_words(sql, &filters, query)?);
    }
    if let Some(found) = found {
        ranking.add(by_meaning(sql, &filters, found)?);
    }
    let ranked = ranking.sorted();
    let at = |key: &str| input[key].as_f64().unwrap_or_default() as usize;
    let page = ranked.iter().skip(at("offset")).take(at("limit"));
    let page: Vec<&(String, f64)> = page.collect();
    let query = format!(
        "{} {JOINS} WHERE f.id IN (SELECT value FROM json_each($7)) AND {}",
        select(scope),
        filters.condition
    );
    let ids = list(page.iter().map(|(id, _)| id.as_str()));
    let rows = sql.query(&query, &filters.and(ids))?;
    let rows: HashMap<String, _> = rows.iter().map(|row| (text(row, "id"), row)).collect();
    let mut items = Vec::new();
    for (id, score) in page {
        if let Some(row) = rows.get(id) {
            let mut quote = citation(&json(row)?);
            quote.put("score".into(), JsValue::Number(*score));
            items.push(quote.into_value());
        }
    }
    Ok((items, ranked.len() as f64))
}

pub async fn search(
    store: &Store,
    queries: &QueryVectors,
    input: Value,
    scope: Scope,
) -> Result<JsValue> {
    let asked = input.clone();
    let known = move |sql: &Transaction<'_>| {
        for (key, kind) in [("project_id", "project"), ("person_id", "person")] {
            if let Some(id) = asked[key].as_str() {
                require_entity(sql, id, Some(kind))?;
            }
        }
        AiConfig::load(sql)
    };
    let config = store.read(known).await?;
    let both = input["project_id"].is_string() && input["unassigned"] == true;
    check(!both, "Usa project_id o unassigned, no ambos", 422)?;

    let query = input["query"].as_str().unwrap_or_default();
    let has_words = !query.is_empty();
    let (mut found, mut status) = (None, "not_requested");
    if has_words && input["mode"] != "text" {
        let now = store.context.clock.now_ms();
        let vector = queries.embed(&config, query, now, &Cancel::never()).await;
        status = if vector.is_ok() {
            "ready"
        } else {
            "unavailable"
        };
        found = match vector {
            Err(failure) if input["mode"] == "semantic" => {
                let message = "La búsqueda semántica no está disponible; podés usar búsqueda \
                               textual";
                let unknown = || Box::new(ContractError::new(503, message));
                return Err((*failure.error.unwrap_or_else(unknown)).into());
            }
            vector => vector.ok(),
        };
    }
    let (limit, offset) = (js(input["limit"].as_f64()), js(input["offset"].as_f64()));
    let work = move |sql: &Transaction<'_>| match has_words {
        true => ranked(sql, &input, &scope, found.as_deref()),
        false => listed(sql, &input, &scope),
    };
    let (items, total) = store.read(work).await?;
    let coverage = match has_words {
        true => {
            "Resultados ordenados por relevancia; para recorrer todos los registros usá filtros \
             sin texto o una colección"
        }
        false => "Fuentes actuales importadas dentro de los filtros",
    };
    Ok(object([
        ("items", JsValue::Array(items)),
        ("total", JsValue::Number(total)),
        ("limit", limit),
        ("offset", offset),
        ("semantic_status", js(status)),
        ("exhaustive", js(!has_words)),
        ("coverage", js(coverage)),
    ]))
}
