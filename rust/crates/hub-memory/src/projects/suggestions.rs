//! The projects a model proposed for the sources that have none, and what the person answers.

use std::sync::LazyLock;

use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, boolean, object, one_of, string, variants};
use hub_js::{JsString, JsValue};
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};

use crate::Scope;
use crate::data::{Data, hash, js, object as value};
use crate::error::Result;
use crate::projects::entities::{create, link, note, require_entity};
use crate::sql::{count, jsons, one, text, texts};

pub static REVIEW: LazyLock<Schema> = LazyLock::new(|| {
    variants(
        "decision",
        vec![
            object(vec![
                ("id", id()),
                ("decision", one_of(&["assign"])),
                ("project_id", id()),
            ])
            .strict(),
            object(vec![
                ("id", id()),
                ("decision", one_of(&["create"])),
                ("allow_duplicate", boolean().default(false)),
                ("title", string().trim().min(1).max(500)),
                ("description", string().trim().max(4000).default("")),
                ("company_id", id().optional()),
            ])
            .strict(),
            object(vec![("id", id()), ("decision", one_of(&["none"]))]).strict(),
        ],
    )
});

/// What the extraction of a version depends on. The keys that are stored hold this same digest.
pub fn extraction_hash(fragments: &[Row]) -> Result<String> {
    let fragment = |row: &Row| -> Result<JsValue> {
        let speaker = row.text("speaker_id");
        Ok(value([
            ("id", js(text(row, "id"))),
            (
                "projects",
                row.json("project_ids")?.cloned().unwrap_or(JsValue::Null),
            ),
            ("speaker", js(speaker)),
        ]))
    };
    let fragments = fragments.iter().map(fragment).collect::<Result<_>>()?;
    Ok(hash(&JsValue::Array(fragments)))
}

/// A change of project alone does not extract the facts again: the key of what was extracted moves
/// to the new projects of the fragments.
fn keep_extraction_key(sql: &Transaction<'_>, entity: &str) -> Result<()> {
    let version = one(
        sql,
        "SELECT v.id,v.metadata->>'extraction_key' AS key FROM sources s JOIN versions v ON \
         v.id=s.current_version_id WHERE s.entity_id=$1",
        &[entity.into()],
    )?;
    let Some(version) = version else {
        return Ok(());
    };
    let (version, key) = (text(&version, "id"), text(&version, "key"));
    let kept = key.rfind(':').map_or(0, |at| at + 1);
    if kept == key.len() {
        return Ok(());
    }
    let fragments = sql.query(
        "SELECT f.id,f.speaker_id,(SELECT json_group_array(fp.project_id ORDER BY fp.project_id) \
         FROM fragment_projects fp WHERE fp.fragment_id=f.id) AS \"project_ids:json\" FROM \
         fragments f WHERE f.version_id=$1 ORDER BY ordinal",
        &[version.as_str().into()],
    )?;
    let next = format!("{}{}", &key[..kept], extraction_hash(&fragments)?);
    sql.query(
        "UPDATE versions SET metadata=jsonb_merge(metadata,json_object('extraction_key',$2)) \
         WHERE id=$1",
        &[version.into(), next.into()],
    )?;
    Ok(())
}

/// Links the source, and the documents and invitations of the same meeting that have no project, so
/// that the whole of it lands in one.
pub fn assign_source(
    sql: &Transaction<'_>,
    entity: &str,
    project: &str,
    actor: &str,
    data: &Value,
) -> Result<()> {
    require_entity(sql, project, Some("project"))?;
    let related = sql.query(
        "SELECT DISTINCT other.id FROM links l JOIN entities other ON other.id=CASE WHEN \
         l.from_id=$1 THEN l.to_id ELSE l.from_id END WHERE (l.from_id=$1 OR l.to_id=$1) AND \
         l.type IN ('meeting_document','calendar_event') AND other.kind IN \
         ('meeting','document','event') AND NOT EXISTS(SELECT 1 FROM links p WHERE \
         p.from_id=other.id AND p.type='project')",
        &[entity.into()],
    )?;
    let related = texts(&related, "id");
    for target in std::iter::once(entity).chain(related.iter().map(String::as_str)) {
        let mut data = data.clone();
        if target != entity {
            data["via"] = json!(entity);
        }
        let raw = json!({ "from_id": target, "to_id": project, "type": "project", "data": data });
        link(sql, Some(&raw), actor)?;
        keep_extraction_key(sql, target)?;
    }
    Ok(())
}

