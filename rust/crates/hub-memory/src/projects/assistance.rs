//! Help for whoever organizes the projects: which one a source is of, a draft of what a project is
//! about, and the company it is for. Only the last one writes.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::{id, instant};
use hub_contracts::schema::{Schema, array, object, one_of, string as text_schema};
use hub_js::{JsValue, locale_compare, lower};
use hub_store::{Param, Row, Transaction};
use icu_normalizer::DecomposingNormalizerBorrowed;
use regress::Regex;
use serde_json::{Value, json};

use super::search::vector_params;
use crate::ai::{AiConfig, Embeddings, Extractor, Infer, QueryVectors};
use crate::cancel::Cancel;
use crate::data::{Data, head, js, list, object as value};
use crate::error::Result;
use crate::module::{JobFailure, Scope};
use crate::projects::entities::{audit, create, link, require_entity, require_writable};
use crate::sql::{count, json as row_json, jsons, text};
use crate::store::Store;

pub static SUGGEST: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("entity_id", id()),
        ("query", text_schema().trim().max(500).default("")),
    ])
    .strict()
});
pub static DRAFT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id()),
        ("kind", one_of(&["company", "project"])),
    ])
    .strict()
});
pub static COMPANY: LazyLock<Schema> = LazyLock::new(|| {
    let company = object(vec![
        ("title", text_schema().trim().min(1).max(500)),
        ("description", text_schema().trim().max(4000)),
    ]);
    let one = |input: &Value| Ok(input["company_id"].is_string() != input["company"].is_object());
    object(vec![
        ("project_id", id()),
        ("expected_updated_at", instant()),
        ("company_id", id().optional()),
        ("company", company.strict().optional()),
    ])
    .strict()
    .refine_with(one, "Elige una empresa existente o crea una nueva")
});
/// What the model answers for a draft.
static PROFILE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("title", text_schema().max(500)),
        ("description", text_schema().max(4000)),
        ("evidence_ids", array(text_schema().max(20)).max(12)),
        ("warnings", array(text_schema().max(500)).max(6)),
    ])
    .strict()
});

/// The names decide without the meaning when the model takes longer than this.
const PATIENCE: Duration = Duration::from_secs(8);
const DRAFT_TIME: Duration = Duration::from_secs(180);

/// The words of `text`, without accents nor case.
fn plain(text: &str) -> String {
    static MARKS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::with_flags(r"\p{M}", "u").ok());
    static BETWEEN: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"[^\p{L}\p{N}]+", "u").ok());
    let replace = |regex: &Option<Regex>, text: &str, with: &str| match regex {
        Some(regex) => regex.replace_all(text, with),
        None => text.to_owned(),
    };
    let decomposed = DecomposingNormalizerBorrowed::new_nfd().normalize(text);
    let bare = replace(&MARKS, &decomposed, "");
    replace(&BETWEEN, &lower(&bare), " ").trim().to_owned()
}

/// Whether the words of `name` come together in `text`.
fn says(text: &str, name: &str) -> bool {
    hub_js::utf16_len(name) >= 2 && format!(" {text} ").contains(&format!(" {name} "))
}

/// What is known before the meaning is asked for.
struct Candidates {
    title: String,
    text: String,
    projects: Vec<Row>,
}

fn candidates(sql: &Transaction<'_>, input: &Value, scope: &Scope) -> Result<Candidates> {
    let source = require_entity(sql, input["entity_id"].as_str().unwrap_or_default(), None)?;
    let snippets = sql.query(
        "SELECT substr(f.text,1,700) AS text FROM sources s JOIN fragments f ON \
         f.version_id=s.current_version_id WHERE s.entity_id=$1 AND s.status='active' ORDER BY \
         f.ordinal LIMIT 4",
        &[source.id.as_str().into()],
    )?;
    let query = input["query"].as_str().filter(|query| !query.is_empty());
    let whole = || {
        let snippets = snippets.iter().map(|row| text(row, "text"));
        let parts: Vec<String> = std::iter::once(source.title.clone())
            .chain(snippets)
            .collect();
        head(&parts.join("\n"), 3500).to_string_lossy()
    };
    // An old project has to be found as well: there is no limit of recent ones.
    let query_projects = format!(
        "SELECT p.id,p.title,p.data->>'description' AS description,c.title AS \
         company,p.data->>'jira_project_key' AS jira_key FROM entities p LEFT JOIN entities c ON \
         c.id=p.data->>'company_id' WHERE p.kind='project' AND {} AND p.data->>'merged_into' IS \
         NULL",
        scope.project("p.id")
    );
    Ok(Candidates {
        title: plain(query.unwrap_or(&source.title)),
        text: query.map_or_else(whole, str::to_owned),
        projects: sql.query(&query_projects, &[])?,
    })
}

