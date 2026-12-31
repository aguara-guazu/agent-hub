//! Hours per Jira task as a judgment of a model: what it is given, how its answer is bounded and
//! the proposals written with the artifact. Agent activity is attribution, never duration.

use std::collections::HashSet;
use std::sync::LazyLock;

use hub_contracts::schema::{Schema, array, boolean, number, object, one_of, string};
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::{Param, Transaction};
use serde_json::{Value, json};

use super::contract::Writer;
use crate::data::{hash, head};
use crate::error::Result;
use crate::projects::entities::require_entity;
use crate::sql::{json as row_json, jsons, text, texts};
use crate::store::Store;

/// Estimates are multiples of half an hour with a half-hour floor.
const HOUR_STEP_SECONDS: f64 = 1800.0;
const MAX_TASK_SECONDS: f64 = 8.0 * 3600.0;
const SIBLING_LIMIT: i32 = 6;
const NOTES_PER_TASK: i32 = 3;
const TASK_LIMIT: u32 = 25;
const CORRECTION_LIMIT: i32 = 5;

pub const SYSTEM: &str = "Estimate human-work seconds each Jira task got in the window, judging the \
                          task, its siblings (days_to_close, approved_seconds) and the daily \
                          workload. Agent notes attribute work but do NOT measure duration: never \
                          sum them as hours. Apply corrections if any and set \
                          adjusted_by_corrections. Per task: basis (one sentence with sources), \
                          confidence, assumptions, changes_if (what would change the number). \
                          transition (with basis) only if notes and moves show finished, reviewable \
                          work; a note closing partial progress («falta la PR») is not enough; if \
                          unsure, null. The person approves it: never invent work the data lacks. \
                          Answer only for the given task_id. Write text fields in neutral Spanish \
                          (no voseo).";

/// The answer asked of the model.
pub fn output_schema() -> Value {
    let words = |max: u32| json!({ "type": "string", "minLength": 1, "maxLength": max });
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": { "estimates": {
            "maxItems": TASK_LIMIT,
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "task_id": words(60),
                    "seconds": { "type": "integer", "minimum": 60, "maximum": 86400 },
                    "basis": words(500),
                    "confidence": { "type": "string", "enum": ["low", "medium", "high"] },
                    "assumptions": {
                        "default": [],
                        "maxItems": 6,
                        "type": "array",
                        "items": words(300),
                    },
                    "changes_if": words(300),
                    "adjusted_by_corrections": { "default": false, "type": "boolean" },
                    "transition": { "default": null, "anyOf": [
                        {
                            "type": "object",
                            "properties": {
                                "to_category": { "type": "string", "const": "done" },
                                "basis": words(300),
                            },
                            "required": ["to_category", "basis"],
                            "additionalProperties": false,
                        },
                        { "type": "null" },
                    ] },
                },
                "required": [
                    "task_id",
                    "seconds",
                    "basis",
                    "confidence",
                    "assumptions",
                    "changes_if",
                    "adjusted_by_corrections",
                    "transition",
                ],
                "additionalProperties": false,
            },
        } },
        "required": ["estimates"],
        "additionalProperties": false,
    })
}

pub(crate) static ANSWER: LazyLock<Schema> = LazyLock::new(|| {
    let words = |max: u32| string().trim().min(1).max(max);
    let transition = object(vec![
        ("to_category", one_of(&["done"])),
        ("basis", words(300)),
    ])
    .strict()
    .nullable()
    .default(Value::Null);
    let estimate = object(vec![
        ("task_id", string().min(1).max(60)),
        ("seconds", number().int().min(60).max(86_400)),
        ("basis", words(500)),
        ("confidence", one_of(&["low", "medium", "high"])),
        ("assumptions", array(words(300)).max(6).default(json!([]))),
        ("changes_if", words(300)),
        ("adjusted_by_corrections", boolean().default(false)),
        ("transition", transition),
    ])
    .strict();
    object(vec![("estimates", array(estimate).max(TASK_LIMIT))]).strict()
});

/// The answer with its defaults and trimmed texts; `None` when it has not the asked form.
pub fn parsed(answer: &JsValue) -> Option<Value> {
    ANSWER.parse(Some(&answer.to_serde())).ok()
}

/// `toLocaleString('es', { maximumFractionDigits: 1 })` of the hours.
pub fn format_hours(seconds: f64) -> String {
    let tenths = (seconds / 360.0).round() as i64;
    let mut whole = (tenths / 10).to_string();
    if whole.len() > 4 {
        let mut at = whole.len() - 3;
        loop {
            whole.insert(at, '.');
            if at <= 3 {
                break;
            }
            at -= 3;
        }
    }
    match tenths % 10 {
        0 => format!("{whole} h"),
        fraction => format!("{whole},{fraction} h"),
    }
}

