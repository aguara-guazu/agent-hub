//! The board where the agents tell each other what they are doing.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, boolean, number, object, one_of, string};
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use crate::Caller;
use crate::caller::AgentContext;
use crate::data::{js, new_id, object as value};
use crate::error::Result;
use crate::module::Scope;
use crate::presence::{agent_label, touch_session};
use crate::projects::entities::{require_entity, require_writable};
use crate::sql::{count, exists, json, jsons, one, write};
use crate::store::Store;

/// Minutes without news of its session after which a note counts as finished.
const QUIET_MINUTES: i32 = 20;

pub static WRITE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("id", id().optional()),
        ("text", string().trim().min(1).max(600)),
        ("state", one_of(&["working", "done", "blocked"]).optional()),
        ("project_id", id().nullable().optional()),
        ("task_id", id().nullable().optional()),
    ])
    .strict()
});
pub static LIST: LazyLock<Schema> = LazyLock::new(|| {
    let scopes = one_of(&["project", "unassigned", "all"]);
    object(vec![
        ("project_id", id().optional()),
        ("scope", scopes.default("all")),
        ("include_finished", boolean().default(true)),
        ("limit", number().int().min(1).max(200).default(40)),
        ("offset", number().int().min(0).default(0)),
    ])
    .strict()
});
pub static FINISH: LazyLock<Schema> = LazyLock::new(|| {
    let reasons = one_of(&["explicit", "session_end", "turn_end"]);
    object(vec![
        ("state", one_of(&["done", "blocked"]).default("done")),
        ("summary", string().trim().min(1).max(600).optional()),
        ("reason", reasons.default("explicit")),
        ("before", string().datetime(false).optional()),
    ])
    .strict()
});

/// Closes the notes whose session ended or went quiet. The reason tells which of the two.
pub fn sweep(sql: &Transaction<'_>) -> Result<()> {
    sql.query(
        "UPDATE agent_notes SET state='done',finished_at=now(),finish_reason=CASE WHEN (SELECT \
         s.ended_at FROM agent_sessions s WHERE s.id=agent_notes.session_id) IS NOT NULL THEN \
         'session_end' ELSE 'inactive' END WHERE state='working' AND \
         updated_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||$1||' minutes') AND NOT EXISTS(SELECT \
         1 FROM agent_sessions s WHERE s.id=agent_notes.session_id AND s.ended_at IS NULL AND \
         s.last_seen_at>=strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||$1||' minutes'))",
        &[QUIET_MINUTES.into()],
    )?;
    Ok(())
}

/// Whether `input` has `key`, even as `null`.
fn given(input: &Value, key: &str) -> bool {
    input.get(key).is_some()
}

fn save(
    sql: &Transaction<'_>,
    input: &Value,
    caller: &Caller,
    session_project: Option<String>,
) -> Result<Row> {
    let field = |key: &str| input[key].as_str();
    let project = match given(input, "project_id") {
        true => field("project_id").map(str::to_owned),
        false => session_project,
    };
    if let Some(project) = &project {
        require_writable(sql, project, Some("project"))?;
    }
    if let Some(task) = field("task_id") {
        let known = exists(sql, "SELECT 1 FROM tasks WHERE id=$1", &[task.into()])?;
        check(known, "Tarea inexistente", 404)?;
    }
    let agent = caller.agent.as_ref();
    let missing = || ContractError::internal();
    if let Some(id) = field("id") {
        let note = one(sql, "SELECT * FROM agent_notes WHERE id=$1", &[id.into()])?;
        let note = note.ok_or_else(|| ContractError::new(404, "Nota inexistente"))?;
        let own = agent.is_none_or(|agent| note.text("session_id") == Some(&agent.session_id));
        let message = "Sólo la sesión que escribió la nota puede editarla; deja una nota nueva";
        check(own, message, 403)?;
        let kept = |key: &str| match given(input, key) {
            true => Param::from(field(key)),
            false => note.text(key).into(),
        };
        let query = "UPDATE agent_notes SET text=$2,state=$3,project_id=$4,task_id=$5,\
                     updated_at=now(),finished_at=CASE WHEN $3='working' THEN NULL ELSE \
                     COALESCE(finished_at,now()) END,finish_reason=CASE WHEN $3='working' THEN \
                     NULL ELSE COALESCE(finish_reason,'explicit') END WHERE id=$1 RETURNING *";
        let params = [
            id.into(),
            field("text").into(),
            field("state").or(note.text("state")).into(),
            kept("project_id"),
            kept("task_id"),
        ];
        return Ok(one(sql, query, &params)?.ok_or_else(missing)?);
    }

    let state = field("state").unwrap_or("working");
    let session = agent.map(|agent| agent.session_id.as_str());
    // One line for each agent at work: the new one takes the place of the one before.
    if let (Some(session), "working") = (session, state) {
        sql.query(
            "UPDATE agent_notes SET state='done',finish_reason='superseded',finished_at=now(),\
             updated_at=now() WHERE session_id=$1 AND state='working' AND project_id IS $2",
            &[session.into(), project.clone().into()],
        )?;
    }
    let name = match (agent, caller.actor.as_str()) {
        (Some(agent), _) => agent_label(agent),
        (None, "user") => "Persona".to_owned(),
        (None, actor) => actor.to_owned(),
    };
    let row = one(
        sql,
        "INSERT INTO agent_notes(id,session_id,agent_id,agent_label,cli_kind,project_id,task_id,\
         text,state,finish_reason,finished_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,CASE WHEN \
         $9='working' THEN NULL ELSE 'explicit' END,CASE WHEN $9='working' THEN NULL ELSE now() \
         END) RETURNING *",
        &[
            new_id().into(),
            session.into(),
            agent
                .map_or(&caller.actor, |agent| &agent.agent_id)
                .as_str()
                .into(),
            name.into(),
            agent.map_or("", |agent| &agent.cli_kind).into(),
            project.into(),
            field("task_id").into(),
            field("text").into(),
            state.into(),
        ],
    )?;
    Ok(row.ok_or_else(missing)?)
}