fn meaning(
    sql: &Transaction<'_>,
    found: &Embeddings,
    scope: &Scope,
) -> Result<HashMap<String, f64>> {
    let query = format!(
        "SELECT p.id,max(1-vec_distance(emb.embedding,$1)) AS score FROM entities p JOIN \
         entity_embeddings emb ON emb.entity_id IN (p.id,p.data->>'company_id') JOIN entities ix \
         ON ix.id=emb.entity_id WHERE p.kind='project' AND {} AND p.data->>'merged_into' IS NULL \
         AND emb.model=$2 AND emb.dimension=$3 AND \
         emb.content_hash=md5(memory_entity_text(ix.title,ix.data)) GROUP BY p.id",
        scope.project("p.id")
    );
    let rows = sql.query(&query, &vector_params(found))?;
    let score = |row: &Row| (text(row, "id"), count(Some(row), "score"));
    Ok(rows.iter().map(score).collect())
}

struct Ranked<'a> {
    project: &'a Row,
    title: String,
    score: f64,
    direct: bool,
    reason: &'static str,
}

/// The projects a source may be of. Nothing is linked: `selected_id` is only a suggestion.
pub async fn suggest(
    store: &Store,
    queries: &QueryVectors,
    input: Value,
    scope: Scope,
) -> Result<JsValue> {
    let searched = input["query"] != "";
    let within = scope.clone();
    let known = move |sql: &Transaction<'_>| {
        let config = AiConfig::load(sql)?;
        Ok((candidates(sql, &input, &within)?, config))
    };
    let (known, config) = store.read(known).await?;
    let (now, never) = (store.context.clock.now_ms(), Cancel::never());
    let vector = queries.embed(&config, &known.text, now, &never);
    let vector = tokio::time::timeout(PATIENCE, vector).await;
    let meant = match vector {
        Ok(Ok(found)) => {
            let work = move |sql: &Transaction<'_>| meaning(sql, &found, &scope);
            store.read(work).await.ok()
        }
        _ => None,
    };
    let status = match &meant {
        None => "unavailable",
        Some(meant) if meant.len() < known.projects.len() => "indexing",
        Some(_) => "ready",
    };

    let meant = meant.unwrap_or_default();
    let content = plain(&known.text);
    let rank = |project| {
        let names = ["title", "company", "jira_key"].map(|key| Row::text(project, key));
        let names = names.into_iter().flatten().filter(|name| !name.is_empty());
        let names: Vec<String> = names.map(plain).collect();
        let direct = names.iter().any(|name| says(&known.title, name));
        let mentioned = names.iter().any(|name| says(&content, name));
        let partial = searched && names.iter().any(|name| name.contains(&known.title));
        let (named, reason) = match (direct, mentioned) {
            (true, _) => (
                2.0,
                "El nombre del proyecto o de su empresa aparece en el título.",
            ),
            (_, true) => (1.0, "El proyecto o su empresa se menciona en el contenido."),
            _ => (
                if partial { 0.8 } else { 0.0 },
                "Coincidencia por significado.",
            ),
        };
        let meant = meant.get(&text(project, "id")).copied().unwrap_or_default();
        Ranked {
            project,
            title: text(project, "title"),
            score: named + meant.max(0.0),
            direct,
            reason,
        }
    };
    let mut ranked: Vec<Ranked<'_>> = known.projects.iter().map(rank).collect();
    ranked.retain(|project| project.score > 0.35);
    ranked.sort_by(|a, b| {
        let score = b.score.total_cmp(&a.score);
        score.then_with(|| locale_compare(&a.title, &b.title))
    });
    let selected = ranked.first().filter(|first| {
        let clear = |second: &Ranked<'_>| first.score - second.score >= 0.12;
        (first.direct || first.score >= 0.65) && ranked.get(1).is_none_or(clear)
    });
    let reason = match selected {
        Some(first) => first.reason,
        None if ranked.is_empty() => "No hay una coincidencia clara; busca un proyecto por nombre.",
        None => "Hay varias coincidencias posibles; elige el proyecto.",
    };
    let item = |ranked: &Ranked<'_>| {
        value([
            ("id", js(text(ranked.project, "id"))),
            ("title", js(ranked.title.as_str())),
            ("company", js(ranked.project.text("company"))),
            ("score", js(ranked.score)),
            ("direct", js(ranked.direct)),
            ("reason", js(ranked.reason)),
        ])
    };
    let items = ranked.iter().take(30).map(item).collect();
    Ok(value([
        ("items", JsValue::Array(items)),
        (
            "selected_id",
            js(selected.map(|first| text(first.project, "id"))),
        ),
        ("semantic_status", js(status)),
        ("reason", js(reason)),
    ]))
}

