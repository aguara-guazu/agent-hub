//! The brief: the last status of every followed project and what waits for the person, with no
//! model involved. A reader that is not wired leaves its block out and is told as a gap.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::schema::{Schema, object};
use hub_js::{JsValue, iso_string, locale_compare, parse_date, utf16_len};
use hub_store::Param;
use serde_json::{Value, json};

use super::{
    JiraGuard, clip, day_label, head, local, local_day_bounds, operation_key, plural,
    proposed_items,
};
use crate::Error;
use crate::data::{js, object as record, string as text_of};
use crate::error::Result;
use crate::module::Reply;
use crate::schedules::admin::Zone;
use crate::schedules::contract::{
    AttentionLine, Draft, Effects, RunContext, RunPackage, Section, Spec, Template,
};
use crate::schedules::store::Ledger;
use crate::sql::{self, json as row_json, texts};
use crate::store::Store;
use crate::{Scope, sql::text};

const MAX_ATTENTION_LINES: usize = 10;
const MAX_PROJECT_CHARS: usize = 1200;
const MAX_BRIEF_CHARS: usize = 7000;
const LATE_MS: i64 = 15 * 60_000;
const LONG_WINDOW_DAYS: f64 = 7.0;
const DAY_MS: f64 = 86_400_000.0;
const SOURCES: [(&str, &str); 4] = [
    ("jira", "Jira"),
    ("slack", "Slack"),
    ("calendar", "Calendar"),
    ("agents", "agentes"),
];

static BRIEF: Spec = Spec {
    id: "daily_brief",
    version: 1,
    kind: "notice",
    scope: "owner",
    min_interval_minutes: 5,
    max_live_per_project: 1,
    max_runtime_ms: 60_000,
    allowed_targets: &["hub_inbox", "app_window", "gmail_self"],
    misfire: "run_once",
    grace_minutes: 0,
    grace_policy: "until_local_time",
    grace_until: Some("23:59"),
    admission_note: "plantilla brief: agrega el último status de cada proyecto activado, sin modelo; \
                     entrega solo a ti",
};

static NONE: LazyLock<Schema> = LazyLock::new(|| object(Vec::new()).strict());

pub struct DailyBrief {
    pub store: Store,
    pub zone: Zone,
    pub effects: Option<Arc<dyn Effects>>,
    pub jira: Option<Arc<dyn JiraGuard>>,
}

/// A followed project with its last snapshot, `null` without one.
struct Project {
    id: String,
    title: String,
    snapshot: Value,
}

/// What is read from the memory in one pass.
struct Memory {
    archived: HashSet<String>,
    projects: Vec<Project>,
    uncertain: Vec<AttentionLine>,
    overdue: Vec<AttentionLine>,
    mirror: Vec<Value>,
    due_today: Vec<Value>,
    agenda: Vec<Value>,
}

fn line(reference: String, summary: &str, at: String, project: Option<String>) -> AttentionLine {
    AttentionLine {
        reference,
        summary: summary.to_owned(),
        at,
        project_id: project,
        effect: None,
        kind: None,
    }
}

fn snapshots(ledger: &Ledger<'_, '_>, ids: &str) -> Result<HashMap<String, Value>> {
    let query = "SELECT s.project_id,s.version,s.as_of,s.freshness,s.coverage,s.pending,\
                 s.deterministic,s.synthesis,s.source_watermark FROM project_status_snapshots s \
                 WHERE s.project_id IN (SELECT value FROM json_each($1)) AND s.version=(SELECT \
                 max(x.version) FROM project_status_snapshots x WHERE x.project_id=s.project_id)";
    let mut found = HashMap::new();
    for row in ledger.sql.query(query, &[ids.into()])? {
        let column = |name: &str| -> Result<Value> {
            Ok(row.json(name)?.map_or(Value::Null, JsValue::to_serde))
        };
        let pending = match column("pending")? {
            Value::Null => json!([]),
            pending => pending,
        };
        let snapshot = json!({
            "version": row.number("version").unwrap_or_default() as i64,
            "as_of": text(&row, "as_of"),
            "freshness": text(&row, "freshness"),
            "coverage": column("coverage")?,
            "pending": pending,
            "deterministic": column("deterministic")?,
            "synthesis": column("synthesis")?,
            "source_watermark": column("source_watermark")?,
        });
        found.insert(text(&row, "project_id"), snapshot);
    }
    Ok(found)
}

