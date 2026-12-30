//! The health of the tasks. The series come from the events, so they tell the history and not only
//! how things are now.

use hub_js::{JsValue, iso_string};
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use super::OPEN;
use crate::data::{js, list, object};
use crate::error::Result;
use crate::module::Scope;
use crate::projects::entities::require_entity;
use crate::sql::{count, jsons};

pub fn stats(sql: &Transaction<'_>, input: &Value, scope: &Scope, now: i64) -> Result<JsValue> {
    let project = input["project_id"].as_str();
    if let Some(project) = project {
        require_entity(sql, project, Some("project"))?;
    }
    let of = |column: &str| {
        let visible = scope.project(column);
        format!("{visible} AND ($1 IS NULL OR {column}=$1)")
    };
    let (own, task) = (of("project_id"), of("t.project_id"));
    let rows = |query: &str, more: Option<Param>| -> Result<Vec<Row>> {
        let mut params = vec![Param::from(project)];
        params.extend(more);
        Ok(sql.query(query, &params)?)
    };
    let open = || Some(list(OPEN));

    let by_status = rows(
        &format!(
            "SELECT kind,status,count(*) AS count FROM tasks WHERE {own} GROUP BY kind,status \
             ORDER BY kind,status"
        ),
        None,
    )?;
    // Weeks start on Monday at 00:00 UTC, which is what `'weekday 0','-6 days'` gives.
    let weekly = rows(
        &format!(
            "WITH RECURSIVE weeks(week,n) AS (SELECT date('now','weekday 0','-6 days'),1 UNION \
             ALL SELECT date(week,'-7 days'),n+1 FROM weeks WHERE n<$2) SELECT \
             strftime('%Y-%m-%dT%H:%M:%fZ',w.week) AS week,(SELECT count(*) FROM task_events ev \
             JOIN tasks t ON t.id=ev.task_id WHERE {task} AND ev.action='created' AND \
             date(ev.created_at,'weekday 0','-6 days')=w.week) AS created,(SELECT count(*) FROM \
             task_events ev JOIN tasks t ON t.id=ev.task_id WHERE {task} AND ev.status_after IN \
             ('done','dropped') AND COALESCE(ev.status_before,'') NOT IN ('done','dropped') AND \
             date(ev.created_at,'weekday 0','-6 days')=w.week) AS closed FROM weeks w ORDER BY \
             w.week"
        ),
        Some(input["weeks"].as_f64().into()),
    )?;
    let lead_time = rows(
        &format!(
            "SELECT kind,round(avg(julianday(closed_at)-julianday(created_at)),1) AS \
             avg_days,count(*) AS closed FROM tasks WHERE {own} AND status='done' AND closed_at IS \
             NOT NULL GROUP BY kind"
        ),
        None,
    )?;
    let stale = rows(
        &format!(
            "SELECT id,kind,title,external_key,status,updated_at,count(*) OVER() AS total FROM \
             tasks WHERE {own} AND status IN (SELECT value FROM json_each($2)) AND \
             updated_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-21 days') ORDER BY updated_at LIMIT \
             20"
        ),
        open(),
    )?;
    let assignees = rows(
        &format!(
            "SELECT COALESCE(assignee,'Sin asignar') AS assignee,count(*) FILTER(WHERE status IN \
             (SELECT value FROM json_each($2))) AS open,count(*) FILTER(WHERE status='done') AS \
             done FROM tasks WHERE {own} AND kind='jira' GROUP BY 1 ORDER BY 2 DESC,1 LIMIT 20"
        ),
        open(),
    )?;
    let origins = rows(
        &format!(
            "SELECT origin,count(*) FILTER(WHERE status IN (SELECT value FROM json_each($2))) AS \
             open,count(*) FILTER(WHERE status='done') AS done FROM tasks WHERE {own} AND \
             kind='pending' GROUP BY 1 ORDER BY 2 DESC"
        ),
        open(),
    )?;
    let agents = rows(
        &format!(
            "SELECT agent_label,cli_kind,count(*) AS notes,max(updated_at) AS last_note FROM \
             agent_notes WHERE {own} AND \
             created_at>strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 days') GROUP BY 1,2 ORDER BY 4 \
             DESC LIMIT 20"
        ),
        None,
    )?;
    let recent = rows(
        &format!(
            "SELECT ev.action,ev.actor,ev.status_before,ev.status_after,ev.created_at,t.title,\
             t.external_key,t.kind FROM task_events ev JOIN tasks t ON t.id=ev.task_id WHERE \
             {task} ORDER BY ev.id DESC LIMIT 30"
        ),
        None,
    )?;

    let total = |kind: Option<&str>, statuses: &[&str]| {
        let counted = by_status.iter().filter(|row| {
            let status = row.text("status").unwrap_or_default();
            kind.is_none_or(|kind| row.text("kind") == Some(kind)) && statuses.contains(&status)
        });
        js(counted.map(|row| count(Some(row), "count")).sum::<f64>())
    };
    let lately = |name: &str| {
        let weeks = weekly.iter().rev().take(2);
        js(weeks.map(|week| count(Some(week), name)).sum::<f64>())
    };
    let summary = object([
        ("open", total(None, &OPEN)),
        ("in_progress", total(None, &["in_progress"])),
        ("blocked", total(None, &["blocked"])),
        ("done", total(None, &["done"])),
        ("dropped", total(None, &["dropped"])),
        ("jira_open", total(Some("jira"), &OPEN)),
        ("pending_open", total(Some("pending"), &OPEN)),
        ("stale_open", js(count(stale.first(), "total"))),
        ("created_last_2_weeks", lately("created")),
        ("closed_last_2_weeks", lately("closed")),
    ]);
    Ok(object([
        ("generated_at", js(iso_string(now))),
        ("weeks", js(input["weeks"].as_f64())),
        ("by_status", jsons(&by_status)?),
        ("summary", summary),
        ("weekly", jsons(&weekly)?),
        ("lead_time", jsons(&lead_time)?),
        ("stale", jsons(&stale)?),
        ("assignees", jsons(&assignees)?),
        ("origins", jsons(&origins)?),
        ("agents", jsons(&agents)?),
        ("recent", jsons(&recent)?),
    ]))
}