/// What a draft is written from.
struct Sample {
    config: AiConfig,
    project: JsValue,
    facts: Vec<Row>,
    /// Each with what is told of its source.
    fragments: Vec<(Row, Data)>,
    sources: usize,
    sampled: usize,
}

fn sample(sql: &Transaction<'_>, project: &str) -> Result<Sample> {
    let project = require_entity(sql, project, Some("project"))?;
    let config = AiConfig::load(sql)?;
    let remote = config.extracts_remotely();
    let message = "Configura un modelo en Procesamiento y búsqueda para generar el borrador";
    check(config.extraction != "disabled", message, 409)?;
    let open = project.data.get("remote_processing") != Some(&JsValue::Bool(false));
    let message = "Este proyecto no permite procesamiento remoto. Usa un modelo local o revisa su \
                   configuración.";
    let allowed = !remote || (config.remote_processing_enabled && open);
    check(allowed, message, 409)?;
    let own = Param::from(project.id.as_str());
    let sources = sql.query(
        "SELECT s.id,s.entity_id,s.current_version_id,e.title,e.data->>'occurred_at' AS \
         occurred_at,regexp_i(e.title,'(assess?ment|discovery|venta|sales|kick.?off|relevamiento|\
         descubrimiento)') AS initial FROM sources s JOIN entities e ON e.id=s.entity_id WHERE \
         s.status='active' AND s.current_version_id IS NOT NULL AND (EXISTS(SELECT 1 FROM links l \
         WHERE l.from_id=e.id AND l.to_id=$1 AND l.type='project') OR EXISTS(SELECT 1 FROM \
         fragments f JOIN fragment_projects fp ON fp.fragment_id=f.id WHERE \
         f.version_id=s.current_version_id AND fp.project_id=$1)) AND ($2=0 OR (NOT \
         COALESCE((e.data->>'remote_processing') IN (0,'false'),0) AND NOT EXISTS(SELECT 1 FROM \
         links l JOIN entities p ON p.id=l.to_id WHERE l.from_id=e.id AND l.type='project' AND \
         (p.data->>'remote_processing') IN (0,'false')))) ORDER BY initial DESC,\
         COALESCE(e.data->>'occurred_at',e.created_at),e.id",
        &[own.clone(), Param::Bool(remote)],
    )?;
    // The first conversations tell the intention, and the last ones what became of it.
    let last = sources.len().saturating_sub(4).max(10);
    let chosen: Vec<&Row> = sources
        .iter()
        .enumerate()
        .filter(|(at, _)| *at < 10 || *at >= last)
        .map(|(_, source)| source)
        .collect();
    let mut fragments = Vec::new();
    for source in &chosen {
        let rows = sql.query(
            "SELECT f.id,f.version_id,f.ordinal,substr(f.text,1,1000) AS text,p.title AS speaker \
             FROM fragments f LEFT JOIN entities p ON p.id=f.speaker_id WHERE f.version_id=$1 AND \
             (EXISTS(SELECT 1 FROM fragment_projects fp WHERE fp.fragment_id=f.id AND \
             fp.project_id=$2) OR (NOT EXISTS(SELECT 1 FROM fragment_projects fp WHERE \
             fp.fragment_id=f.id) AND EXISTS(SELECT 1 FROM links l WHERE l.from_id=$3 AND \
             l.to_id=$2 AND l.type='project'))) AND ($4=0 OR NOT EXISTS(SELECT 1 FROM \
             fragment_projects fp JOIN entities p ON p.id=fp.project_id WHERE fp.fragment_id=f.id \
             AND (p.data->>'remote_processing') IN (0,'false'))) ORDER BY f.ordinal",
            &[
                text(source, "current_version_id").into(),
                own.clone(),
                text(source, "entity_id").into(),
                Param::Bool(remote),
            ],
        )?;
        let mut told = Data::default();
        told.set("entity_id", text(source, "entity_id"));
        told.set("title", text(source, "title"));
        told.set("occurred_at", source.text("occurred_at"));
        let spread = (0..7).map(|part| part * rows.len() / 7);
        let mut picks: Vec<usize> = Vec::new();
        for at in (0..5).chain(spread).filter(|at| *at < rows.len()) {
            if !picks.contains(&at) {
                picks.push(at);
            }
        }
        let rows = picks.into_iter().filter_map(|at| rows.get(at).cloned());
        fragments.extend(rows.map(|row| (row, told.clone())));
    }
    let message = "No hay contenido permitido suficiente en este proyecto para generar un \
                   borrador. Asocia primero sus reuniones o documentos.";
    check(!fragments.is_empty(), message, 409)?;
    let facts = sql.query(
        "SELECT e.data->>'category' AS category,substr(e.data->>'text',1,1500) AS \
         text,e.data->>'review_state' AS review_state FROM entities e WHERE e.kind='fact' AND \
         e.data->>'category' IN ('summary','decision','commitment','finding','risk') AND NOT \
         COALESCE((e.data->>'stale') IN (1,'true'),0) AND COALESCE(e.data->>'review_state','') \
         NOT IN ('rejected','superseded') AND EXISTS(SELECT 1 FROM links l WHERE l.from_id=e.id \
         AND l.to_id=$1 AND l.type='project') AND EXISTS(SELECT 1 FROM evidence ev WHERE \
         ev.entity_id=e.id) AND NOT EXISTS(SELECT 1 FROM evidence ev WHERE ev.entity_id=e.id AND \
         ev.fragment_id NOT IN (SELECT value FROM json_each($2))) AND ($3=0 OR (NOT \
         COALESCE((e.data->>'remote_processing') IN (0,'false'),0) AND NOT EXISTS(SELECT 1 FROM \
         links l JOIN entities p ON p.id=l.to_id WHERE l.from_id=e.id AND l.type='project' AND \
         (p.data->>'remote_processing') IN (0,'false')))) ORDER BY \
         (e.data->>'review_state'='accepted') DESC NULLS FIRST,e.created_at DESC LIMIT 30",
        &[
            own,
            list(fragments.iter().map(|(row, _)| text(row, "id"))),
            Param::Bool(remote),
        ],
    )?;
    let description = project.data.some("description").cloned();
    Ok(Sample {
        config,
        project: value([
            ("title", js(project.title)),
            ("description", description.unwrap_or_else(|| js(""))),
        ]),
        facts,
        fragments,
        sources: sources.len(),
        sampled: chosen.len(),
    })
}