/// Meetings of the local day, each under its first project by title.
fn agenda(ledger: &Ledger<'_, '_>, since: String, until: String) -> Result<Vec<Value>> {
    let at = "strftime('%Y-%m-%dT%H:%M:%fZ',e.data->>'occurred_at')";
    let project = |column: &str| {
        format!(
            "(SELECT p.{column} FROM links l JOIN entities p ON p.id=l.to_id AND p.kind='project' \
             WHERE (p.id IS NULL OR p.id NOT IN (SELECT project_id FROM archived_projects)) AND \
             l.from_id=e.id AND l.type='project' ORDER BY p.title,p.id LIMIT 1)"
        )
    };
    let query = format!(
        "SELECT e.id,e.title,{at} AS at,{} AS project_id,{} AS project FROM entities e WHERE e.id \
         NOT IN (SELECT id FROM archived_entity_index) AND e.kind='event' AND \
         COALESCE(e.data->>'status','')<>'cancelled' AND {at}>=$1 AND {at}<$2 ORDER BY at,e.id",
        project("id"),
        project("title"),
    );
    let rows = ledger.sql.query(&query, &[since.into(), until.into()])?;
    rows.iter()
        .map(|row| Ok(row_json(row)?.to_serde()))
        .collect()
}

/// Blocked and due tasks the mirror of Jira assigns to the person; those due today belong to the
/// agenda.
fn mirror(
    ledger: &Ledger<'_, '_>,
    account: &str,
    projects: &[Project],
    today: &str,
) -> Result<(Vec<Value>, Vec<Value>)> {
    let titles: HashMap<&str, &str> = projects
        .iter()
        .map(|project| (project.id.as_str(), project.title.as_str()))
        .collect();
    let ids: Vec<&str> = titles.keys().copied().collect();
    let query = "SELECT t.project_id,t.external_key AS key,t.title,t.status,t.updated_at,t.due_at,\
                 t.external_url AS url FROM tasks t WHERE t.kind='jira' AND \
                 t.assignee_account_id=$1 AND t.project_id IN (SELECT value FROM json_each($2)) AND \
                 (t.status='blocked' OR (t.status IN ('todo','in_progress') AND t.due_at IS NOT \
                 NULL AND t.due_at<=$3)) ORDER BY t.updated_at,t.id";
    let params: [Param; 3] = [account.into(), json!(ids).to_string().into(), today.into()];
    let (mut entries, mut due_today) = (Vec::new(), Vec::new());
    for row in ledger.sql.query(query, &params)? {
        let project_id = text(&row, "project_id");
        let project = titles.get(project_id.as_str());
        let (key, title) = (text(&row, "key"), clip(&text(&row, "title"), 120));
        let evidence = row.text("url").map_or_else(|| key.clone(), str::to_owned);
        let blocked = row.text("status") == Some("blocked");
        if blocked {
            entries.push(json!({
                "rank": "b",
                "project_id": project_id,
                "project": project,
                "text": format!("{key} {title} está bloqueada (según espejo)"),
                "since": text(&row, "updated_at"),
                "evidence": evidence,
            }));
            continue;
        }
        let Some(due) = row.text("due_at").filter(|due| !due.is_empty()) else {
            continue;
        };
        if due == today {
            due_today.push(json!({ "key": key, "title": title, "project": project }));
            continue;
        }
        let day = due.get(8..).unwrap_or_default();
        let month = due.get(5..7).unwrap_or_default();
        entries.push(json!({
            "rank": "f",
            "project_id": project_id,
            "project": project,
            "text": format!("{key} {title} venció el {day}/{month} (según espejo)"),
            "since": null,
            "evidence": evidence,
        }));
    }
    Ok((entries, due_today))
}

