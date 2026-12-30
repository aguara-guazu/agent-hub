//! The status of one project: what is read from the memory, what is derived from it without a model
//! and the snapshot row written with the artifact.

use std::collections::HashSet;
use std::sync::LazyLock;

use hub_contracts::schema::{Schema, array, object, string};
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};

use super::contract::Snapshot;
use crate::data::{hash, head, new_id};
use crate::error::Result;
use crate::projects::entities::require_entity;
use crate::sql::{json as row_json, jsons, one, text};
use crate::store::Store;

/// Cap on how far back a snapshot counts changes; open and stale work is always read in full.
const WINDOW_DAYS: i64 = 14;
const STALE_TASK_DAYS: i64 = 21;
const STALE_SOURCE_HOURS: i64 = 36;
const OPEN_TASK_LIMIT: i32 = 40;
const FACT_LIMIT: i32 = 30;
const NOTE_LIMIT: i32 = 30;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

pub const SYSTEM: &str = "Current project status in three short paragraphs: where (current state), \
                          changed (in the window: tasks, agent notes, facts), proposes (suggestions, \
                          never executable actions). Use only given data; invent no progress, dates, \
                          owners or risks. refs: IDs of supporting tasks, facts or notes. Omit \
                          pending items (computed apart). Write the paragraphs in neutral Spanish \
                          (no voseo).";

/// The answer asked of the model.
pub fn output_schema() -> Value {
    let paragraph = json!({ "type": "string", "minLength": 1, "maxLength": 400 });
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "where": paragraph,
            "changed": paragraph,
            "proposes": paragraph,
            "refs": {
                "default": [],
                "maxItems": 12,
                "type": "array",
                "items": { "type": "string", "minLength": 1, "maxLength": 60 },
            },
        },
        "required": ["where", "changed", "proposes", "refs"],
        "additionalProperties": false,
    })
}

static ANSWER: LazyLock<Schema> = LazyLock::new(|| {
    let paragraph = || string().trim().min(1).max(400);
    let refs = array(string().min(1).max(60)).max(12).default(json!([]));
    object(vec![
        ("where", paragraph()),
        ("changed", paragraph()),
        ("proposes", paragraph()),
        ("refs", refs),
    ])
    .strict()
});

/// The answer with its defaults and trimmed texts; `None` when it has not the asked form.
pub fn parsed(answer: &JsValue) -> Option<Value> {
    ANSWER.parse(Some(&answer.to_serde())).ok()
}

fn iso(value: Option<&str>) -> Option<String> {
    iso_string(parse_date(value?)?)
}

fn clipped(value: &str, max: usize) -> String {
    head(value, max).to_string_lossy()
}

/// Last successful synchronization per configured source; connectors are account-wide, Jira is per
/// project.
fn sources(sql: &Transaction<'_>, id: &str, project: &Value) -> Result<Vec<Value>> {
    let mut found = Vec::new();
    let source = |name: &str, as_of: Option<String>, failed: bool| json!({ "source": name, "as_of": as_of, "failed": failed });
    let jira = &project["jira_project_key"];
    if jira.as_str().is_some_and(|key| !key.is_empty()) {
        let synced = iso(project["jira_synced_at"].as_str());
        found.push(source("jira", synced, false));
    }
    let query = "SELECT provider,max(last_success_at) AS last_success_at,max(last_error IS NOT NULL \
                 AND last_error<>'') AS last_error FROM connectors WHERE enabled=1 AND provider IN \
                 ('slack','google') GROUP BY provider";
    for row in sql.query(query, &[])? {
        let name = match row.text("provider") {
            Some("slack") => "slack",
            _ => "calendar",
        };
        let failed = row.number("last_error").unwrap_or_default() != 0.0;
        found.push(source(name, iso(row.text("last_success_at")), failed));
    }
    let query = "SELECT max(updated_at) AS at FROM agent_notes WHERE project_id=$1";
    let agents = one(sql, query, &[id.into()])?;
    let agents = iso(agents.as_ref().and_then(|row| row.text("at")));
    found.push(source("agents", agents, false));
    Ok(found)
}

fn rows(sql: &Transaction<'_>, query: &str, params: &[Param]) -> Result<Value> {
    Ok(jsons(&sql.query(query, params)?)?.to_serde())
}

