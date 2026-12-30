//! What is left to do in a project: the mirror of Jira and what the agents write down.

pub mod jira;
pub mod stats;

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, any, array, number, object, one_of, string};
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};

use crate::data::{js, list as texts, new_id, object as value};
use crate::error::Result;
use crate::module::{JobFailure, Scope};
use crate::projects::entities::{check_evidence, require_entity, require_writable};
use crate::projects::tasks::jira::Jira;
use crate::sql::{count, json as row_json, jsons, one, text};
use crate::store::Store;

const OPEN: [&str; 3] = ["todo", "in_progress", "blocked"];
/// What a task of Jira takes from there.
const FROM_JIRA: [&str; 4] = ["title", "description", "status", "origin"];

fn status() -> Schema {
    one_of(&["todo", "in_progress", "blocked", "done", "dropped"])
}

pub static LIST: LazyLock<Schema> = LazyLock::new(|| {
    let statuses = &["todo", "in_progress", "blocked", "done", "dropped", "open"];
    object(vec![
        ("project_id", id().optional()),
        ("kind", one_of(&["jira", "pending"]).optional()),
        ("status", one_of(statuses).optional()),
        ("query", string().trim().max(500).optional()),
        ("limit", number().int().min(1).max(200).default(50)),
        ("offset", number().int().min(0).default(0)),
    ])
    .strict()
});
pub static SAVE: LazyLock<Schema> = LazyLock::new(|| {
    let change = object(vec![
        ("transition", string().trim().min(1).max(200).optional()),
        ("comment", string().trim().min(1).max(8000).optional()),
    ]);
    let origins = one_of(&["agent", "meeting", "note", "code", "manual"]);
    object(vec![
        ("id", id().optional()),
        ("project_id", id().nullable().optional()),
        ("title", string().trim().min(1).max(500).optional()),
        ("description", string().max(8000).optional()),
        ("status", status().optional()),
        ("origin", origins.optional()),
        ("code_ref", string().trim().max(1000).nullable().optional()),
        ("source_entity_id", id().nullable().optional()),
        ("evidence_ids", array(id()).max(50).optional()),
        ("note", string().trim().min(1).max(2000).optional()),
        ("jira", change.strict().optional()),
    ])
    .strict()
});
pub static SYNC: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id().optional()),
        ("issues", array(any()).max(500).optional()),
        ("site_url", string().url().optional()),
        ("source", one_of(&["agent", "mcp_mirror"]).default("agent")),
    ])
    .strict()
});
pub static STATS: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id().optional()),
        ("weeks", number().int().min(2).max(52).default(12)),
    ])
    .strict()
});

fn record_event(
    sql: &Transaction<'_>,
    task: &str,
    action: &str,
    actor: &str,
    before: Option<&str>,
    after: Option<&str>,
    detail: Value,
) -> Result<()> {
    let query = "INSERT INTO task_events(task_id,action,actor,status_before,status_after,detail) \
                 VALUES($1,$2,$3,$4,$5,$6)";
    let detail = Param::Json(JsValue::from(&detail));
    let params = [
        task.into(),
        action.into(),
        actor.into(),
        before.into(),
        after.into(),
        detail,
    ];
    sql.query(query, &params)?;
    Ok(())
}

fn require_task(sql: &Transaction<'_>, id: &str) -> Result<Row> {
    let task = one(sql, "SELECT * FROM tasks WHERE id=$1", &[id.into()])?;
    Ok(task.ok_or_else(|| ContractError::new(404, "Tarea inexistente"))?)
}

/// Refuses what cannot be changed. The task, when it is one of Jira with a change for it.
fn allowed(sql: &Transaction<'_>, input: &Value) -> Result<Option<Row>> {
    if let Some(project) = input["project_id"].as_str() {
        require_writable(sql, project, Some("project"))?;
    }
    if let Some(source) = input["source_entity_id"].as_str() {
        require_writable(sql, source, None)?;
    }
    let Some(id) = input["id"].as_str() else {
        return Ok(None);
    };
    let task = require_task(sql, id)?;
    if let Some(project) = task.text("project_id") {
        require_writable(sql, project, Some("project"))?;
    }
    let change = input.get("jira").is_some();
    if task.text("kind") != Some("jira") {
        let message = "Los pendientes internos no existen en Jira";
        check(!change, message, 422)?;
        return Ok(None);
    }
    let message = format!(
        "El título y el estado de {} vienen de Jira: cámbialos en Jira (jira.transition) y la \
         tarea se actualiza sola",
        text(&task, "external_key")
    );
    let own = FROM_JIRA.iter().all(|field| input.get(field).is_none());
    check(own, &message, 409)?;
    Ok(change.then_some(task))
}