impl DailyBrief {
    async fn memory(&self, account: Option<String>, scheduled_for: String) -> Result<Memory> {
        let context = &self.store.context;
        let now = context.clock.now_ms();
        let zone = (self.zone)();
        sql::write(&context.db, move |transaction| {
            let ledger = Ledger::new(transaction, now);
            let query = "SELECT project_id FROM archived_projects";
            let rows = ledger.sql.query(query, &[])?;
            let archived: HashSet<String> = texts(&rows, "project_id").into_iter().collect();
            let mut ids = ledger.status_projects()?;
            ids.retain(|id| !archived.contains(id));
            let ids = json!(ids).to_string();
            let mut found = snapshots(&ledger, &ids)?;
            let query = "SELECT id,title FROM entities WHERE kind='project' AND id IN (SELECT \
                         value FROM json_each($1)) ORDER BY title,id";
            let rows = ledger.sql.query(query, &[ids.as_str().into()])?;
            let projects: Vec<Project> = rows
                .iter()
                .map(|row| {
                    let id = text(row, "id");
                    Project {
                        title: text(row, "title"),
                        snapshot: found.remove(&id).unwrap_or(Value::Null),
                        id,
                    }
                })
                .collect();
            let uncertain = ledger.uncertain_deliveries(&Scope::default())?;
            let uncertain = uncertain.iter().map(|row| {
                let summary = format!("Entrega {} incierta", text(row, "target"));
                let project = row.text("project_id").map(str::to_owned);
                line(text(row, "id"), &summary, text(row, "updated_at"), project)
            });
            let overdue = ledger.overdue_closes()?;
            let overdue = overdue.iter().map(|row| {
                let (id, at) = (text(row, "id"), text(row, "scheduled_for"));
                line(id, "Cierre del día no ejecutado", at, None)
            });
            let today = local(&scheduled_for, &zone).date;
            let (mirrored, due_today) = match &account {
                Some(account) if !projects.is_empty() => {
                    mirror(&ledger, account, &projects, &today)?
                }
                _ => (Vec::new(), Vec::new()),
            };
            let bounds = local_day_bounds(&scheduled_for, &zone);
            let (since, until) = bounds.ok_or_else(|| Error::Refused(ContractError::internal()))?;
            let (since, until) = (iso_string(since), iso_string(until));
            Ok(Memory {
                uncertain: uncertain.collect(),
                overdue: overdue.collect(),
                mirror: mirrored,
                due_today,
                agenda: agenda(
                    &ledger,
                    since.unwrap_or_default(),
                    until.unwrap_or_default(),
                )?,
                archived,
                projects,
            })
        })
        .await
    }