fn read(
    sql: &Transaction<'_>,
    id: &str,
    now: i64,
    remote: bool,
    covered_since: Option<&str>,
) -> Result<Value> {
    let project = require_entity(sql, id, Some("project"))?;
    let data = project.data.value().to_serde();
    let at = |instant: i64| iso_string(instant).unwrap_or_default();
    let (until, cap) = (at(now), at(now - WINDOW_DAYS * DAY_MS));
    let since = covered_since
        .and_then(parse_date)
        .filter(|covered| *covered > now - WINDOW_DAYS * DAY_MS)
        .map_or(cap, at);
    let stale = at(now - STALE_TASK_DAYS * DAY_MS);
    let columns = "t.id,t.external_key AS key,t.title,t.status,t.assignee,t.updated_at";
    let open = "t.status IN ('todo','in_progress','blocked')";
    let tasks = |filter: &str, params: &[Param]| {
        let query = format!("SELECT {columns} FROM tasks t WHERE t.project_id=$1 AND {filter}");
        rows(sql, &query, params)
    };
    let order = "CASE t.status WHEN 'blocked' THEN 0 WHEN 'in_progress' THEN 1 ELSE 2 \
                 END,t.updated_at DESC,t.id";
    let limited = format!("{open} ORDER BY {order} LIMIT $2");
    let opened = tasks(&limited, &[id.into(), OPEN_TASK_LIMIT.into()])?;
    let closed = tasks(
        "t.status IN ('done','dropped') AND t.closed_at>=$2 ORDER BY t.closed_at DESC,t.id LIMIT $3",
        &[id.into(), since.as_str().into(), OPEN_TASK_LIMIT.into()],
    )?;
    let stalled = format!("{open} AND t.updated_at<$2 ORDER BY t.updated_at,t.id LIMIT 20");
    let stalled = tasks(&stalled, &[id.into(), stale.into()])?;
    let blocked = tasks(
        "t.status='blocked' ORDER BY t.updated_at DESC,t.id LIMIT 20",
        &[id.into()],
    )?;
    let query = "SELECT status,count(*) AS count FROM tasks WHERE project_id=$1 GROUP BY status";
    let counts: serde_json::Map<String, Value> = sql
        .query(query, &[id.into()])?
        .iter()
        .map(|row| {
            let count = row.number("count").unwrap_or_default() as i64;
            (text(row, "status"), json!(count))
        })
        .collect();
    let query = "SELECT e.id,e.data->>'category' AS category,substr(e.data->>'text',1,600) AS \
                 text,COALESCE(e.data->>'occurred_at',e.created_at) AS occurred_at FROM entities e \
                 JOIN links l ON l.from_id=e.id AND l.to_id=$1 AND l.type='project' WHERE \
                 e.kind='fact' AND e.data->>'memory_state' IS NOT 'archived' AND \
                 COALESCE(json_extract(l.data,'$.proposed'),0)=0 AND e.data->>'category' IN \
                 ('summary','decision','commitment','finding','risk') AND NOT \
                 COALESCE((e.data->>'stale') IN (1,'true'),0) AND \
                 COALESCE(e.data->>'review_state','') NOT IN ('rejected','superseded') AND \
                 COALESCE(e.data->>'occurred_at',e.created_at)>=$2 AND ($3=0 OR (NOT \
                 COALESCE((e.data->>'remote_processing') IN (0,'false'),0) AND NOT EXISTS(SELECT 1 \
                 FROM links pl JOIN entities p ON p.id=pl.to_id WHERE pl.from_id=e.id AND \
                 pl.type='project' AND (p.data->>'remote_processing') IN (0,'false')) AND NOT \
                 EXISTS(SELECT 1 FROM links dl JOIN entities s ON s.id=dl.to_id WHERE \
                 dl.from_id=e.id AND dl.type='derived_from' AND (s.data->>'remote_processing') IN \
                 (0,'false')))) ORDER BY COALESCE(e.data->>'occurred_at',e.created_at) DESC,e.id \
                 LIMIT $4";
    let facts = rows(
        sql,
        query,
        &[
            id.into(),
            since.as_str().into(),
            i32::from(remote).into(),
            FACT_LIMIT.into(),
        ],
    )?;
    let notes = rows(
        sql,
        "SELECT n.id,n.text,n.state,n.task_id,n.updated_at FROM agent_notes n WHERE \
         n.project_id=$1 AND n.updated_at>=$2 ORDER BY n.updated_at DESC,n.id LIMIT $3",
        &[id.into(), since.as_str().into(), NOTE_LIMIT.into()],
    )?;
    let description = data["description"].as_str().unwrap_or_default();
    Ok(json!({
        "project": {
            "id": project.id,
            "title": project.title,
            "description": clipped(description, 1500),
            "remote_processing": data["remote_processing"] != Value::Bool(false),
            "created_at": project.created_at,
        },
        "window": { "since": since, "until": until },
        "tasks": opened,
        "closed": closed,
        "stale": stalled,
        "blocked": blocked,
        "facts": facts,
        "notes": notes,
        "counts": counts,
        "sources": sources(sql, id, &data)?,
        "now": until,
    }))
}