/// Writes what a project or its company is about from a few of its conversations.
pub async fn draft(
    store: &Store,
    infer: &dyn Infer,
    input: &Value,
    cancel: &Cancel,
) -> Result<JsValue> {
    let project = input["project_id"].as_str().unwrap_or_default().to_owned();
    let sample = store.read(move |sql| sample(sql, &project)).await?;
    let subject = match input["kind"] == "company" {
        true => {
            "CLIENT COMPANY profile: name, business, customers and needs as its owners describe \
             them. Never confuse the consultancy/vendor or its staff with the client"
        }
        false => {
            "PROJECT DESCRIPTION: purpose, problem to solve, scope and expected results. Keep its \
             name"
        }
    };
    let instructions = format!(
        "Draft a reviewable {subject}. Prioritize early assessment, discovery and sales meetings \
         to understand the business; use later material for scope changes. Never turn proposals \
         into facts or invent industries, products or identities. If the company name is unclear, \
         leave title empty and explain why in warnings. Without enough evidence, leave \
         description empty. evidence_ids: f1/f2/etc fragments supporting the draft. Write text \
         fields in neutral Spanish (no voseo)."
    );
    let shown = |(at, (row, source)): (usize, &(Row, Data))| {
        let of = |key: &str| source.get(key).cloned().unwrap_or(JsValue::Null);
        value([
            ("id", js(format!("f{}", at + 1))),
            ("source", of("title")),
            ("date", of("occurred_at")),
            ("speaker", js(row.text("speaker"))),
            ("text", js(row.text("text"))),
        ])
    };
    let fragments = sample.fragments.iter().enumerate().map(shown).collect();
    let content = value([
        ("project", sample.project),
        ("extracted_facts", jsons(&sample.facts)?),
        ("fragments", JsValue::Array(fragments)),
    ]);
    let model = Extractor {
        infer,
        config: &sample.config,
        cancel,
        run: None,
    };
    let asked = model.ask(&instructions, content, &PROFILE);
    let asked = tokio::time::timeout(DRAFT_TIME, asked).await;
    let given = asked.unwrap_or_else(|_| Err(JobFailure::default()))?;
    let answer = PROFILE.parse(Some(&given.answer))?;

    let mut evidence: Vec<Option<&(Row, Data)>> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for named in answer["evidence_ids"].as_array().into_iter().flatten() {
        let named = named.as_str().unwrap_or_default();
        if !seen.contains(&named) {
            seen.push(named);
            let places = 1..=sample.fragments.len();
            let place = places
                .zip(&sample.fragments)
                .find(|(at, _)| format!("f{at}") == named);
            evidence.push(place.map(|(_, fragment)| fragment));
        }
    }
    let evidence: Option<Vec<_>> = evidence.into_iter().collect();
    let evidence = evidence.filter(|evidence| !evidence.is_empty());
    let message = "El modelo no aportó evidencia válida para el borrador. Puedes reintentar o \
                   completarlo manualmente.";
    let evidence = evidence.ok_or_else(|| ContractError::new(502, message))?;
    let source = |(row, source): &(Row, Data)| -> Result<JsValue> {
        let mut told = Data::new(Some(&row_json(row)?));
        told.assign(source.value());
        let of = |key: &str| text(row, key);
        let entity = source.string("entity_id").unwrap_or_default();
        let (version, id) = (of("version_id"), of("id"));
        let link = format!("/memory/entities/{entity}?version={version}&fragment={id}");
        told.set("href", link);
        Ok(told.into_value())
    };
    let ids: Vec<String> = evidence.iter().map(|(row, _)| text(row, "id")).collect();
    let sources = evidence.into_iter().map(source).collect::<Result<_>>()?;
    let mut draft = Data::new(Some(&JsValue::from(&answer)));
    draft.set("evidence_ids", ids);
    draft.put("sources".into(), JsValue::Array(sources));
    let coverage = json!({
        "available_sources": sample.sources,
        "sampled_sources": sample.sampled,
        "fragments": sample.fragments.len(),
    });
    draft.set("coverage", coverage);
    draft.set("model", given.usage.model);
    Ok(draft.into_value())
}