    async fn package(&self, run: &RunContext) -> Result<RunPackage> {
        let mut gaps = vec!["menciones de Slack"];
        let account = match &self.jira {
            Some(jira) => jira.owner_account_id().await.ok().flatten(),
            None => None,
        }
        .filter(|account| !account.is_empty());
        if account.is_none() {
            gaps.push("identidad de Jira del dueño");
        }
        let pending = match &self.effects {
            Some(effects) => effects.pending_responses().await.ok(),
            None => None,
        };
        if pending.is_none() {
            gaps.push("pedidos sin responder");
        }
        gaps.push("incidentes del supervisor");
        let memory = self.memory(account, run.scheduled_for.clone()).await?;
        let titles: HashMap<&str, &str> = memory
            .projects
            .iter()
            .map(|project| (project.id.as_str(), project.title.as_str()))
            .collect();
        let entry = |rank: &str, prefix: &str, line: &AttentionLine| {
            let project = line.project_id.as_deref().and_then(|id| titles.get(id));
            json!({
                "rank": rank,
                "project_id": line.project_id,
                "project": project,
                "text": format!("{prefix}{}", clip(&line.summary, 200)),
                "since": line.at,
                "evidence": line.reference,
            })
        };
        let mut attention: Vec<Value> = Vec::new();
        attention.extend(pending.iter().flatten().map(|line| entry("a", "", line)));
        attention.extend(memory.mirror.iter().filter(|e| e["rank"] == "b").cloned());
        let reconciling = "en reconciliación: el Hub no pudo confirmar si se ejecutó; revísalo en \
                           Entregas — ";
        attention.extend(memory.uncertain.iter().map(|l| entry("e", reconciling, l)));
        let unanswered = "cierre vencido sin respuesta: no se escribió nada en Jira — ";
        attention.extend(memory.overdue.iter().map(|l| entry("e", unanswered, l)));
        attention.extend(memory.mirror.iter().filter(|e| e["rank"] == "f").cloned());
        let archived = |project: &str| memory.archived.contains(project);
        attention.retain(|entry| !entry["project_id"].as_str().is_some_and(archived));
        attention.sort_by_key(|entry| entry["rank"].as_str().map(str::to_owned));

        let mut carryover = match &self.effects {
            Some(effects) => match effects.carryover_items().await {
                Ok(lines) => proposed_items(lines),
                Err(_) => {
                    gaps.push("pendientes arrastrados");
                    Vec::new()
                }
            },
            None => Vec::new(),
        };
        carryover.retain(|item| !archived(&item.project_id));

        let generated = iso_string(self.store.context.clock.now_ms()).unwrap_or_default();
        let projects: Vec<Value> = memory
            .projects
            .iter()
            .map(|project| {
                json!({
                    "project_id": project.id,
                    "title": project.title,
                    "snapshot": project.snapshot,
                })
            })
            .collect();
        let mut scope: Vec<String> = Vec::new();
        let named = projects.iter().chain(&memory.agenda).chain(&attention);
        let named = named.filter_map(|item| item["project_id"].as_str().map(str::to_owned));
        for id in named.chain(carryover.iter().map(|item| item.project_id.clone())) {
            if !id.is_empty() && !scope.contains(&id) {
                scope.push(id);
            }
        }
        let trigger = if run.trigger.is_empty() {
            "clock"
        } else {
            &run.trigger
        };
        let carried = carryover.iter().map(|item| {
            let mut fields = vec![
                ("project_id", js(item.project_id.as_str())),
                ("kind", js(item.kind.as_str())),
                ("summary", js(item.summary.as_str())),
                ("effect", item.effect.clone()),
                ("effect_digest", js(item.effect_digest.as_str())),
            ];
            if let Some(estimate) = &item.estimate_id {
                fields.push(("estimate_id", js(estimate.as_str())));
            }
            keyed(fields)
        });
        let data = record([
            ("scheduled_for", js(run.scheduled_for.as_str())),
            ("generated_at", js(generated.as_str())),
            ("covered_since", js(run.covered_since.clone())),
            (
                "context",
                record([
                    ("trigger", js(trigger)),
                    ("deferred_until", js(run.deferred_until.clone())),
                ]),
            ),
            ("due_today", JsValue::from(&json!(memory.due_today))),
            ("projects", JsValue::from(&json!(projects))),
            ("attention", JsValue::from(&json!(attention))),
            ("agenda", JsValue::from(&json!(memory.agenda))),
            ("carryover", JsValue::Array(carried.collect())),
            ("gaps", JsValue::from(&json!(gaps))),
        ]);
        let section = Section {
            id: "brief".into(),
            title: "Brief".into(),
            data,
            sources: vec![record([("as_of", js(generated))])],
            model_visible: true,
        };
        Ok(RunPackage {
            project_ids: scope,
            sections: vec![section],
            remote_allowed: true,
        })
    }
}

/// An object whose optional properties are decided at run time.
fn keyed(fields: Vec<(&str, JsValue)>) -> JsValue {
    let fields = fields.into_iter();
    JsValue::Object(fields.map(|(key, value)| (key.into(), value)).collect())
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn count(value: &Value) -> i64 {
    value.as_f64().unwrap_or_default() as i64
}

/// An instant as the hour of the day it was generated, or with its date on other days.
fn stamp(value: Option<&str>, generated: &str, zone: &str) -> Option<String> {
    let value = local(value.filter(|value| !value.is_empty())?, zone);
    if value.date == local(generated, zone).date {
        return Some(value.time);
    }
    Some(format!("{} {}", value.short_date(), value.time))
}

/// The oldest watermark of each source across the projects.
fn freshness(package: &Value, zone: &str) -> String {
    let generated = string(&package["generated_at"]);
    let mut parts = Vec::new();
    for (source, name) in SOURCES {
        let of_source = |snapshot: &Value| {
            list(&snapshot["coverage"]["sources"])
                .iter()
                .filter(|entry| entry["source"] == source)
                .map(|entry| entry["failed"] == true)
                .collect::<Vec<_>>()
        };
        let seen: Vec<(&Value, Vec<bool>)> = list(&package["projects"])
            .iter()
            .map(|project| &project["snapshot"])
            .filter(|snapshot| !snapshot.is_null())
            .map(|snapshot| (snapshot, of_source(snapshot)))
            .filter(|(_, entries)| !entries.is_empty())
            .collect();
        if seen.is_empty() {
            continue;
        }
        let marks: Vec<&str> = seen
            .iter()
            .filter_map(|(snapshot, _)| snapshot["source_watermark"][source].as_str())
            .collect();
        let failed = seen.iter().any(|(_, entries)| entries.contains(&true));
        let oldest = (marks.len() == seen.len())
            .then(|| marks.iter().min().copied())
            .flatten();
        let at = stamp(oldest, generated, zone);
        parts.push(match at {
            Some(at) if !failed => format!("{name} {at}"),
            Some(at) => format!("{name} sin datos desde {at}"),
            None => format!("{name} sin datos"),
        });
    }
    parts.join(" · ")
}

fn state_text(state: &str) -> &'static str {
    match state {
        "on_track" => "sin alertas",
        "at_risk" => "en riesgo",
        "blocked" => "bloqueado",
        _ => "sin datos suficientes",
    }
}