/// What a snapshot may describe. `remote` excludes every fact whose own data, source or linked
/// projects opt out of remote processing.
pub async fn collect_inputs(
    store: &Store,
    project: &str,
    remote: bool,
    covered_since: Option<String>,
) -> Result<Value> {
    let (id, now) = (project.to_owned(), store.context.clock.now_ms());
    store
        .read(move |sql| read(sql, &id, now, remote, covered_since.as_deref()))
        .await
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn filled(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Whether there is anything a model could narrate.
pub fn has_activity(inputs: &Value) -> bool {
    ["tasks", "closed", "facts", "notes"]
        .iter()
        .any(|name| !list(&inputs[name]).is_empty())
}

/// Pending items come from the data, never from the model.
fn pending(inputs: &Value) -> Vec<Value> {
    let item = |kind: &str, row: &Value, text: String| json!({ "kind": kind, "ref": row["id"], "text": text });
    let label = |task: &Value| {
        let key = filled(&task["key"]);
        let gap = if key.is_empty() { "" } else { " " };
        format!("{key}{gap}{}", clipped(filled(&task["title"]), 160))
    };
    let blocked = list(&inputs["blocked"]).iter();
    let stale = list(&inputs["stale"]).iter();
    let notes = list(&inputs["notes"]).iter();
    blocked
        .map(|task| item("blocked", task, label(task)))
        .chain(
            stale
                .filter(|task| task["status"] != "blocked")
                .map(|task| item("stale", task, label(task))),
        )
        .chain(
            notes
                .filter(|note| note["state"] == "blocked")
                .map(|note| item("agent_blocked", note, clipped(filled(&note["text"]), 200))),
        )
        .collect()
}

fn deterministic(inputs: &Value) -> Value {
    let count = |status: &str| inputs["counts"][status].as_i64().unwrap_or_default();
    let open = count("todo") + count("in_progress") + count("blocked");
    let some = |name: &str| !list(&inputs[name]).is_empty();
    let state = if open == 0 && !some("closed") && !some("notes") && !some("facts") {
        "unknown"
    } else if some("blocked") {
        "blocked"
    } else if some("stale") {
        "at_risk"
    } else {
        "on_track"
    };
    json!({
        "state": state,
        "numbers": {
            "open": open,
            "in_progress": count("in_progress"),
            "blocked": count("blocked"),
            "done_in_window": list(&inputs["closed"]).len(),
            "stale_open": list(&inputs["stale"]).len(),
        },
    })
}

fn watermark(inputs: &Value) -> Value {
    let mut mark = json!({ "jira": null, "slack": null, "calendar": null, "agents": null });
    for source in list(&inputs["sources"]) {
        mark[filled(&source["source"])] = source["as_of"].clone();
    }
    mark
}

/// The oldest watermark among the synchronized sources that reported; agent notes are local and
/// always complete. Without any report the creation of the project stands in.
fn as_of(inputs: &Value) -> Value {
    list(&inputs["sources"])
        .iter()
        .filter(|source| source["source"] != "agents")
        .filter_map(|source| source["as_of"].as_str())
        .min()
        .map_or_else(
            || inputs["project"]["created_at"].clone(),
            |oldest| json!(oldest),
        )
}

fn freshness(inputs: &Value, excluded: bool) -> &'static str {
    if excluded {
        return "excluded_remote";
    }
    let limit = parse_date(filled(&inputs["now"])).map(|now| now - STALE_SOURCE_HOURS * HOUR_MS);
    let stale = list(&inputs["sources"]).iter().any(|source| {
        let as_of = source["as_of"].as_str();
        source["source"] != "agents"
            && (source["failed"] == true
                || as_of.is_none()
                || as_of
                    .and_then(parse_date)
                    .zip(limit)
                    .is_some_and(|(at, limit)| at < limit))
    });
    if stale { "stale_no_report" } else { "current" }
}

/// The draft from the collected data and the paragraphs of the model, if any. Refs outside the data
/// are dropped; `reason` tells why there is no narrative.
pub fn finish(inputs: &Value, answer: Option<Value>, model: Option<&str>, reason: &str) -> Value {
    let known: HashSet<&str> = ["tasks", "closed", "facts", "notes"]
        .iter()
        .flat_map(|name| list(&inputs[name]))
        .filter_map(|row| row["id"].as_str())
        .collect();
    let narrative = answer.map(|mut answer| {
        let mut seen = HashSet::new();
        let refs: Vec<Value> = list(&answer["refs"])
            .iter()
            .filter(|reference| {
                let reference = filled(reference);
                known.contains(reference) && seen.insert(reference.to_owned())
            })
            .cloned()
            .collect();
        answer["refs"] = Value::Array(refs);
        answer
    });
    let fresh = freshness(inputs, reason == "remote_excluded");
    let mark = watermark(inputs);
    let facts: Vec<&Value> = list(&inputs["facts"])
        .iter()
        .map(|fact| &fact["id"])
        .collect();
    let input_hash = hash(&JsValue::from(&json!({
        "project": inputs["project"]["id"],
        "tasks": inputs["tasks"],
        "closed": inputs["closed"],
        "facts": facts,
        "notes": inputs["notes"],
        "counts": inputs["counts"],
        "watermark": mark,
        "freshness": fresh,
        "narrative": narrative,
    })));
    let told = narrative.is_some();
    json!({
        "project_id": inputs["project"]["id"],
        "as_of": as_of(inputs),
        "pending": pending(inputs),
        "deterministic": deterministic(inputs),
        "synthesis": narrative,
        "model": if told { model } else { None },
        "source_watermark": mark,
        "freshness": fresh,
        "coverage": {
            "tasks": list(&inputs["tasks"]).len() + list(&inputs["closed"]).len(),
            "facts": list(&inputs["facts"]).len(),
            "notes": list(&inputs["notes"]).len(),
            "sources": inputs["sources"],
            "narrative": if told { "model" } else { "deterministic" },
            "narrative_reason": if told { None } else { Some(reason) },
            "window_since": inputs["window"]["since"],
            "input_hash": input_hash,
        },
    })
}

fn store_snapshot(sql: &Transaction<'_>, draft: &Value) -> Result<f64> {
    let project = filled(&draft["project_id"]);
    let query = "SELECT version,coverage FROM project_status_snapshots WHERE project_id=$1 ORDER \
                 BY version DESC LIMIT 1";
    let last: Option<Row> = one(sql, query, &[project.into()])?;
    let version = last.as_ref().and_then(|row| row.number("version"));
    if let Some(row) = &last {
        let coverage = row_json(row)?.to_serde();
        if coverage["coverage"]["input_hash"] == draft["coverage"]["input_hash"] {
            return Ok(version.unwrap_or_default());
        }
    }
    let version = version.unwrap_or_default() + 1.0;
    let column = |name: &str| Param::Json(JsValue::from(&draft[name]));
    let narrative = match &draft["synthesis"] {
        Value::Null => Param::Null,
        _ => column("synthesis"),
    };
    let optional = |name: &str| draft[name].as_str().map(str::to_owned).into();
    sql.query(
        "INSERT INTO \
         project_status_snapshots(id,project_id,version,as_of,coverage,pending,deterministic,\
         synthesis,model,source_watermark,freshness) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
        &[
            new_id().into(),
            project.into(),
            Param::Number(version),
            filled(&draft["as_of"]).into(),
            column("coverage"),
            column("pending"),
            column("deterministic"),
            narrative,
            optional("model"),
            column("source_watermark"),
            filled(&draft["freshness"]).into(),
        ],
    )?;
    Ok(version)
}

/// Persists `draft` in the transaction of the artifact. A draft identical to the latest version
/// reuses it instead of adding a row.
pub fn writer(draft: Value) -> (String, Snapshot) {
    let project = filled(&draft["project_id"]).to_owned();
    (project, Box::new(move |sql| store_snapshot(sql, &draft)))
}