fn create(sql: &Transaction<'_>, input: &Value, actor: &str) -> Result<Row> {
    let field = |key: &str| input[key].as_str();
    check(
        field("title").is_some(),
        "Indica el título del pendiente",
        422,
    )?;
    let status = field("status").unwrap_or("todo");
    let task = one(
        sql,
        "INSERT INTO tasks(id,project_id,kind,title,description,status,origin,code_ref,\
         source_entity_id,created_by,updated_by,closed_at) VALUES($1,$2,'pending',$3,$4,$5,$6,$7,\
         $8,$9,$9,CASE WHEN $5 IN ('done','dropped') THEN now() END) RETURNING *",
        &[
            new_id().into(),
            field("project_id").into(),
            field("title").into(),
            field("description").unwrap_or_default().into(),
            status.into(),
            field("origin").unwrap_or("manual").into(),
            field("code_ref").into(),
            field("source_entity_id").into(),
            actor.into(),
        ],
    )?;
    let task = task.ok_or_else(ContractError::internal)?;
    let id = text(&task, "id");
    record_event(sql, &id, "created", actor, None, Some(status), noted(input))?;
    Ok(task)
}

fn noted(input: &Value) -> Value {
    match input["note"].as_str() {
        Some(note) => json!({ "note": note }),
        None => json!({}),
    }
}

fn change(sql: &Transaction<'_>, id: &str, input: &Value, actor: &str) -> Result<Row> {
    let field = |key: &str| Param::from(input[key].as_str());
    let given = |key: &str| Param::from(input.get(key).is_some());
    let before = require_task(sql, id)?;
    if let Some(project) = before.text("project_id") {
        require_writable(sql, project, Some("project"))?;
    }
    let was = text(&before, "status");
    let status = input["status"].as_str().unwrap_or(&was);
    let task = one(
        sql,
        "UPDATE tasks SET project_id=CASE WHEN $2 THEN $3 ELSE project_id END,\
         title=COALESCE($4,title),description=COALESCE($5,description),status=$6,\
         origin=COALESCE($7,origin),code_ref=CASE WHEN $8 THEN $9 ELSE code_ref END,\
         source_entity_id=CASE WHEN $10 THEN $11 ELSE source_entity_id END,updated_by=$12,\
         updated_at=now(),closed_at=CASE WHEN $6 IN ('done','dropped') THEN \
         COALESCE(closed_at,now()) ELSE NULL END WHERE id=$1 RETURNING *",
        &[
            id.into(),
            given("project_id"),
            field("project_id"),
            field("title"),
            field("description"),
            status.into(),
            field("origin"),
            given("code_ref"),
            field("code_ref"),
            given("source_entity_id"),
            field("source_entity_id"),
            actor.into(),
        ],
    )?;
    let action = if was != status {
        "status"
    } else if input["note"].is_string() {
        "note"
    } else {
        "updated"
    };
    // A task of Jira without a note only passed by here to change over there.
    if action != "updated" || before.text("kind") == Some("pending") {
        let (was, status) = (Some(was.as_str()), Some(status));
        record_event(sql, id, action, actor, was, status, noted(input))?;
    }
    Ok(task.ok_or_else(ContractError::internal)?)
}

/// Creates a pending task or changes one. What a task of Jira takes from there is changed there.
pub async fn save(
    store: &Store,
    jira: &Jira,
    input: Value,
    actor: String,
) -> Result<JsValue, JobFailure> {
    let asked = input.clone();
    let there = store.read(move |sql| allowed(sql, &asked)).await?;
    if let Some(task) = there {
        jira::push(store, jira, &task, &input["jira"], &actor).await?;
    }
    let work = move |sql: &Transaction<'_>| {
        if let Some(project) = input["project_id"].as_str() {
            require_writable(sql, project, Some("project"))?;
        }
        let task = match input["id"].as_str() {
            Some(id) => change(sql, id, &input, &actor)?,
            None => create(sql, &input, &actor)?,
        };
        let evidence = input["evidence_ids"].as_array().into_iter().flatten();
        let evidence = evidence.filter_map(Value::as_str).map(str::to_owned);
        let evidence: Vec<String> = evidence.collect();
        check_evidence(sql, &evidence)?;
        for fragment in evidence {
            let query = "INSERT INTO task_evidence VALUES($1,$2) ON CONFLICT DO NOTHING";
            sql.query(query, &[text(&task, "id").into(), fragment.into()])?;
        }
        row_json(&task)
    };
    Ok(store.change(work).await?)
}