/// The block of one project, as the brief and the status show it.
pub fn project_block(title: &str, snapshot: &Value, generated: &str, zone: &str) -> String {
    if snapshot.is_null() {
        return format!(
            "### {title}\nSin snapshot de status vigente: todavía no corrió el status de este \
             proyecto."
        );
    }
    let numbers = &snapshot["deterministic"]["numbers"];
    let numbers = format!(
        "{}, {} bloqueadas, {} sin movimiento, {} cerradas en la ventana",
        plural(count(&numbers["open"]), "tarea abierta", "tareas abiertas"),
        count(&numbers["blocked"]),
        count(&numbers["stale_open"]),
        count(&numbers["done_in_window"]),
    );
    let at = stamp(snapshot["as_of"].as_str(), generated, zone);
    let stale = if snapshot["freshness"] == "stale_no_report" {
        " · datos desactualizados"
    } else {
        ""
    };
    let heading = format!(
        "### {title} — {} · datos al {}{stale}",
        state_text(string(&snapshot["deterministic"]["state"])),
        at.as_deref().unwrap_or("sin datos"),
    );
    let narrative = string(&snapshot["coverage"]["narrative_reason"]);
    let reason = if snapshot["freshness"] == "excluded_remote" {
        Some("Resumen no generado: procesamiento remoto desactivado.")
    } else {
        match narrative {
            "extraction_disabled" => {
                Some("Resumen no generado: no hay un modelo de procesamiento configurado.")
            }
            "model_failed" => Some("Resumen no generado: el modelo no pudo completarlo."),
            "no_activity" => Some("Sin actividad registrada en la ventana."),
            _ => None,
        }
    };
    let synthesis = &snapshot["synthesis"];
    let body = if synthesis.is_null() {
        let reason = reason.map(|reason| format!("\n{reason}"));
        format!("{numbers}.{}", reason.unwrap_or_default())
    } else {
        format!(
            "**Dónde está.** {}\n**Qué cambió.** {}\n**Qué propone.** {}",
            string(&synthesis["where"]),
            string(&synthesis["changed"]),
            string(&synthesis["proposes"]),
        )
    };
    let block = format!("{heading}\n{body}");
    if utf16_len(&block) > MAX_PROJECT_CHARS {
        return format!("{}…", head(&block, MAX_PROJECT_CHARS - 1));
    }
    block
}

fn gap_note(package: &Value) -> Option<String> {
    let mut gaps: Vec<&str> = Vec::new();
    for gap in list(&package["gaps"]).iter().map(string) {
        if !gaps.contains(&gap) {
            gaps.push(gap);
        }
    }
    (!gaps.is_empty()).then(|| format!("_Sin datos de: {}._", gaps.join(", ")))
}

/// How much a project moved since the last brief.
fn activity(project: &Value) -> i64 {
    let snapshot = &project["snapshot"];
    count(&snapshot["coverage"]["notes"])
        + count(&snapshot["deterministic"]["numbers"]["done_in_window"])
}