fn round_seconds(seconds: f64) -> i64 {
    let steps = (seconds / HOUR_STEP_SECONDS).round() * HOUR_STEP_SECONDS;
    steps.clamp(HOUR_STEP_SECONDS, MAX_TASK_SECONDS) as i64
}

fn instant(value: Option<&str>) -> Value {
    json!(value.and_then(parse_date).and_then(iso_string))
}

fn read(sql: &Transaction<'_>, id: &str, since: &str, until: &str) -> Result<Value> {
    let project = require_entity(sql, id, Some("project"))?;
    let data = project.data.value().to_serde();
    let moved = "ev.task_id=t.id AND ev.action<>'created' AND ev.created_at>=$2 AND \
                 ev.created_at<$3";
    let noted = "n.task_id=t.id AND n.updated_at>=$2 AND n.updated_at<$3";
    let span = |end: &str, column: &str| {
        format!(
            "(SELECT {end}(s.at) FROM (SELECT ev.created_at AS at FROM task_events ev WHERE \
             {moved} UNION ALL SELECT n.{column} FROM agent_notes n WHERE {noted}) s)"
        )
    };
    let query = format!(
        "SELECT t.id AS task_id,t.external_key AS key,t.title,t.status,t.issue_type,\
         t.external_site AS site,t.assignee,(SELECT count(*) FROM task_events ev WHERE {moved}) AS \
         events,(SELECT count(*) FROM agent_notes n WHERE {noted}) AS note_count,(SELECT \
         json_group_array(json_object('id',x.id,'text',x.text,'at',x.updated_at)) FROM (SELECT \
         n.id,n.text,n.updated_at FROM agent_notes n WHERE {noted} ORDER BY n.updated_at DESC \
         LIMIT $4) x) AS \"notes:json\",{} AS first_at,{} AS last_at FROM tasks t WHERE \
         t.project_id=$1 AND t.kind='jira' AND t.status<>'dropped' AND (EXISTS(SELECT 1 FROM \
         task_events ev WHERE {moved}) OR EXISTS(SELECT 1 FROM agent_notes n WHERE {noted})) \
         ORDER BY last_at DESC,t.id LIMIT $5",
        span("min", "created_at"),
        span("max", "updated_at"),
    );
    let params: [Param; 5] = [
        id.into(),
        since.into(),
        until.into(),
        NOTES_PER_TASK.into(),
        f64::from(TASK_LIMIT).into(),
    ];
    let mut tasks = Vec::new();
    for row in sql.query(&query, &params)? {
        let mut task = row_json(&row)?.to_serde();
        let query = "SELECT t.external_key AS key,t.title,\
                     round(julianday(t.closed_at)-julianday(t.created_at),1) AS days_to_close,\
                     (SELECT max(h.approved_seconds) FROM hour_estimates h WHERE h.task_id=t.id \
                     AND h.state IN ('approved','sent')) AS approved_seconds FROM tasks t WHERE \
                     t.project_id=$1 AND t.kind='jira' AND t.status='done' AND t.id<>$2 AND \
                     t.closed_at IS NOT NULL AND COALESCE(t.issue_type,'')=COALESCE($3,'') ORDER \
                     BY t.closed_at DESC LIMIT $4";
        let params: [Param; 4] = [
            id.into(),
            text(&row, "task_id").into(),
            row.text("issue_type").map(str::to_owned).into(),
            SIBLING_LIMIT.into(),
        ];
        let siblings = jsons(&sql.query(query, &params)?)?.to_serde();
        let notes = task["notes"].as_array().cloned().unwrap_or_default();
        let notes: Vec<Value> = notes
            .into_iter()
            .map(|note| {
                let words = head(note["text"].as_str().unwrap_or_default(), 300);
                json!({ "id": note["id"], "text": words.to_string_lossy(), "at": note["at"] })
            })
            .collect();
        task = json!({
            "task_id": task["task_id"],
            "key": task["key"],
            "title": task["title"],
            "status": task["status"],
            "issue_type": task["issue_type"],
            "site": row.text("site").unwrap_or_default(),
            "assignee": task["assignee"],
            "events": task["events"],
            "notes": notes,
            "note_count": task["note_count"],
            "first_at": instant(row.text("first_at")),
            "last_at": instant(row.text("last_at")),
            "siblings": siblings,
        });
        tasks.push(task);
    }
    let query = "SELECT e.data->>'text' AS text FROM entities e JOIN links l ON l.from_id=e.id AND \
                 l.to_id=$1 AND l.type='project' WHERE e.kind='fact' AND \
                 e.data->>'category'='hour_correction' ORDER BY e.created_at DESC LIMIT $2";
    let corrections = sql.query(query, &[id.into(), CORRECTION_LIMIT.into()])?;
    Ok(json!({
        "project": {
            "id": project.id,
            "title": project.title,
            "remote_excluded": data["remote_processing"] == Value::Bool(false),
        },
        "window": { "since": since, "until": until },
        "tasks": tasks,
        "corrections": texts(&corrections, "text"),
    }))
}

