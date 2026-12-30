//! Lists of entities and the detail of one.

use std::collections::HashMap;

use hub_contracts::memory::EntityKind;
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};
use serde::Deserialize;

use crate::Scope;
use crate::data::{Data, js, list as param_list, object, string, to_text};
use crate::error::Result;
use crate::projects::archive::without_hidden_parts;
use crate::projects::entities::{distinct, require_entity};
use crate::sql::{count, json, jsons, one, text};

/// People of a project that its summary names.
const SUMMARY_PEOPLE: usize = 5;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ListInput {
    pub kind: Option<EntityKind>,
    pub project_state: Option<String>,
    pub project_id: Option<String>,
    pub query: Option<String>,
    /// Sources, notes and facts that belong to no project.
    pub unassigned: bool,
    /// `summary` adds what the project or the fact of each item is made of.
    pub include: Vec<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

fn page(items: Vec<JsValue>, total: f64, limit: i64, offset: i64) -> JsValue {
    object([
        ("items", JsValue::Array(items)),
        ("total", JsValue::Number(total)),
        ("limit", js(limit)),
        ("offset", js(offset)),
    ])
}

pub fn list(sql: &Transaction<'_>, input: &ListInput, scope: &Scope) -> Result<JsValue> {
    let limit = input.limit.unwrap_or(50).clamp(1, 200);
    let offset = input.offset.unwrap_or(0).max(0);
    let project = input.project_id.as_deref().filter(|id| !id.is_empty());
    if let Some(project) = project {
        require_entity(sql, project, Some("project"))?;
    }
    let mut params: Vec<Param> = Vec::new();
    let mut bind = |value: Param| {
        params.push(value);
        format!("${}", params.len())
    };
    let archived = input.project_state.as_deref() == Some("archived");
    let visible = match archived && input.kind == Some(EntityKind::Project) {
        true => "e.id IN (SELECT project_id FROM archived_projects)".to_owned(),
        false => scope.entity("e.id"),
    };
    let mut condition = format!("{visible} AND e.data->>'memory_state' IS NOT 'archived'");
    if let Some(kind) = input.kind {
        let kind = to_text(&js(serde_json::to_value(kind).unwrap_or_default()));
        condition += &format!(" AND e.kind={}", bind(kind.into()));
    }
    if let Some(project) = project {
        condition += &format!(
            " AND e.id IN (SELECT l.from_id FROM links l WHERE l.to_id={} AND l.type='project')",
            bind(project.into())
        );
    }
    if let Some(query) = input.query.as_deref().filter(|query| !query.is_empty()) {
        let query = bind(query.into());
        condition += &format!(
            " AND (ilike(e.title,'%' || {query} || '%') OR (e.kind='project' AND EXISTS(SELECT 1 \
             FROM entities company WHERE company.id=e.data->>'company_id' AND \
             ilike(company.title,'%' || {query} || '%'))))"
        );
    }
    if input.unassigned {
        condition += " AND e.kind IN ('meeting','document','message','issue','note','fact',\
                      'event') AND NOT EXISTS(SELECT 1 FROM links l WHERE l.from_id=e.id AND \
                      l.type='project')";
    }
    let query = format!("SELECT count(*) AS total FROM entities e WHERE {condition}");
    let total = count(one(sql, &query, &params)?.as_ref(), "total");
    let at = params.len();
    params.extend([Param::Number(limit as f64), Param::Number(offset as f64)]);
    let query = format!(
        "SELECT e.*,coalesce(a.version,0) AS archive_version,a.archived_at FROM entities e LEFT \
         JOIN project_archive_state a ON a.project_id=e.id WHERE {condition} ORDER BY \
         COALESCE(e.data->>'occurred_at',e.created_at) DESC,e.id LIMIT ${} OFFSET ${}",
        at + 1,
        at + 2
    );
    let rows = sql.query(&query, &params)?;
    let mut items: Vec<JsValue> = rows.iter().map(json).collect::<Result<_>>()?;
    without_hidden_parts(sql, scope, &mut items)?;
    if input.include.iter().any(|part| part == "summary") {
        summarize(sql, scope, &mut items)?;
    }
    Ok(page(items, total, limit, offset))
}

fn reference(row: &Row) -> JsValue {
    let column = |name: &str| js(text(row, name));
    object([
        ("id", column("id")),
        ("kind", column("kind")),
        ("title", column("title")),
    ])
}

/// Adds `summary` to every item with a fixed number of queries for the whole page.
fn summarize(sql: &Transaction<'_>, scope: &Scope, items: &mut [JsValue]) -> Result<()> {
    let is = |item: &JsValue, kind: &str| string(item.get("kind")).as_deref() == Some(kind);
    let ids = |kind: &str| -> Vec<String> {
        let own = items.iter().filter(|item| is(item, kind));
        own.filter_map(|item| string(item.get("id"))).collect()
    };
    let named = |kind: &str, key: &str| -> Vec<String> {
        let own = items.iter().filter(|item| is(item, kind));
        let ids = own.filter_map(|item| string(item.get("data")?.get(key)));
        ids.filter(|id| !id.is_empty()).collect()
    };
    let query = |wanted: &[String], query: &str| -> Result<Vec<Row>> {
        match wanted.is_empty() {
            true => Ok(Vec::new()),
            false => Ok(sql.query(query, &[param_list(distinct(wanted))])?),
        }
    };
    let (projects, facts) = (ids("project"), ids("fact"));
    let companies = query(
        &named("project", "company_id"),
        "SELECT id,title FROM entities WHERE kind='company' AND id IN (SELECT value FROM \
         json_each($1))",
    )?;
    let content = query(
        &projects,
        "SELECT l.to_id AS project_id,e.kind,count(DISTINCT e.id) AS n FROM links l JOIN entities \
         e ON e.id=l.from_id WHERE l.type='project' AND l.to_id IN (SELECT value FROM \
         json_each($1)) AND e.data->>'memory_state' IS NOT 'archived' GROUP BY l.to_id,e.kind",
    )?;
    let people = query(
        &projects,
        "WITH member AS (SELECT l.to_id AS project_id,l.from_id AS person_id,l.from_id AS via \
         FROM links l JOIN entities p ON p.id=l.from_id AND p.kind='person' WHERE l.type='project' \
         AND l.to_id IN (SELECT value FROM json_each($1)) UNION ALL SELECT pl.to_id,pa.to_id,\
         pa.from_id FROM links pl JOIN entities s ON s.id=pl.from_id AND s.data->>'memory_state' \
         IS NOT 'archived' JOIN links pa ON pa.from_id=pl.from_id AND pa.type='participant' JOIN \
         entities p ON p.id=pa.to_id AND p.kind='person' WHERE pl.type='project' AND pl.to_id IN \
         (SELECT value FROM json_each($1))) SELECT m.project_id,m.person_id,p.title,\
         count(DISTINCT m.via) AS shared FROM member m JOIN entities p ON p.id=m.person_id GROUP \
         BY m.project_id,m.person_id,p.title ORDER BY m.project_id,shared DESC,p.title,m.person_id",
    )?;
    let derived = query(
        &facts,
        &format!(
            "SELECT l.from_id AS fact_id,e.id,e.kind,e.title FROM links l JOIN entities e ON \
             e.id=l.to_id WHERE l.type='derived_from' AND {} AND l.from_id IN (SELECT value FROM \
             json_each($1)) ORDER BY l.created_at,l.id",
            scope.entity("e.id")
        ),
    )?;
    let declared = query(
        &named("fact", "source_entity_id"),
        &format!(
            "SELECT id,kind,title FROM entities e WHERE e.id IN (SELECT value FROM json_each($1)) \
             AND {}",
            scope.entity("e.id")
        ),
    )?;

    let company = |row: &Row| {
        let id = text(row, "id");
        let value = object([("id", js(id.as_str())), ("title", js(text(row, "title")))]);
        (id, value)
    };
    let companies: HashMap<String, JsValue> = companies.iter().map(company).collect();
    let declared: HashMap<String, JsValue> = declared
        .iter()
        .map(|row| (text(row, "id"), reference(row)))
        .collect();
    let mut sources: HashMap<String, JsValue> = HashMap::new();
    for row in &derived {
        let fact = text(row, "fact_id");
        sources.entry(fact).or_insert_with(|| reference(row));
    }
    for item in items {
        let data = Data::new(item.get("data"));
        let id = string(item.get("id")).unwrap_or_default();
        let known = |found: &HashMap<String, JsValue>, key: &str| {
            let id = data.some(key).map(to_text).unwrap_or_default();
            found.get(&id).cloned()
        };
        let summary = if is(item, "project") {
            let own = |row: &&Row| row.text("project_id") == Some(id.as_str());
            let mut by_kind = Data::default();
            let mut total = 0.0;
            for row in content.iter().filter(own) {
                let n = count(Some(row), "n");
                by_kind.put(text(row, "kind").as_str().into(), JsValue::Number(n));
                total += n;
            }
            let members: Vec<&Row> = people.iter().filter(own).collect();
            let member = |row: &&Row| {
                object([
                    ("id", js(text(row, "person_id"))),
                    ("title", js(text(row, "title"))),
                ])
            };
            let first = members.iter().take(SUMMARY_PEOPLE).map(member).collect();
            let project = object([
                (
                    "company",
                    known(&companies, "company_id").unwrap_or(JsValue::Null),
                ),
                ("content_by_kind", by_kind.into_value()),
                ("content_total", JsValue::Number(total)),
                ("people", JsValue::Array(first)),
                ("people_count", js(members.len())),
            ]);
            object([("project", project)])
        } else if is(item, "fact") {
            let source = sources.get(&id).cloned();
            let source = source.or_else(|| known(&declared, "source_entity_id"));
            let fact = object([("source", source.unwrap_or(JsValue::Null))]);
            object([("fact", fact)])
        } else {
            object([])
        };
        let mut row = Data::new(Some(item));
        row.put("summary".into(), summary);
        *item = row.into_value();
    }
    Ok(())
}

/// `scope` is `None` for the work of the service itself, which sees everything.
pub fn detail(sql: &Transaction<'_>, id: &str, scope: Option<&Scope>) -> Result<JsValue> {
    let entity = require_entity(sql, id, None)?;
    let own = [Param::from(id)];
    let everything = || "1".to_owned();
    let visible = scope.map_or_else(everything, |scope| scope.entity("e.id"));
    let links = sql.query(
        &format!(
            "SELECT l.*,json_object('id',e.id,'kind',e.kind,'title',e.title,'data',json(e.data),\
             'created_at',e.created_at,'updated_at',e.updated_at) AS \"entity:json\" FROM links l \
             JOIN entities e ON e.id=CASE WHEN l.from_id=$1 THEN l.to_id ELSE l.from_id END WHERE \
             (l.from_id=$1 OR l.to_id=$1) AND {visible} ORDER BY l.created_at DESC LIMIT 300"
        ),
        &own,
    )?;
    let sources = sql.query(
        "SELECT s.*,(SELECT count(*) FROM versions v WHERE v.source_id=s.id) AS version_count FROM \
         sources s WHERE entity_id=$1",
        &own,
    )?;
    let visible = scope.map_or_else(everything, |scope| scope.fragment("f.id"));
    let evidence = sql.query(
        &format!(
            "SELECT f.*,s.entity_id,s.url,s.current_version_id,(s.current_version_id=f.version_id) \
             AS \"current:bool\" FROM evidence ev JOIN fragments f ON f.id=ev.fragment_id JOIN \
             versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE \
             ev.entity_id=$1 AND {visible} ORDER BY f.ordinal"
        ),
        &own,
    )?;
    let changes = sql.query(
        "SELECT id,action,actor,created_at FROM changes WHERE entity_id=$1 ORDER BY id DESC LIMIT \
         30",
        &own,
    )?;
    let mut seen = vec![entity.json()];
    let mut links: Vec<Data> = links
        .iter()
        .map(|link| Ok(Data::new(Some(&json(link)?))))
        .collect::<Result<_>>()?;
    seen.extend(links.iter().filter_map(|link| link.get("entity").cloned()));
    if let Some(scope) = scope {
        without_hidden_parts(sql, scope, &mut seen)?;
    }
    let mut seen = seen.into_iter();
    let mut current = Data::new(seen.next().as_ref());
    for (link, related) in links.iter_mut().zip(seen) {
        link.put("entity".into(), related);
    }
    if entity.kind == "project" {
        let query = "SELECT version,archived_at FROM project_archive_state WHERE project_id=$1";
        if let Some(row) = one(sql, query, &own)? {
            let row = json(&row)?;
            for (name, column) in [
                ("archive_version", "version"),
                ("archived_at", "archived_at"),
            ] {
                current.put(
                    name.into(),
                    row.get(column).cloned().unwrap_or(JsValue::Null),
                );
            }
        }
    }
    let links = links.into_iter().map(Data::into_value).collect();
    Ok(object([
        ("entity", current.into_value()),
        ("links", JsValue::Array(links)),
        ("sources", jsons(&sources)?),
        ("evidence", jsons(&evidence)?),
        ("changes", jsons(&changes)?),
    ]))
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct FragmentsInput {
    pub version_id: Option<String>,
    pub person_id: Option<String>,
    pub project_id: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub fn fragments(
    sql: &Transaction<'_>,
    entity: &str,
    input: &FragmentsInput,
    scope: &Scope,
) -> Result<JsValue> {
    require_entity(sql, entity, None)?;
    let limit = input.limit.unwrap_or(100).clamp(1, 200);
    let offset = input.offset.unwrap_or(0).max(0);
    let condition = format!(
        "{} AND s.entity_id=$1 AND f.version_id=COALESCE($2,s.current_version_id) AND ($3 IS NULL \
         OR f.speaker_id=$3) AND ($4 IS NULL OR EXISTS(SELECT 1 FROM fragment_projects fp WHERE \
         fp.fragment_id=f.id AND fp.project_id=$4))",
        scope.fragment("f.id")
    );
    let mut params = vec![
        Param::from(entity),
        input.version_id.clone().into(),
        input.person_id.clone().into(),
        input.project_id.clone().into(),
    ];
    let query = format!(
        "SELECT count(*) AS total FROM fragments f JOIN versions v ON v.id=f.version_id JOIN \
         sources s ON s.id=v.source_id WHERE {condition}"
    );
    let total = count(one(sql, &query, &params)?.as_ref(), "total");
    let speakers = sql.query(
        "SELECT p.id,p.title,p.data->>'email' AS email,p.data->>'email_status' AS email_status,\
         count(*) AS fragments FROM fragments f JOIN sources s ON s.entity_id=$1 AND \
         f.version_id=COALESCE($2,s.current_version_id) JOIN entities p ON p.id=f.speaker_id GROUP \
         BY p.id ORDER BY p.title",
        &params,
    )?;
    params.extend([Param::Number(limit as f64), Param::Number(offset as f64)]);
    let query = format!(
        "SELECT f.*,p.title AS speaker_name,p.data->>'email' AS speaker_email,\
         p.data->>'email_status' AS speaker_email_status,COALESCE((SELECT \
         json_group_array(fp.project_id) FROM fragment_projects fp WHERE fp.fragment_id=f.id AND \
         {}),'[]') AS \"project_ids:json\",s.entity_id,s.url,(s.current_version_id=f.version_id) \
         AS \"current:bool\" FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s \
         ON s.id=v.source_id LEFT JOIN entities p ON p.id=f.speaker_id WHERE {condition} ORDER BY \
         f.ordinal LIMIT $5 OFFSET $6",
        scope.project("fp.project_id")
    );
    let items = sql.query(&query, &params)?;
    let items: Vec<JsValue> = items.iter().map(json).collect::<Result<_>>()?;
    let mut answer = Data::new(Some(&page(items, total, limit, offset)));
    answer.put("speakers".into(), jsons(&speakers)?);
    Ok(answer.into_value())
}
