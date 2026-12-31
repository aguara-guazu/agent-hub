//! The close of the day: per followed project, the hours, transitions, comments and pushes proposed
//! for the person to approve. A model only contributes the hour estimates.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::schema::{Schema, object};
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::Param;
use serde_json::{Map, Value, json};

use super::{
    JiraGuard, SYNTHESIS_INPUT, clip, day_label, local, local_day_bounds, operation_key, plural,
    proposed_items, section,
};
use crate::Error;
use crate::data::hash;
use crate::error::Result;
use crate::module::Reply;
use crate::schedules::admin::Zone;
use crate::schedules::contract::{
    AttentionLine, Draft, RunContext, RunPackage, Spec, Synthesis, Template,
};
use crate::schedules::hours;
use crate::schedules::store::Ledger;
use crate::sql::{self, jsons, texts};
use crate::store::Store;

const DEFAULT_WORKDAY_HOURS: f64 = 9.0;

static CLOSE: Spec = Spec {
    id: "daily_close",
    version: 1,
    kind: "synthesis",
    scope: "owner",
    min_interval_minutes: 60,
    max_live_per_project: 1,
    max_runtime_ms: 600_000,
    allowed_targets: &["hub_inbox", "app_window", "gmail_self"],
    misfire: "run_once",
    grace_minutes: 0,
    grace_policy: "until_local_time",
    grace_until: Some("22:00"),
    admission_note: "plantilla cierre: propone horas, transiciones y comentarios que solo se \
                     ejecutan si los apruebas; síntesis sin herramientas, entrega solo a ti",
};

static NONE: LazyLock<Schema> = LazyLock::new(|| object(Vec::new()).strict());

/// What the close reads of the activated projects.
pub trait Automation: Send + Sync {
    /// Projects whose delegation is in force.
    fn activated(&self) -> Reply<'_, Vec<AttentionLine>, Error>;

    /// Pushes executable now.
    fn pushes(&self) -> Reply<'_, Vec<AttentionLine>, Error>;
}

pub struct DailyClose {
    pub store: Store,
    pub zone: Zone,
    pub automation: Option<Arc<dyn Automation>>,
    pub jira: Option<Arc<dyn JiraGuard>>,
    /// Hours of the working day of the person; anything not positive means the default.
    pub workday_hours: Arc<dyn Fn() -> Option<f64> + Send + Sync>,
}

/// The rows of one followed project.
struct Read {
    mine: HashSet<String>,
    blocked: Vec<Value>,
    unattributed: i64,
    meetings: Value,
}