pub fn review(sql: &Transaction<'_>, input: &Value, actor: &str) -> Result<JsValue> {
    let field = |key: &str| input[key].as_str().unwrap_or_default();
    let (id, decision) = (field("id"), field("decision"));
    let proposal = require_entity(sql, id, Some("fact"))?;
    let is = |key: &str, value: &str| proposal.data.string(key).as_deref() == Some(value);
    let message = "La propuesta no corresponde a un proyecto";
    check(is("category", "project_match"), message, 422)?;
    let message = "La propuesta ya fue revisada";
    check(is("review_state", "pending"), message, 409)?;
    let source = proposal.data.string("source_entity_id").unwrap_or_default();
    require_entity(sql, &source, None)?;
    let project = match decision {
        "create" => {
            let mut data = json!({ "description": input["description"], "status": "discovery" });
            if !input["company_id"].is_null() {
                data["company_id"] = input["company_id"].clone();
            }
            let raw = json!({
                "kind": "project",
                "title": input["title"],
                "allow_duplicate": input["allow_duplicate"],
                "data": data,
            });
            Some(create(sql, Some(&raw), actor)?.id)
        }
        "assign" => Some(field("project_id").to_owned()),
        _ => None,
    };
    if let Some(project) = &project {
        assign_source(sql, &source, project, actor, &json!({ "proposal_id": id }))?;
    } else {
        sql.query(
            "UPDATE entities SET data=jsonb_merge(data,'{\"project_decision\":\"none\"}'),\
             updated_at=now() WHERE id=$1",
            &[source.as_str().into()],
        )?;
    }
    let state = if project.is_some() {
        "accepted"
    } else {
        "rejected"
    };
    sql.query(
        "UPDATE entities SET data=jsonb_merge(data,json_object('review_state',$2,'reviewed_by',$3,\
         'applied',$4,'project_id',$5)),updated_at=now() WHERE id=$1",
        &[
            id.into(),
            state.into(),
            actor.into(),
            decision.into(),
            project.as_deref().into(),
        ],
    )?;
    let after = value([
        ("proposal_id", js(id)),
        ("decision", js(decision)),
        ("project_id", js(project.clone())),
    ]);
    note(sql, &source, "project.reviewed", actor, after)?;
    Ok(value([
        ("reviewed", js(true)),
        ("decision", js(decision)),
        ("project_id", js(project)),
        ("source_entity_id", js(source)),
    ]))
}

/// The proposals with what is needed to decide: the source, its people and what was extracted.
pub fn list(sql: &Transaction<'_>, input: &Value, scope: &Scope) -> Result<JsValue> {
    const FACTS: &str =
        "f.data->>'category' IN ('summary','decision','commitment','finding','risk')";
    let condition = format!(
        "{} AND {} AND e.kind='fact' AND e.data->>'category'='project_match' AND \
         e.data->>'review_state'=$1",
        scope.entity("src.id"),
        scope.project("e.data->>'candidate_project_id'"),
    );
    let from = "FROM entities e JOIN entities src ON src.id=e.data->>'source_entity_id' WHERE";
    let state: Param = input["state"].as_str().into();
    let page = ["limit", "offset"].map(|key| Param::from(input[key].as_f64()));
    let [limit, offset] = page;
    let items = sql.query(
        &format!(
            "WITH page AS MATERIALIZED (SELECT e.*,src.id AS source_id,src.title AS source_title,\
             src.kind AS source_kind,src.data->>'occurred_at' AS occurred_at {from} {condition} \
             ORDER BY COALESCE(src.data->>'occurred_at',src.created_at) DESC,e.id LIMIT $2 OFFSET \
             $3) SELECT page.*,(SELECT \
             json_group_array(json_object('id',p.id,'title',p.title,'email',p.data->>'email') \
             ORDER BY p.title) FROM links l JOIN entities p ON p.id=l.to_id WHERE \
             l.from_id=page.source_id AND l.type='participant') AS \"participants:json\",(SELECT \
             json_group_array(json_object('id',f.id,'category',f.data->>'category','text',\
             f.data->>'text') ORDER BY f.created_at) FROM (SELECT f.id,f.data,f.created_at FROM \
             links d JOIN entities f ON f.id=d.from_id AND f.kind='fact' WHERE \
             d.to_id=page.source_id AND d.type='derived_from' AND {FACTS} ORDER BY f.created_at \
             LIMIT 8) f) AS \"facts:json\",(SELECT count(*) FROM links d JOIN entities f ON \
             f.id=d.from_id AND f.kind='fact' WHERE d.to_id=page.source_id AND \
             d.type='derived_from' AND {FACTS}) AS fact_count FROM page"
        ),
        &[state.clone(), limit, offset],
    )?;
    let total = format!("SELECT count(*) AS total {from} {condition}");
    let total = count(one(sql, &total, &[state])?.as_ref(), "total");
    let mut answer = Data::default();
    answer.put(JsString::from("items"), jsons(&items)?);
    answer.put(JsString::from("total"), JsValue::Number(total));
    answer.set("limit", input["limit"].clone());
    answer.set("offset", input["offset"].clone());
    Ok(answer.into_value())
}