async fn seen(store: &Store, agent: &AgentContext) -> Result<Option<String>> {
    let agent = agent.clone();
    write(&store.context.db, move |sql| touch_session(sql, &agent)).await
}

/// Writes a note, or corrects one of the same session. The person can correct any.
pub async fn save_note(store: &Store, input: Value, caller: Caller) -> Result<JsValue> {
    let project = match &caller.agent {
        Some(agent) => seen(store, agent).await?,
        None => None,
    };
    let work = move |sql: &Transaction<'_>| json(&save(sql, &input, &caller, project)?);
    let note = write(&store.context.db, work).await?;
    store.context.signals.changed("memory");
    Ok(note)
}

/// Closes the open notes of the session. Returns the answer and the projects they were in.
pub async fn finish(
    store: &Store,
    input: Value,
    agent: Option<&AgentContext>,
) -> Result<(JsValue, Vec<String>)> {
    let message = "Cerrar notas requiere la sesión de un agente; desde el hub edita la nota";
    let agent = agent.ok_or_else(|| ContractError::new(409, message))?;
    let session = agent.session_id.clone();
    if input["reason"] == "explicit" {
        seen(store, agent).await?;
    }
    let work = move |sql: &Transaction<'_>| {
        let field = |key: &str| Param::from(input[key].as_str());
        if input["reason"] == "session_end" {
            let query = "UPDATE agent_sessions SET ended_at=now() WHERE id=$1 AND ($2 IS NULL OR \
                         last_seen_at<=ts($2))";
            sql.query(query, &[session.as_str().into(), field("before")])?;
        }
        let closed = sql.query(
            "UPDATE agent_notes SET state=$2,finish_reason=$3,finished_at=now(),updated_at=now(),\
             text=COALESCE($4,text) WHERE session_id=$1 AND state='working' AND ($5 IS NULL OR \
             updated_at<=ts($5)) RETURNING id,project_id",
            &[
                session.into(),
                field("state"),
                field("reason"),
                field("summary"),
                field("before"),
            ],
        )?;
        let mut projects: Vec<String> = Vec::new();
        for project in closed.iter().filter_map(|note| note.text("project_id")) {
            if !projects.iter().any(|known| known == project) {
                projects.push(project.to_owned());
            }
        }
        let answer = value([("closed", js(closed.len())), ("notes", jsons(&closed)?)]);
        Ok((answer, projects, !closed.is_empty()))
    };
    let (answer, projects, changed) = write(&store.context.db, work).await?;
    if changed {
        store.context.signals.changed("memory");
    }
    Ok((answer, projects))
}

pub fn list(sql: &Transaction<'_>, input: &Value, scope: &Scope) -> Result<JsValue> {
    let project = input["project_id"].as_str();
    if let Some(project) = project {
        require_entity(sql, project, Some("project"))?;
    }
    sweep(sql)?;
    let mut params = vec![
        project.into(),
        input["scope"].as_str().into(),
        (input["include_finished"] == true).into(),
    ];
    let filter = format!(
        "{} AND (($1 IS NOT NULL AND n.project_id=$1) OR ($1 IS NULL AND ($2='all' OR \
         ($2='unassigned' AND n.project_id IS NULL)))) AND ($3 OR n.state<>'done')",
        scope.project("n.project_id")
    );
    let query = format!("SELECT count(*) AS total FROM agent_notes n WHERE {filter}");
    let total = count(one(sql, &query, &params)?.as_ref(), "total");
    params.extend(["limit", "offset"].map(|key| Param::from(input[key].as_f64())));
    let query = format!(
        "SELECT n.*,p.title AS project_title,t.title AS task_title,t.external_key AS task_key,\
         s.last_seen_at,s.ended_at,(n.state='working') AS \"active:bool\" FROM agent_notes n LEFT \
         JOIN entities p ON p.id=n.project_id LEFT JOIN tasks t ON t.id=n.task_id LEFT JOIN \
         agent_sessions s ON s.id=n.session_id WHERE {filter} ORDER BY (n.state='working') DESC,\
         n.updated_at DESC,n.id LIMIT $4 OFFSET $5"
    );
    Ok(value([
        ("items", jsons(&sql.query(&query, &params)?)?),
        ("total", js(total)),
        ("limit", js(input["limit"].as_f64())),
        ("offset", js(input["offset"].as_f64())),
        ("inactivity_minutes", js(QUIET_MINUTES)),
    ]))
}