struct Followed {
    id: String,
    title: String,
    site: Option<String>,
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn words(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

impl DailyClose {
    async fn followed(&self, activated: Vec<String>) -> Result<Vec<Followed>> {
        let context = &self.store.context;
        let now = context.clock.now_ms();
        sql::write(&context.db, move |transaction| {
            let ledger = Ledger::new(transaction, now);
            let live: HashSet<String> = ledger.status_projects()?.into_iter().collect();
            let query = "SELECT project_id FROM archived_projects";
            let archived = texts(&ledger.sql.query(query, &[])?, "project_id");
            let ids: Vec<&String> = activated
                .iter()
                .filter(|id| live.contains(*id) && !archived.contains(id))
                .collect();
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let query = "SELECT id,title,NULLIF(data->>'jira_site_url','') AS site FROM entities \
                         WHERE kind='project' AND id IN (SELECT value FROM json_each($1)) ORDER BY \
                         title,id";
            let rows = ledger.sql.query(query, &[json!(ids).to_string().into()])?;
            Ok(rows
                .iter()
                .map(|row| Followed {
                    id: row.text("id").unwrap_or_default().to_owned(),
                    title: row.text("title").unwrap_or_default().to_owned(),
                    site: row.text("site").map(str::to_owned),
                })
                .collect())
        })
        .await
    }

    async fn rows(
        &self,
        project: &str,
        account: Option<String>,
        since: String,
        until: String,
        day: (String, String),
    ) -> Result<Read> {
        let id = project.to_owned();
        self.store
            .read(move |sql| {
                let mine = match &account {
                    Some(account) => {
                        let query = "SELECT id FROM tasks WHERE project_id=$1 AND kind='jira' AND \
                                     assignee_account_id=$2";
                        let params = [id.as_str().into(), account.as_str().into()];
                        texts(&sql.query(query, &params)?, "id")
                            .into_iter()
                            .collect()
                    }
                    None => HashSet::new(),
                };
                let span: [Param; 3] = [
                    id.as_str().into(),
                    since.as_str().into(),
                    until.as_str().into(),
                ];
                let blocked = match &account {
                    Some(_) => {
                        let query = "SELECT n.id,n.task_id,t.external_key AS key,t.title,n.text,\
                                     n.updated_at AS at FROM agent_notes n JOIN tasks t ON \
                                     t.id=n.task_id WHERE n.project_id=$1 AND t.kind='jira' AND \
                                     t.status IN ('todo','in_progress','blocked') AND \
                                     n.state='blocked' AND n.updated_at>=$2 AND n.updated_at<$3 \
                                     ORDER BY n.updated_at,n.id";
                        jsons(&sql.query(query, &span)?)?.to_serde()
                    }
                    None => json!([]),
                };
                let query = "SELECT count(*) AS n FROM agent_notes WHERE project_id=$1 AND \
                             task_id IS NULL AND updated_at>=$2 AND updated_at<$3";
                let counted = sql.query(query, &span)?;
                let at = "strftime('%Y-%m-%dT%H:%M:%fZ',e.data->>'occurred_at')";
                let query = format!(
                    "SELECT e.title,{at} AS at FROM entities e JOIN links l ON l.from_id=e.id AND \
                     l.to_id=$1 AND l.type='project' WHERE e.kind='event' AND \
                     COALESCE(e.data->>'status','')<>'cancelled' AND {at}>=$2 AND {at}<$3 ORDER BY \
                     at"
                );
                let params = [id.as_str().into(), day.0.into(), day.1.into()];
                Ok(Read {
                    mine,
                    blocked: list(&blocked).to_vec(),
                    unattributed: counted
                        .first()
                        .and_then(|row| row.number("n"))
                        .unwrap_or_default() as i64,
                    meetings: jsons(&sql.query(&query, &params)?)?.to_serde(),
                })
            })
            .await
    }

    /// Candidates confirmed against Jira; one reassigned elsewhere drops out.
    async fn confirm(&self, account: Option<&str>, keys: &[String]) -> Map<String, Value> {
        let mut confirmed = Map::new();
        for key in keys {
            let (Some(account), Some(jira)) = (account, &self.jira) else {
                confirmed.insert(key.clone(), json!("unverified"));
                continue;
            };
            let (assignee, verified) = jira.assignee_of(key).await.unwrap_or_default();
            let same = assignee.as_deref() == Some(account);
            if verified && !same {
                continue;
            }
            let assignment = if verified { "verified" } else { "unverified" };
            confirmed.insert(key.clone(), json!(assignment));
        }
        confirmed
    }

    async fn project(
        &self,
        followed: Followed,
        account: Option<&str>,
        window: (&str, &str),
        day: (String, String),
    ) -> Result<Value> {
        let (since, until) = window;
        let mut inputs = match account {
            Some(_) => Some(hours::collect_inputs(&self.store, &followed.id, since, until).await?),
            None => None,
        };
        let account_id = account.map(str::to_owned);
        let read = self
            .rows(
                &followed.id,
                account_id,
                since.to_owned(),
                until.to_owned(),
                day,
            )
            .await?;
        let mine = |row: &Value| read.mine.contains(words(&row["task_id"]));
        let mut tasks: Vec<Value> = inputs
            .as_ref()
            .map(|inputs| list(&inputs["tasks"]).to_vec())
            .unwrap_or_default();
        tasks.retain(|task| mine(task));
        let mut keys: Vec<String> = Vec::new();
        let candidates = read.blocked.iter().filter(|note| mine(note));
        for row in tasks.iter().chain(candidates) {
            let key = words(&row["key"]).to_owned();
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        let confirmed = self.confirm(account, &keys).await;
        tasks.retain(|task| confirmed.contains_key(words(&task["key"])));
        if let Some(inputs) = &mut inputs {
            inputs["tasks"] = Value::Array(tasks);
        }
        let comments: Vec<Value> = read
            .blocked
            .iter()
            .filter_map(|note| {
                let assignment = confirmed.get(words(&note["key"]))?;
                let mut note = note.clone();
                note["assignment"] = assignment.clone();
                Some(note)
            })
            .collect();
        Ok(json!({
            "project_id": followed.id,
            "title": followed.title,
            "site": followed.site,
            "hours": inputs,
            "assignments": confirmed,
            "comments": comments,
            "unattributed_notes": read.unattributed,
            "meetings": read.meetings,
        }))
    }

    /// Only activated projects and only issues the mirror assigns to the person. Without their Jira
    /// identity no write candidate is produced and the gap is told.
    pub(crate) async fn package(&self, run: &RunContext) -> Result<Value> {
        let zone = (self.zone)();
        let mut gaps = Vec::new();
        let now = self.store.context.clock.now_ms();
        let until = iso_string(now).unwrap_or_default();
        let bounds = local_day_bounds(&run.scheduled_for, &zone);
        let (start, end) = bounds.ok_or_else(|| Error::Refused(ContractError::internal()))?;
        let iso = |instant: i64| iso_string(instant).unwrap_or_default();
        let day = (iso(start), iso(end));
        // The window reaches further back than the local day only when a close was skipped.
        let extended = run
            .extend_from
            .as_deref()
            .and_then(parse_date)
            .filter(|from| *from < start)
            .map(iso);
        let since = extended.clone().unwrap_or_else(|| day.0.clone());
        let activated = match &self.automation {
            Some(automation) => automation.activated().await.ok(),
            None => None,
        };
        if activated.is_none() {
            gaps.push("proyectos activados");
        }
        let activated = activated
            .unwrap_or_default()
            .into_iter()
            .map(|line| line.project_id.unwrap_or(line.reference))
            .collect::<Vec<_>>();
        let account = match &self.jira {
            Some(jira) => jira.owner_account_id().await.ok().flatten(),
            None => None,
        };
        let known = account.as_deref().filter(|account| !account.is_empty());
        if known.is_none() {
            gaps.push("identidad de Jira del dueño");
        }
        let followed = self.followed(activated).await?;
        let ids: Vec<String> = followed.iter().map(|project| project.id.clone()).collect();
        let mut projects = Vec::new();
        for project in followed {
            let window = (since.as_str(), until.as_str());
            projects.push(self.project(project, known, window, day.clone()).await?);
        }
        let pushes = match &self.automation {
            Some(automation) => automation.pushes().await.ok(),
            None => None,
        };
        if pushes.is_none() {
            gaps.push("pushes pendientes");
        }
        let pushes: Vec<Value> = proposed_items(pushes.unwrap_or_default())
            .into_iter()
            .filter(|item| ids.contains(&item.project_id))
            .map(|item| {
                let mut push = json!({
                    "project_id": item.project_id,
                    "kind": item.kind,
                    "summary": item.summary,
                    "effect": item.effect.to_serde(),
                    "effect_digest": item.effect_digest,
                });
                if let Some(estimate) = item.estimate_id {
                    push["estimate_id"] = json!(estimate);
                }
                push
            })
            .collect();
        let workday = (self.workday_hours)().filter(|hours| *hours > 0.0);
        let workday = (workday.unwrap_or(DEFAULT_WORKDAY_HOURS) * 3600.0).round() as i64;
        Ok(json!({
            "scheduled_for": run.scheduled_for,
            "window": { "since": since, "until": until },
            "owner_account_id": account,
            "extended_from": extended,
            "projects": projects,
            "pushes": pushes,
            "gaps": gaps,
            "workday_seconds": workday,
        }))
    }
}

/// The hour inputs a model may see: a remote one gets none of the projects that opt out.
fn visible(package: &Value, remote: bool) -> Value {
    let with_hours = || {
        list(&package["projects"])
            .iter()
            .filter(|project| !project["hours"].is_null())
    };
    let excluded =
        |project: &Value| remote && project["hours"]["project"]["remote_excluded"] == true;
    let projects: Vec<Value> = with_hours()
        .filter(|project| !excluded(project))
        .map(|project| {
            let mut told = hours::payload(&project["hours"]);
            told["meetings"] = project["meetings"].clone();
            told
        })
        .collect();
    let skipped: Vec<&Value> = with_hours()
        .filter(|project| excluded(project))
        .map(|project| &project["project_id"])
        .collect();
    json!({ "projects": projects, "skipped_remote": skipped })
}

fn has_tasks(payload: &Value) -> bool {
    list(&payload["projects"])
        .iter()
        .any(|project| !list(&project["tasks"]).is_empty())
}

/// The items of the close, numbered in one sequence so that a reply like «1,3» is unambiguous.
#[derive(Default)]
struct Items {
    public: Vec<JsValue>,
    effects: Vec<JsValue>,
}

impl Items {
    fn push(
        &mut self,
        project: &Value,
        kind: &str,
        summary: &str,
        effect: Value,
        estimate: Option<&str>,
    ) -> usize {
        let ordinal = self.public.len() + 1;
        let effect = JsValue::from(&effect);
        let mut item = json!({
            "ordinal": ordinal,
            "kind": kind,
            "project_id": project["project_id"],
            "summary": summary,
            "effect_digest": hash(&effect),
        });
        if let Some(key) = operation_key(&effect, kind) {
            item["operation_key"] = json!(key);
        }
        if let Some(estimate) = estimate {
            item["estimate_id"] = json!(estimate);
        }
        self.public.push(JsValue::from(&item));
        let entry = vec![
            ("ordinal".into(), JsValue::from(&json!(ordinal))),
            ("effect".into(), effect),
        ];
        self.effects.push(JsValue::Object(entry));
        ordinal
    }
}

fn confidence(level: &str) -> &'static str {
    match level {
        "high" => "alta",
        "medium" => "media",
        _ => "baja",
    }
}

/// Deterministic rendering of a collected close; each effect carries exactly what would be sent.
pub fn render(
    package: &Value,
    answer: Option<&Value>,
    model: Option<&str>,
    run: &str,
    zone: &str,
) -> Draft {
    let scheduled = words(&package["scheduled_for"]);
    let title = format!(
        "Cierre · {} · {}",
        day_label(scheduled, zone),
        local(scheduled, zone).time
    );
    let marker = format!(
        "Estimación aprobada vía Agent Hub · cierre {}",
        local(scheduled, zone).date
    );
    let account = &package["owner_account_id"];
    let mut items = Items::default();
    let mut estimates = Vec::new();
    let mut blocks = Vec::new();
    let (mut total, mut tickets) = (0, 0);
    for project in list(&package["projects"]) {
        let mut lines: Vec<String> = Vec::new();
        let drafts = match &project["hours"] {
            Value::Null => Vec::new(),
            inputs => hours::finish(inputs, answer, model),
        };
        let task_of = |draft: &Value| {
            list(&project["hours"]["tasks"])
                .iter()
                .find(|task| task["task_id"] == draft["task_id"])
        };
        let flag = |assignment: &Value| match assignment == "unverified" {
            true => " · asignación sin verificar",
            false => "",
        };
        let site = |task: &Value| match words(&task["site"]) {
            "" => project["site"].clone(),
            site => json!(site),
        };
        if !drafts.is_empty() {
            lines.push("_Estimación del agente, no medición._".into());
        }
        for draft in &drafts {
            let Some(task) = task_of(draft) else { continue };
            let key = words(&task["key"]);
            let id = hours::estimate_id(run, words(&draft["task_id"]));
            let seconds = draft["estimated_seconds"].as_i64().unwrap_or_default();
            let assumptions: Vec<String> = list(&draft["assumptions"])
                .iter()
                .map(|assumption| clip(words(assumption), 160))
                .collect();
            let assumed = match assumptions.is_empty() {
                true => "ninguno".to_owned(),
                false => assumptions.join("; "),
            };
            let adjusted = match draft["adjusted_by_corrections"] == true {
                true => " · ajustada por tus correcciones anteriores",
                false => "",
            };
            let detail = format!(
                "{key} {} — Estimación del agente: {} · confianza {} · Base: {} · Supuestos: \
                 {assumed} · Cambiaría si: {}{adjusted}{}",
                clip(words(&task["title"]), 120),
                hours::format_hours(seconds as f64),
                confidence(words(&draft["confidence"])),
                clip(words(&draft["basis"]), 300),
                clip(words(&draft["changes_if"]), 200),
                flag(&project["assignments"][key]),
            );
            let effect = json!({
                "kind": "jira_worklog",
                "site": site(task),
                "issue_key": task["key"],
                "account_id": account,
                "seconds": seconds,
                "started": project["hours"]["window"]["since"],
                "marker": marker,
                "estimate_id": id,
            });
            let ordinal = items.push(project, "jira_worklog", &detail, effect, Some(&id));
            lines.push(format!("{ordinal}. {detail}"));
            total += seconds;
            tickets += 1;
        }
        for draft in &drafts {
            let Some(task) = task_of(draft).filter(|_| !draft["transition"].is_null()) else {
                continue;
            };
            let key = words(&task["key"]);
            let text = format!(
                "{key} → estado final (categoría Hecho) · Evidencia: {}{}",
                clip(words(&draft["transition"]["basis"]), 200),
                flag(&project["assignments"][key]),
            );
            let evidence = match &task["notes"][0]["id"] {
                Value::Null => &task["task_id"],
                note => note,
            };
            let effect = json!({
                "kind": "jira_transition",
                "site": site(task),
                "issue_key": task["key"],
                "account_id": account,
                "to_category": "done",
                "to_name": null,
                "evidence_ref": evidence,
            });
            let ordinal = items.push(project, "jira_transition", &text, effect, None);
            lines.push(format!("{ordinal}. {text}"));
        }
        for note in list(&project["comments"]) {
            let comment = clip(words(&note["text"]), 300);
            let text = format!(
                "{} comentar en Jira (desde tu nota de {}): \"{comment}\"{}",
                words(&note["key"]),
                local(words(&note["at"]), zone).time,
                flag(&note["assignment"]),
            );
            let effect = json!({
                "kind": "jira_comment",
                "site": project["site"],
                "issue_key": note["key"],
                "account_id": account,
                "text": comment,
                "evidence_ref": note["id"],
            });
            let ordinal = items.push(project, "jira_comment", &text, effect, None);
            lines.push(format!("{ordinal}. {text}"));
        }
        for push in list(&package["pushes"]) {
            if push["project_id"] != project["project_id"] {
                continue;
            }
            let summary = words(&push["summary"]);
            let effect = push["effect"].clone();
            let ordinal = items.push(project, "git_push", summary, effect, None);
            lines.push(format!("{ordinal}. {summary}"));
        }
        let unattributed = project["unattributed_notes"].as_i64().unwrap_or_default();
        if unattributed != 0 {
            let notes = plural(unattributed, "nota sin task_id", "notas sin task_id");
            lines.push(format!(
                "_{notes}: no se pueden atribuir horas a un ticket._"
            ));
        }
        if drafts.is_empty() && !list(&project["hours"]["tasks"]).is_empty() {
            lines.push(
                "_Horas no estimadas ni transiciones propuestas: no hay un modelo permitido para \
                 estos datos._"
                    .into(),
            );
        }
        if !lines.is_empty() {
            blocks.push(format!(
                "### {}\n{}",
                words(&project["title"]),
                lines.join("\n")
            ));
        }
        estimates.extend(drafts);
    }
    let mut gaps: Vec<&str> = Vec::new();
    for gap in list(&package["gaps"]).iter().map(words) {
        if !gaps.contains(&gap) {
            gaps.push(gap);
        }
    }
    let gaps = (!gaps.is_empty()).then(|| format!("_Sin datos de: {}._", gaps.join(", ")));
    let mut body = vec![format!("# {title}")];
    if items.public.is_empty() && blocks.is_empty() {
        body.push(String::new());
        body.push("Sin actividad registrada hoy; nada para proponer.".into());
    } else {
        body.push("Responde para ejecutar · vence hoy 23:59".into());
        if let Some(from) = package["extended_from"].as_str() {
            let day = day_label(from, zone);
            body.push(format!("Incluye desde {day}, cuyo cierre no corrió."));
        }
        body.push(String::new());
        body.extend(blocks);
        if tickets != 0 {
            body.push(String::new());
            body.push(format!(
                "Total estimado: {} en {}",
                hours::format_hours(total as f64),
                plural(tickets, "ticket", "tickets")
            ));
            if total > package["workday_seconds"].as_i64().unwrap_or_default() {
                body.push("Atención: supera tu jornada configurada.".into());
            }
        }
    }
    body.extend(gaps);
    let writers = match estimates.is_empty() {
        true => Vec::new(),
        false => vec![hours::writer(run, estimates)],
    };
    Draft {
        kind: "close",
        title,
        body_md: body.join("\n"),
        items: items.public,
        proposed_effects: items.effects,
        writers,
        ..Draft::default()
    }
}

impl Template for DailyClose {
    fn spec(&self) -> &Spec {
        &CLOSE
    }

    fn params(&self, raw: &JsValue) -> Option<JsValue> {
        let parsed = NONE.parse(Some(&raw.to_serde())).ok()?;
        Some(JsValue::from(&parsed))
    }

    fn identity(&self, _: &JsValue) -> JsValue {
        JsValue::Object(Vec::new())
    }

    fn collect<'a>(&'a self, run: &'a RunContext) -> Reply<'a, RunPackage, Error> {
        Box::pin(async move {
            let package = self.package(run).await?;
            let told = visible(&package, true);
            let until = words(&package["window"]["until"]);
            let projects = list(&package["projects"]);
            Ok(RunPackage {
                project_ids: projects
                    .iter()
                    .map(|project| words(&project["project_id"]).to_owned())
                    .collect(),
                remote_allowed: has_tasks(&told),
                sections: vec![
                    section("hours", "Hours by project", &told, until, true),
                    section("close", "Cierre", &package, until, false),
                ],
            })
        })
    }

    fn synthesis(&self, package: &RunPackage) -> Option<Synthesis> {
        let close = super::data_of(package, "close");
        has_tasks(&visible(&close, true)).then(|| Synthesis {
            system: hours::SYSTEM,
            output: JsValue::from(&hours::output_schema()),
            max_input_chars: SYNTHESIS_INPUT,
        })
    }

    fn accepts(&self, answer: &JsValue) -> bool {
        hours::parsed(answer).is_some()
    }

    fn render(
        &self,
        run: &RunContext,
        package: &RunPackage,
        synthesis: Option<&JsValue>,
        model: Option<&str>,
    ) -> Draft {
        let close = super::data_of(package, "close");
        let answer = synthesis.and_then(hours::parsed);
        render(&close, answer.as_ref(), model, &run.run_id, &(self.zone)())
    }
}