/// Links a project to its company, and creates the company when it is given. Both or nothing.
pub fn save_company(sql: &Transaction<'_>, input: &Value, actor: &str) -> Result<JsValue> {
    let id = input["project_id"].as_str().unwrap_or_default();
    let project = require_writable(sql, id, Some("project"))?;
    let message = "El proyecto cambió; recarga antes de asociar la empresa";
    let same = input["expected_updated_at"] == project.updated_at.as_str();
    check(same, message, 409)?;
    let company = match input["company_id"].as_str() {
        Some(id) => require_entity(sql, id, Some("company"))?,
        None => {
            let company = &input["company"];
            let raw = json!({
                "kind": "company",
                "title": company["title"],
                "data": { "description": company["description"] },
            });
            create(sql, Some(&raw), actor)?
        }
    };
    let query = "DELETE FROM links WHERE from_id=$1 AND type='company'";
    sql.query(query, &[id.into()])?;
    let raw = json!({ "from_id": id, "to_id": company.id, "type": "company" });
    link(sql, Some(&raw), actor)?;
    let query = "UPDATE entities SET \
                 data=jsonb_merge(data,json_object('company_id',$2)),updated_at=clock_timestamp() \
                 WHERE id=$1";
    sql.query(query, &[id.into(), company.id.as_str().into()])?;
    let told = |company| value([("company_id", company)]);
    let before = project.data.get("company_id").cloned();
    let before = told(before.unwrap_or(JsValue::Null));
    let after = told(js(company.id.as_str()));
    audit(sql, id, "company.associated", actor, before, after)?;
    Ok(value([("company", company.json()), ("project_id", js(id))]))
}
