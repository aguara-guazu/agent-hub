//! What is asked again of the sources: the rules that fill the collections, the extraction and the
//! vectors.

use std::sync::LazyLock;

use hub_contracts::error::{check, parse};
use hub_contracts::memory::{RULE_INPUT, RuleInput, id};
use hub_contracts::schema::{Schema, array, boolean, object, string};
use hub_contracts::{ContractError, schema};
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};

use crate::Scope;
use crate::ai::AiConfig;
use crate::data::{Data, js, list as param_list, new_id, object as value};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::projects::entities::{check_projects, require_entity};
use crate::projects::index;
use crate::sql::{json, jsons, one, texts};

pub static UPDATE_RULE: LazyLock<Schema> = LazyLock::new(|| {
    schema::object(vec![
        ("id", id()),
        ("collection_id", id().optional()),
        ("name", string().trim().min(1).max(200).optional()),
        ("instructions", string().trim().min(1).max(8000).optional()),
        ("project_ids", array(id()).max(100).optional()),
        ("person_id", id().nullable().optional()),
        ("enabled", boolean().optional()),
    ])
    .strict()
});
pub static REPROCESS: LazyLock<Schema> = LazyLock::new(|| {
    let force = boolean().default(false);
    object(vec![("entity_id", id().optional()), ("force", force)]).strict()
});

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Again {
    Everything {
        force: bool,
    },
    /// Only who speaks, where somebody has no email.
    Identities,
}

/// Queues the current sources, or the one of `entity`, and tells how many.
pub fn reprocess(sql: &Transaction<'_>, entity: Option<&str>, what: Again) -> Result<usize> {
    if let Some(entity) = entity {
        require_entity(sql, entity, None)?;
    }
    let rows = sql.query(
        "SELECT s.current_version_id FROM sources s JOIN entities e ON e.id=s.entity_id WHERE \
         s.status='active' AND s.current_version_id IS NOT NULL AND ($1 IS NULL OR \
         s.entity_id=$1) AND (NOT $2 OR (e.kind IN ('meeting','document') AND EXISTS(SELECT 1 \
         FROM fragments f JOIN entities p ON p.id=f.speaker_id WHERE \
         f.version_id=s.current_version_id AND NULLIF(p.data->>'email','') IS NULL AND NOT \
         COALESCE((p.data->>'manual_email') IN (1,'true'),0))))",
        &[entity.into(), Param::Bool(what == Again::Identities)],
    )?;
    for version in texts(&rows, "current_version_id") {
        let (key, asked) = match what {
            Again::Identities => ("identities", ("identity_only", js(true))),
            Again::Everything { force } => ("process", ("force", js(force))),
        };
        let payload = value([("version_id", js(version.as_str())), asked]);
        enqueue(sql, "process", payload, &format!("{key}:{version}"))?;
    }
    Ok(rows.len())
}

/// Checks what the rule names and returns its columns in the order both statements bind them.
fn checked(sql: &Transaction<'_>, id: &str, rule: &RuleInput) -> Result<[Param; 7]> {
    require_entity(sql, &rule.collection_id, Some("collection"))?;
    check_projects(sql, &rule.project_ids, true)?;
    if let Some(person) = &rule.person_id {
        require_entity(sql, person, Some("person"))?;
    }
    Ok([
        id.into(),
        rule.collection_id.as_str().into(),
        rule.name.as_str().into(),
        rule.instructions.as_str().into(),
        param_list(&rule.project_ids),
        rule.person_id.as_deref().into(),
        Param::Bool(rule.enabled),
    ])
}

fn saved(sql: &Transaction<'_>, row: Option<Row>, enabled: bool) -> Result<JsValue> {
    let row = row.ok_or_else(|| hub_store::Error::rejected("empty_returning"))?;
    if enabled {
        reprocess(sql, None, Again::Everything { force: false })?;
    }
    json(&row)
}

pub fn create(sql: &Transaction<'_>, raw: &Value) -> Result<JsValue> {
    let rule: RuleInput = parse(&RULE_INPUT, Some(raw))?;
    let columns = checked(sql, &new_id(), &rule)?;
    let row = one(
        sql,
        "INSERT INTO rules(id,collection_id,name,instructions,project_ids,person_id,enabled) \
         VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING *",
        &columns,
    )?;
    saved(sql, row, rule.enabled)
}