fn since_last(package: &Value, zone: &str) -> String {
    let generated = string(&package["generated_at"]);
    let flagged: HashSet<&str> = list(&package["attention"])
        .iter()
        .filter_map(|entry| entry["project_id"].as_str())
        .collect();
    let mut ordered: Vec<&Value> = list(&package["projects"]).iter().collect();
    let flag = |project: &Value| flagged.contains(string(&project["project_id"]));
    ordered.sort_by(|a, b| {
        flag(b)
            .cmp(&flag(a))
            .then_with(|| activity(b).cmp(&activity(a)))
            .then_with(|| locale_compare(string(&a["title"]), string(&b["title"])))
    });
    let since = package["covered_since"].as_str().map(|since| {
        let span = parse_date(generated).zip(parse_date(since));
        let days = span.map_or(0.0, |(to, from)| ((to - from) as f64 / DAY_MS).ceil());
        let window = if days > LONG_WINDOW_DAYS {
            format!(", ventana de {days} días")
        } else {
            String::new()
        };
        let time = local(since, zone).time;
        format!(" ({} {time}{window})", day_label(since, zone))
    });
    let mut blocks = vec![format!(
        "## Desde el último brief{}",
        since.unwrap_or_default()
    )];
    blocks.extend(ordered.iter().map(|project| {
        let title = string(&project["title"]);
        project_block(title, &project["snapshot"], generated, zone)
    }));
    blocks.join("\n\n")
}

fn today(package: &Value, zone: &str) -> String {
    let suffix = |project: &Value| {
        let project = project.as_str().filter(|project| !project.is_empty());
        project.map(|project| format!(" · {project}"))
    };
    let mut lines = vec!["## Hoy".to_owned()];
    let agenda = list(&package["agenda"]);
    if agenda.is_empty() {
        lines.push("Sin reuniones en el calendario.".to_owned());
    }
    lines.extend(agenda.iter().map(|event| {
        format!(
            "- {} {}{}",
            local(string(&event["at"]), zone).time,
            clip(string(&event["title"]), 120),
            suffix(&event["project"]).unwrap_or_default(),
        )
    }));
    lines.extend(list(&package["due_today"]).iter().map(|due| {
        format!(
            "- Vence hoy: {} {}{}",
            string(&due["key"]),
            string(&due["title"]),
            suffix(&due["project"]).unwrap_or_default(),
        )
    }));
    lines.join("\n")
}

fn required(package: &Value, generated: &str, run: &str, zone: &str) -> Option<String> {
    let attention = list(&package["attention"]);
    if attention.is_empty() {
        return None;
    }
    let mut lines = vec!["## Requiere tu acción".to_owned()];
    lines.extend(attention.iter().take(MAX_ATTENTION_LINES).map(|entry| {
        let filled = |value: &Value| {
            let text = value.as_str().filter(|text| !text.is_empty());
            text.map(str::to_owned)
        };
        let since = stamp(entry["since"].as_str(), generated, zone);
        let parts = [
            filled(&entry["project"]),
            filled(&entry["text"]),
            since.map(|since| format!("desde {since}")),
            filled(&entry["evidence"]).map(|evidence| format!("evidencia: {evidence}")),
        ];
        let parts: Vec<String> = parts.into_iter().flatten().collect();
        format!("- {}", parts.join(" · "))
    }));
    if attention.len() > MAX_ATTENTION_LINES {
        let more = attention.len() - MAX_ATTENTION_LINES;
        lines.push(format!("- …y {more} más en la app (#/deliveries/{run})"));
    }
    Some(lines.join("\n"))
}

/// The only numbered items are the proposals carried over from the previous close.
fn carried(package: &Value) -> (Vec<JsValue>, Vec<JsValue>, Option<String>) {
    let (mut items, mut effects) = (Vec::new(), Vec::new());
    let mut lines = vec!["## Pendientes de ayer".to_owned()];
    for (index, item) in list(&package["carryover"]).iter().enumerate() {
        let ordinal = index as i64 + 1;
        let effect = JsValue::from(&item["effect"]);
        let kind = string(&item["kind"]);
        let mut fields = vec![
            ("ordinal", js(ordinal)),
            ("kind", js(kind)),
            ("project_id", js(string(&item["project_id"]))),
            ("summary", js(string(&item["summary"]))),
            ("effect_digest", js(string(&item["effect_digest"]))),
        ];
        if let Some(key) = operation_key(&effect, kind) {
            fields.push(("operation_key", js(key)));
        }
        let estimate = text_of(Some(&JsValue::from(&item["estimate_id"])));
        if let Some(estimate) = estimate.filter(|estimate| !estimate.is_empty()) {
            fields.push(("estimate_id", js(estimate)));
        }
        lines.push(format!("{ordinal}. {}", string(&item["summary"])));
        items.push(keyed(fields));
        effects.push(record([("ordinal", js(ordinal)), ("effect", effect)]));
    }
    let section = (!items.is_empty()).then(|| lines.join("\n"));
    (items, effects, section)
}