pub fn list(sql: &Transaction<'_>, input: &Value, scope: &Scope) -> Result<JsValue> {
    let project = input["project_id"].as_str();
    if let Some(project) = project {
        require_entity(sql, project, Some("project"))?;
    }
    let statuses = match input["status"].as_str() {
        Some("open") => texts(OPEN),
        Some(status) => texts([status]),
        None => Param::Null,
    };
    let mut params = vec![
        project.into(),
        input["kind"].as_str().into(),
        statuses,
        input["query"].as_str().unwrap_or_default().into(),
    ];
    let visible = scope.project("t.project_id");
    let filter = format!(
        "{visible} AND ($1 IS NULL OR t.project_id=$1) AND ($2 IS NULL OR t.kind=$2) AND ($3 IS \
         NULL OR t.status IN (SELECT value FROM json_each($3))) AND ($4='' OR \
         ilike(t.title,'%'||$4||'%') OR ilike(t.external_key,$4||'%') OR \
         ilike(t.description,'%'||$4||'%'))"
    );
    let query = format!("SELECT count(*) AS total FROM tasks t WHERE {filter}");
    let total = count(one(sql, &query, &params)?.as_ref(), "total");
    params.extend(["limit", "offset"].map(|key| Param::from(input[key].as_f64())));
    let query = format!(
        "SELECT t.*,p.title AS project_title,src.title AS source_title,(SELECT count(*) FROM \
         task_evidence te WHERE te.task_id=t.id) AS evidence_count,(SELECT \
         json_object('action',ev.action,'actor',ev.actor,'detail',json(ev.detail),'created_at',\
         ev.created_at) FROM task_events ev WHERE ev.task_id=t.id ORDER BY ev.id DESC LIMIT 1) AS \
         \"last_event:json\" FROM tasks t LEFT JOIN entities p ON p.id=t.project_id LEFT JOIN \
         entities src ON src.id=t.source_entity_id WHERE {filter} ORDER BY CASE t.status WHEN \
         'in_progress' THEN 0 WHEN 'blocked' THEN 1 WHEN 'todo' THEN 2 ELSE 3 END,t.updated_at \
         DESC,t.id LIMIT $5 OFFSET $6"
    );
    let items = sql.query(&query, &params)?;
    let query = format!(
        "SELECT kind,status,count(*) AS count FROM tasks t WHERE {visible} AND ($1 IS NULL OR \
         t.project_id=$1) GROUP BY kind,status"
    );
    let counts = sql.query(&query, &[project.into()])?;
    Ok(value([
        ("items", jsons(&items)?),
        ("total", js(total)),
        ("limit", js(input["limit"].as_f64())),
        ("offset", js(input["offset"].as_f64())),
        ("counts", jsons(&counts)?),
    ]))
}

pub fn detail(sql: &Transaction<'_>, id: &str) -> Result<JsValue> {
    let own = [id.into()];
    let task = one(
        sql,
        "SELECT t.*,p.title AS project_title FROM tasks t LEFT JOIN entities p ON \
         p.id=t.project_id WHERE t.id=$1",
        &own,
    )?;
    let task = task.ok_or_else(|| ContractError::new(404, "Tarea inexistente"))?;
    let rows = |query: &str| jsons(&sql.query(query, &own)?);
    Ok(value([
        ("task", row_json(&task)?),
        (
            "events",
            rows("SELECT * FROM task_events WHERE task_id=$1 ORDER BY id DESC LIMIT 100")?,
        ),
        (
            "evidence",
            rows(
                "SELECT f.id,f.text,f.version_id,s.entity_id,e.title FROM task_evidence te JOIN \
                 fragments f ON f.id=te.fragment_id JOIN versions v ON v.id=f.version_id JOIN \
                 sources s ON s.id=v.source_id JOIN entities e ON e.id=s.entity_id WHERE \
                 te.task_id=$1 ORDER BY f.ordinal",
            )?,
        ),
        (
            "notes",
            rows("SELECT * FROM agent_notes WHERE task_id=$1 ORDER BY updated_at DESC LIMIT 30")?,
        ),
    ]))
}