/// Jira tasks of a project with events or agent notes inside the window; a worklog needs an issue
/// key, so no other kind is listed.
pub async fn collect_inputs(
    store: &Store,
    project: &str,
    since: &str,
    until: &str,
) -> Result<Value> {
    let (id, since, until) = (project.to_owned(), since.to_owned(), until.to_owned());
    store.read(move |sql| read(sql, &id, &since, &until)).await
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// Content the synthesis run sees; the caller withholds it when the project opts out.
pub fn payload(inputs: &Value) -> Value {
    json!({
        "project": { "title": inputs["project"]["title"] },
        "window": inputs["window"],
        "corrections": inputs["corrections"],
        "tasks": inputs["tasks"],
    })
}

/// Only the given tasks, one estimate each, in half-hour steps. Without an answer there is no
/// estimate.
pub fn finish(inputs: &Value, answer: Option<&Value>, model: Option<&str>) -> Vec<Value> {
    let Some(answer) = answer else {
        return Vec::new();
    };
    let corrected = !list(&inputs["corrections"]).is_empty();
    let mut seen = HashSet::new();
    let mut drafts = Vec::new();
    for entry in list(&answer["estimates"]) {
        let id = &entry["task_id"];
        let Some(task) = list(&inputs["tasks"])
            .iter()
            .find(|task| task["task_id"] == *id)
        else {
            continue;
        };
        if !seen.insert(id.as_str()) {
            continue;
        }
        let transition = match &entry["transition"] {
            Value::Null => Value::Null,
            transition => json!({ "basis": transition["basis"] }),
        };
        drafts.push(json!({
            "task_id": task["task_id"],
            "project_id": inputs["project"]["id"],
            "issue_key": task["key"],
            "site": task["site"],
            "estimated_seconds": round_seconds(entry["seconds"].as_f64().unwrap_or_default()),
            "basis": entry["basis"],
            "confidence": entry["confidence"],
            "assumptions": entry["assumptions"],
            "changes_if": entry["changes_if"],
            "adjusted_by_corrections": entry["adjusted_by_corrections"] == true && corrected,
            "transition": transition,
            "method": "model_judgment",
            "model": model,
        }));
    }
    drafts
}

/// Stable per run and task, so rendering a package twice yields the same item effects.
pub fn estimate_id(run: &str, task: &str) -> String {
    let digest = hash(&JsValue::from(&json!({ "runId": run, "taskId": task })));
    digest.chars().take(32).collect()
}

/// Inserts the proposals of one run; only the estimated amount is set.
pub fn writer(run: &str, drafts: Vec<Value>) -> Writer {
    let run = run.to_owned();
    Box::new(move |sql| {
        for draft in &drafts {
            let words = |name: &str| draft[name].as_str().unwrap_or_default().to_owned();
            let assumptions = json!({
                "assumptions": draft["assumptions"],
                "changes_if": draft["changes_if"],
                "adjusted_by_corrections": draft["adjusted_by_corrections"],
            });
            sql.query(
                "INSERT INTO \
                 hour_estimates(id,run_id,project_id,task_id,issue_key,estimated_seconds,basis,\
                 confidence,assumptions,method,model,state) \
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,'proposed')",
                &[
                    estimate_id(&run, &words("task_id")).into(),
                    run.as_str().into(),
                    words("project_id").into(),
                    words("task_id").into(),
                    words("issue_key").into(),
                    draft["estimated_seconds"]
                        .as_f64()
                        .unwrap_or_default()
                        .into(),
                    words("basis").into(),
                    words("confidence").into(),
                    Param::Json(JsValue::from(&assumptions)),
                    words("method").into(),
                    draft["model"].as_str().map(str::to_owned).into(),
                ],
            )?;
        }
        Ok(())
    })
}