/// Deterministic rendering of a collected brief.
pub fn render(package: &Value, run: &str, zone: &str) -> Draft {
    let scheduled = string(&package["scheduled_for"]);
    let generated = string(&package["generated_at"]);
    let projects = list(&package["projects"]);
    let delay = parse_date(generated).zip(parse_date(scheduled));
    let late = delay.is_some_and(|(generated, scheduled)| generated - scheduled > LATE_MS);
    let context = &package["context"];
    let late_reason = if context["trigger"] == "misfire" {
        " al encender".to_owned()
    } else {
        context["deferred_until"]
            .as_str()
            .filter(|until| !until.is_empty())
            .map(|until| format!(" · diferido por cuota hasta {}", local(until, zone).time))
            .unwrap_or_default()
    };
    let time = local(scheduled, zone).time;
    let title = format!(
        "Brief · {} · {time} · {}",
        day_label(scheduled, zone),
        plural(
            projects.len() as i64,
            "proyecto activo",
            "proyectos activos"
        ),
    );
    let mut header = vec![format!("# {title}")];
    if late {
        let at = local(generated, zone).time;
        header.push(format!("Programado {time} · generado {at}{late_reason}"));
    }
    let data = freshness(package, zone);
    if !data.is_empty() {
        header.push(format!("Datos: {data}"));
    }
    let refs = projects
        .iter()
        .filter(|project| !project["snapshot"].is_null())
        .map(|project| {
            record([
                ("project_id", js(string(&project["project_id"]))),
                ("version", js(count(&project["snapshot"]["version"]))),
            ])
        })
        .collect();
    let changed = projects.iter().any(|project| {
        let snapshot = &project["snapshot"];
        count(&snapshot["deterministic"]["numbers"]["done_in_window"]) > 0
            || count(&snapshot["coverage"]["notes"]) > 0
            || count(&snapshot["coverage"]["facts"]) > 0
    });
    let quiet = list(&package["attention"]).is_empty() && list(&package["carryover"]).is_empty();
    let (items, proposed_effects, body) = if quiet && !changed {
        let nothing = format!(
            "Sin novedades en {}; nada pendiente.",
            plural(projects.len() as i64, "proyecto", "proyectos")
        );
        let mut lines = header;
        lines.extend([String::new(), nothing]);
        lines.extend(gap_note(package));
        (Vec::new(), Vec::new(), lines.join("\n"))
    } else {
        let (items, effects, pending) = carried(package);
        let mut blocks = header;
        blocks.push(String::new());
        blocks.extend(required(package, generated, run, zone));
        blocks.push(today(package, zone));
        blocks.push(since_last(package, zone));
        blocks.extend(pending);
        blocks.extend(gap_note(package));
        let mut body = blocks.join("\n\n");
        if utf16_len(&body) > MAX_BRIEF_CHARS {
            let kept = head(&body, MAX_BRIEF_CHARS - 80).trim_end();
            body = format!("{kept}\n\n…el resto está en la app (#/deliveries/{run})");
        }
        (items, effects, body)
    };
    Draft {
        kind: "brief",
        title,
        body_md: body,
        items,
        proposed_effects,
        snapshot_refs: refs,
        ..Draft::default()
    }
}

impl Template for DailyBrief {
    fn spec(&self) -> &Spec {
        &BRIEF
    }

    fn params(&self, raw: &JsValue) -> Option<JsValue> {
        let parsed = NONE.parse(Some(&raw.to_serde())).ok()?;
        Some(JsValue::from(&parsed))
    }

    fn identity(&self, _: &JsValue) -> JsValue {
        JsValue::Object(Vec::new())
    }

    fn collect<'a>(&'a self, run: &'a RunContext) -> Reply<'a, RunPackage, Error> {
        Box::pin(self.package(run))
    }

    fn render(
        &self,
        run: &RunContext,
        package: &RunPackage,
        _: Option<&JsValue>,
        _: Option<&str>,
    ) -> Draft {
        let data = package
            .sections
            .iter()
            .find(|section| section.id == "brief")
            .map_or(Value::Null, |section| section.data.to_serde());
        render(&data, &run.run_id, &(self.zone)())
    }
}