/// Every change is another revision, and what a revision did does not count for the next one.
pub fn update(sql: &Transaction<'_>, input: &Value) -> Result<JsValue> {
    let id = input["id"].as_str().unwrap_or_default();
    let old = one(sql, "SELECT * FROM rules WHERE id=$1", &[id.into()])?;
    let old = old.ok_or_else(|| ContractError::new(404, "Regla inexistente"))?;
    let old = Data::new(Some(&json(&old)?)).to_map();
    let mut next = json!({});
    for key in [
        "collection_id",
        "name",
        "instructions",
        "project_ids",
        "person_id",
        "enabled",
    ] {
        // A rule stops being of a person with an explicit `null`.
        let own = input.get(key);
        let kept = own.filter(|own| key == "person_id" || !own.is_null());
        let value = kept.or_else(|| old.get(key)).cloned().unwrap_or_default();
        if key != "person_id" || value.as_str().is_some_and(|id| !id.is_empty()) {
            next[key] = value;
        }
    }
    let rule: RuleInput = parse(&RULE_INPUT, Some(&next))?;
    let columns = checked(sql, id, &rule)?;
    let row = one(
        sql,
        "UPDATE rules SET collection_id=$2,name=$3,instructions=$4,project_ids=$5,person_id=$6,\
         enabled=$7,revision=revision+1,updated_at=now() WHERE id=$1 RETURNING *",
        &columns,
    )?;
    saved(sql, row, rule.enabled)
}

pub fn list(sql: &Transaction<'_>, scope: &Scope) -> Result<JsValue> {
    let (project, collection) = (scope.project("p.value"), scope.entity("r.collection_id"));
    jsons(&sql.query(
        &format!(
            "SELECT r.id,r.collection_id,r.name,r.instructions,r.person_id,r.enabled,r.revision,\
             r.created_at,r.updated_at,(SELECT json_group_array(p.value) FROM \
             json_each(r.project_ids) p WHERE {project}) AS \"project_ids:json\",(SELECT count(*) \
             FROM rule_runs rr WHERE rr.rule_id=r.id AND rr.revision=r.revision) AS \
             processed_versions FROM rules r WHERE {collection} AND \
             (json_array_length(r.project_ids)=0 OR EXISTS(SELECT 1 FROM json_each(r.project_ids) \
             p WHERE {project})) ORDER BY r.created_at DESC"
        ),
        &[],
    )?)
}

/// Queues every vector again and tells the model and how many jobs. The ones of the sources stay
/// until their replacement is there.
pub fn rebuild_embeddings(sql: &Transaction<'_>) -> Result<(String, usize)> {
    const ELIGIBLE: &str = "e.data->>'memory_state' IS NOT 'archived' AND e.data->>'merged_into' \
                            IS NULL";
    let config = AiConfig::load(sql)?;
    let message = "Habilitá y guardá el modelo de embeddings primero";
    check(config.embeddings_enabled, message, 409)?;
    let model = config.embedding_model;
    let own: [Param; 1] = [model.as_str().into()];
    sql.query(
        "UPDATE entity_embeddings SET content_hash='',created_at='1970-01-01T00:00:00.000Z' WHERE \
         model=$1",
        &own,
    )?;
    sql.query("DELETE FROM entity_index_reconcile WHERE model=$1", &own)?;
    sql.query(
        &format!(
            "INSERT INTO entity_index_generation(entity_id,generation) SELECT e.id,1 FROM \
             entities e WHERE {ELIGIBLE} ON CONFLICT(entity_id) DO UPDATE SET \
             generation=entity_index_generation.generation+1"
        ),
        &[],
    )?;
    sql.query(
        &format!(
            "INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at) SELECT \
             e.id,$1,g.generation,now() FROM entities e JOIN entity_index_generation g ON \
             g.entity_id=e.id WHERE {ELIGIBLE} ON CONFLICT(entity_id,model) DO UPDATE SET \
             generation=excluded.generation,changed_at=excluded.changed_at"
        ),
        &own,
    )?;
    let rows = sql.query(
        "SELECT current_version_id FROM sources WHERE status='active' AND current_version_id IS \
         NOT NULL",
        &[],
    )?;
    for version in texts(&rows, "current_version_id") {
        let payload = value([
            ("version_id", js(version.as_str())),
            ("index_only", js(true)),
            ("force", js(true)),
        ]);
        let key = format!("rebuild-embeddings:{version}");
        enqueue(sql, "process", payload, &key)?;
    }
    enqueue(sql, "index_entities", value([]), &index::key(&model))?;
    Ok((model, rows.len() + 1))
}
