//! Admission and changes of schedules. No rule reads instructions or titles.

use std::sync::Arc;

use hub_contracts::ContractError;
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::{Param, Row, Transaction};

use super::contract::{
    Availabilities, Availability, Effects, RUN_PROFILE_CLIS, Template, Templates,
};
use super::store::{
    Constraint, Event, Ledger, NewRun, NewSchedule, RunFilter, RunRow, ScheduleRow, snapshot_of,
    target_key,
};
use super::time::{Recurrence, local_iso, next_occurrence};
use crate::agents::access::iso;
use crate::data::{Data, js, new_id, object, string, truthy};
use crate::error::{Error, Result};
use crate::module::Reply;
use crate::sql::{json, jsons, one};
use crate::store::Store;
use crate::{AgentContext, Scope};

const MAX_PER_AGENT: f64 = 20.0;
const MAX_PER_OWNER: f64 = 100.0;
const MAX_ONCE_DAYS: i64 = 366;
const DAY_MS: i64 = 86_400_000;
/// How long a cancellation of the person can be undone.
const RESTORE_WINDOW_MS: i64 = 10 * 60_000;

/// The name of the zone of the computer, read again on every use.
pub type Zone = Arc<dyn Fn() -> String + Send + Sync>;

/// What a change asks of the clock.
pub trait Waker: Send + Sync {
    /// A change may have left work due.
    fn wake(&self);
    /// Aborts the run in course of a schedule that was cancelled.
    fn stop_run<'a>(&'a self, schedule: &'a str) -> Reply<'a, (), Error>;
}

/// Who changes a schedule: an agent through the tools, or the person through the app.
#[derive(Clone, Debug)]
pub enum Principal {
    Agent(AgentContext),
    Human(String),
}

impl Principal {
    fn kind(&self) -> &'static str {
        match self {
            Self::Agent(_) => "agent",
            Self::Human(_) => "human",
        }
    }

    fn reference(&self) -> String {
        match self {
            Self::Agent(agent) => agent.agent_id.clone(),
            Self::Human(reference) => reference.clone(),
        }
    }

    fn agent(&self) -> Option<&AgentContext> {
        match self {
            Self::Agent(agent) => Some(agent),
            Self::Human(_) => None,
        }
    }
}

/// A refusal with a closed code, which also leads its text.
pub fn refused(status: u16, code: &str, message: &str) -> Error {
    Error::Refused(ContractError::coded(
        status,
        format!("{code}: {message}"),
        code,
    ))
}

fn missing_schedule() -> Error {
    refused(404, "schedule_not_found", "El schedule no existe.")
}

fn stale() -> Error {
    refused(409, "stale_revision", "El schedule cambió; leelo de nuevo.")
}

/// What an operation reads and writes in one transaction.
#[derive(Clone)]
struct Work {
    templates: Arc<Templates>,
    zone: String,
    now_ms: i64,
    automations: bool,
    availability: Availabilities,
}

#[derive(Clone)]
pub struct Admin {
    pub store: Store,
    pub templates: Arc<Templates>,
    pub effects: Option<Arc<dyn Effects>>,
    pub zone: Zone,
    pub waker: Arc<dyn Waker>,
}

/// The fields of a validated input.
fn text(input: &JsValue, name: &str) -> Option<String> {
    string(input.get(name))
}

fn given<'a>(input: &'a JsValue, name: &str) -> Option<&'a JsValue> {
    input.get(name)
}

fn strings(value: Option<&JsValue>) -> Vec<String> {
    match value {
        Some(JsValue::Array(items)) => items.iter().filter_map(|item| string(Some(item))).collect(),
        _ => Vec::new(),
    }
}

fn external(target: &str) -> bool {
    target == "gmail_self" || target == "slack_self"
}

fn row_json(row: Option<Row>) -> Result<JsValue> {
    row.as_ref().map_or(Ok(JsValue::Null), json)
}

/// The availability of the outside targets as the listings give it.
fn availability_json(availability: &Availabilities) -> JsValue {
    let one = |target: &Availability| {
        let mut answer = Data::default();
        answer.put("available".into(), JsValue::Bool(target.available));
        if let Some(reason) = &target.reason {
            answer.put("reason".into(), js(reason.as_str()));
        }
        if let Some(destination) = &target.destination {
            answer.put("destination".into(), js(destination.as_str()));
        }
        answer.into_value()
    };
    object([
        ("gmail_self", one(&availability.gmail_self)),
        ("slack_self", one(&availability.slack_self)),
    ])
}

impl Work {
    fn template(&self, id: &str) -> Option<&Arc<dyn Template>> {
        self.templates
            .iter()
            .find(|template| template.spec().id == id)
    }

    fn ledger<'a, 'b>(&self, sql: &'a Transaction<'b>) -> Ledger<'a, 'b> {
        Ledger::new(sql, self.now_ms)
    }

    fn require_automations(&self) -> Result<()> {
        if self.automations {
            return Ok(());
        }
        let message = "Las automatizaciones están desactivadas en Ajustes.";
        Err(refused(409, "automations_disabled", message))
    }

    fn check_recurrence(&self, value: &JsValue, min_interval: i64) -> Result<()> {
        match Recurrence::read(value) {
            Some(Recurrence::Interval { minutes }) if minutes < min_interval => Err(refused(
                400,
                "interval_too_short",
                &format!("El intervalo mínimo de esta plantilla es de {min_interval} minutos."),
            )),
            Some(Recurrence::Once { at }) => {
                let at = parse_date(&at);
                match at.filter(|&at| at > self.now_ms) {
                    None => Err(refused(
                        400,
                        "once_in_past",
                        "La ejecución única debe ser en el futuro.",
                    )),
                    Some(at) if at - self.now_ms > MAX_ONCE_DAYS * DAY_MS => Err(refused(
                        400,
                        "once_too_far",
                        &format!("La ejecución única debe ser dentro de {MAX_ONCE_DAYS} días."),
                    )),
                    Some(_) => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    fn first_run(&self, recurrence: &JsValue) -> Option<String> {
        let recurrence = Recurrence::read(recurrence)?;
        iso_string(next_occurrence(&recurrence, self.now_ms, &self.zone, None)?)
    }

    fn check_expiry(&self, expires_at: Option<&JsValue>) -> Result<()> {
        let Some(expires_at) = expires_at.filter(|value| truthy(Some(value))) else {
            return Ok(());
        };
        let at = string(Some(expires_at)).and_then(|at| parse_date(&at));
        match at {
            Some(at) if at > self.now_ms => Ok(()),
            _ => Err(refused(
                400,
                "expires_in_past",
                "expires_at debe ser futuro.",
            )),
        }
    }

    fn check_delivery(&self, delivery: &[String], allowed: &[&str]) -> Result<()> {
        for target in delivery {
            if !allowed.contains(&target.as_str()) {
                let message = format!("La plantilla no admite el destino {target}.");
                return Err(refused(400, "delivery_not_allowed", &message));
            }
        }
        for target in delivery.iter().filter(|target| external(target)) {
            let of = self.availability.of(target);
            if !of.is_some_and(|of| of.available) {
                let reason = of
                    .and_then(|of| of.reason.as_deref())
                    .filter(|reason| !reason.is_empty())
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default();
                let message = format!("El destino {target} no está disponible{reason}.");
                return Err(refused(409, "delivery_unavailable", &message));
            }
        }
        Ok(())
    }

    fn local(&self, at: &Option<String>) -> Option<String> {
        local_iso(parse_date(at.as_deref()?)?, &self.zone)
    }

    /// The schedule as the app and the agents see it.
    fn view(&self, sql: &Transaction<'_>, row: &ScheduleRow) -> Result<JsValue> {
        let ledger = self.ledger(sql);
        let last = ledger.last_run_of(&row.id)?;
        let template = self.template(&row.template);
        let delivery = strings(Some(&row.delivery));
        let label = match &row.created_by_session {
            Some(session) => one(
                sql,
                "SELECT agent_label FROM agent_sessions WHERE id=$1",
                &[session.as_str().into()],
            )?
            .and_then(|found| found.text("agent_label").map(str::to_owned)),
            None => None,
        };
        let paused_at = match row.state == "paused" {
            true => ledger.last_paused_at(&row.id)?,
            false => None,
        };
        let unavailable = delivery
            .iter()
            .filter(|target| external(target))
            .filter(|target| !self.availability.of(target).is_some_and(|of| of.available))
            .map(|target| js(target.as_str()))
            .collect();
        let allowed = template.map_or(&["hub_inbox", "app_window"][..], |template| {
            template.spec().allowed_targets
        });
        let label = label.unwrap_or_else(|| {
            match row.created_by_kind.as_str() {
                "human" => "Persona",
                "system" => "Hub",
                _ => "Agente",
            }
            .to_owned()
        });
        let text = |value: &str| js(value);
        let maybe = |value: &Option<String>| js(value.clone());
        let mut view = Data::default();
        let mut put = |key: &str, value: JsValue| view.put(key.into(), value);
        put("id", text(&row.id));
        put("scope", text(&row.scope));
        put("project_id", maybe(&row.project_id));
        put("template", text(&row.template));
        put("template_version", JsValue::Number(row.template_version));
        put("kind", text(&row.kind));
        put("title", text(&row.title));
        put("recurrence", row.recurrence.clone());
        put("timezone", text(&self.zone));
        put("next_run_at", maybe(&row.next_run_at));
        put("next_run_local", js(self.local(&row.next_run_at)));
        put("delivery", row.delivery.clone());
        put("delivery_unavailable", JsValue::Array(unavailable));
        put(
            "delivery_allowed",
            JsValue::Array(allowed.iter().map(|target| js(*target)).collect()),
        );
        put("state", text(&row.state));
        put("paused_by", maybe(&row.paused_by));
        put("revision", JsValue::Number(row.revision));
        put("human_override", row.human_override.clone());
        put(
            "created_by",
            object([
                ("kind", text(&row.created_by_kind)),
                ("agent_id", maybe(&row.created_by_agent)),
                ("label", text(&label)),
            ]),
        );
        put(
            "admission_note",
            text(template.map_or("", |template| template.spec().admission_note)),
        );
        if let Some(last) = &last {
            put("last_run", last_run(last));
            if last.state == "deferred" {
                put("deferred", deferred(last));
            }
        }
        if let Some(paused_at) = paused_at.filter(|at| !at.is_empty()) {
            put("paused_at", text(&paused_at));
        }
        Ok(view.into_value())
    }

    /// The sentence an agent repeats in its chat, so the person learns of every change.
    fn announce(&self, verb: &str, row: &ScheduleRow) -> String {
        let when = match self.local(&row.next_run_at) {
            Some(next) => format!("próxima ejecución {next} ({})", self.zone),
            None => "sin próxima ejecución".to_owned(),
        };
        format!(
            "{verb} «{}» ({}): {when}; entrega en {}. Se puede ver, pausar o cancelar en \
             Programaciones.",
            row.title,
            row.template,
            strings(Some(&row.delivery)).join(", ")
        )
    }

    fn answer(&self, sql: &Transaction<'_>, verb: &str, row: &ScheduleRow) -> Result<JsValue> {
        Ok(object([
            ("schedule", self.view(sql, row)?),
            ("announce", js(self.announce(verb, row))),
        ]))
    }

    /// A schedule that is still active or paused, at the expected revision when one is given.
    fn mutable(
        &self,
        ledger: &Ledger<'_, '_>,
        id: &str,
        revision: Option<f64>,
    ) -> Result<ScheduleRow> {
        let row = ledger.schedule(id)?.ok_or_else(missing_schedule)?;
        if !["active", "paused"].contains(&row.state.as_str()) {
            let message = format!("El schedule está {}.", row.state);
            return Err(refused(409, "schedule_closed", &message));
        }
        if revision.is_some_and(|revision| row.revision != revision) {
            return Err(stale());
        }
        Ok(row)
    }

    fn event(
        &self,
        ledger: &Ledger<'_, '_>,
        kind: &str,
        schedule: &str,
        actor: &Principal,
        request: Option<&str>,
        payload: JsValue,
    ) -> Result<()> {
        ledger.add_event(&Event {
            kind,
            schedule_id: Some(schedule),
            run_id: None,
            actor_kind: actor.kind(),
            actor_ref: Some(&actor.reference()),
            request_id: request,
            payload,
        })
    }
}

fn last_run(last: &RunRow) -> JsValue {
    let mut run = Data::default();
    run.put("id".into(), js(last.id.as_str()));
    run.put("state".into(), js(last.state.as_str()));
    run.put("scheduled_for".into(), js(last.scheduled_for.as_str()));
    run.put("trigger".into(), js(last.trigger.as_str()));
    for (key, value) in [
        ("skip_reason", &last.skip_reason),
        ("deferred_reason", &last.deferred_reason),
    ] {
        if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
            run.put(key.into(), js(value));
        }
    }
    run.into_value()
}

fn deferred(last: &RunRow) -> JsValue {
    object([
        (
            "reason",
            js(last.deferred_reason.as_deref().unwrap_or("quota")),
        ),
        (
            "resets_at",
            last.quota
                .get("resets_at")
                .cloned()
                .unwrap_or(JsValue::Null),
        ),
        ("next_attempt_at", js(last.next_attempt_at.clone())),
    ])
}

fn public_run(run: &RunRow) -> JsValue {
    let maybe = |value: &Option<String>| js(value.clone());
    object([
        ("id", js(run.id.as_str())),
        ("schedule_id", js(run.schedule_id.as_str())),
        ("scheduled_for", js(run.scheduled_for.as_str())),
        ("trigger", js(run.trigger.as_str())),
        ("state", js(run.state.as_str())),
        ("phase", js(run.phase.as_str())),
        ("skip_reason", maybe(&run.skip_reason)),
        ("deferred_reason", maybe(&run.deferred_reason)),
        ("next_attempt_at", maybe(&run.next_attempt_at)),
        ("error_code", maybe(&run.error_code)),
        ("continuity", maybe(&run.continuity)),
        ("started_at", maybe(&run.started_at)),
        ("finished_at", maybe(&run.finished_at)),
    ])
}

/// Artifact, deliveries and public item states of a run; never codes or private effects.
fn run_detail(ledger: &Ledger<'_, '_>, scope: &Scope, id: &str) -> Result<JsValue> {
    let run = ledger
        .run(id)?
        .ok_or_else(|| refused(404, "run_not_found", "La ejecución no existe."))?;
    let artifact = row_json(ledger.artifact_of_run(id)?)?;
    let items = match artifact.get("items") {
        Some(JsValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let estimate_of = |item: &JsValue| string(item.get("estimate_id")).filter(|id| !id.is_empty());
    let ids: Vec<String> = items.iter().filter_map(estimate_of).collect();
    let estimates = ledger.estimates_by_id(&ids)?;
    let with_estimate = |item: &JsValue| -> Result<JsValue> {
        let id = estimate_of(item);
        let row = estimates
            .iter()
            .find(|row| row.text("id") == id.as_deref() && id.is_some());
        let Some(row) = row else {
            return Ok(item.clone());
        };
        let mut estimate = Data::new(Some(&json(row)?));
        estimate.put("label".into(), js("estimación"));
        let mut item = Data::new(Some(item));
        item.put("estimate".into(), estimate.into_value());
        Ok(item.into_value())
    };
    let artifact = match artifact {
        JsValue::Null => JsValue::Null,
        artifact => {
            let field = |key: &str| artifact.get(key).cloned().unwrap_or(JsValue::Null);
            let items = items.iter().map(with_estimate).collect::<Result<_>>()?;
            object([
                ("id", field("id")),
                ("kind", field("kind")),
                ("title", field("title")),
                ("body_md", field("body_md")),
                ("items", JsValue::Array(items)),
                ("read_at", field("read_at")),
            ])
        }
    };
    let decision = ledger.decision_summaries(&[id.to_owned()])?;
    let mut answer = Data::default();
    let mut put = |key: &str, value: JsValue| answer.put(key.into(), value);
    put("run", public_run(&run));
    put(
        "project_id",
        run.definition
            .get("project_id")
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    put("artifact", artifact);
    put("items", jsons(&ledger.item_states(id)?)?);
    if let Some((_, decision)) = decision.into_iter().next() {
        put("decision", decision);
    }
    put("deliveries", jsons(&ledger.deliveries_of(id)?)?);
    put(
        "incidents",
        jsons(&ledger.incidents(scope, Some(id), None, None)?)?,
    );
    Ok(answer.into_value())
}

/// The page of runs with the deliveries and the decision of each.
fn run_list(ledger: &Ledger<'_, '_>, filter: &RunFilter) -> Result<(JsValue, JsValue)> {
    let page = ledger.list_runs(filter)?;
    let ids: Vec<String> = page
        .items
        .iter()
        .map(|row| crate::sql::text(row, "id"))
        .collect();
    let deliveries = ledger.deliveries_for_runs(&ids)?;
    let decisions = ledger.decision_summaries(&ids)?;
    let items = page
        .items
        .iter()
        .zip(&ids)
        .map(|(row, id)| {
            let mut item = Data::new(Some(&json(row)?));
            let of = deliveries
                .iter()
                .filter(|delivery| delivery.text("run_id") == Some(id))
                .map(json)
                .collect::<Result<_>>()?;
            item.put("deliveries".into(), JsValue::Array(of));
            if let Some((_, decision)) = decisions.iter().find(|(run, _)| run == id) {
                item.put("decision".into(), decision.clone());
            }
            Ok(item.into_value())
        })
        .collect::<Result<_>>()?;
    Ok((JsValue::Number(page.total), JsValue::Array(items)))
}

impl Admin {
    async fn availability(&self) -> Availabilities {
        match &self.effects {
            Some(effects) => effects
                .available()
                .await
                .unwrap_or_else(|_| Availabilities::not_connected()),
            None => Availabilities::not_connected(),
        }
    }

    async fn work(&self) -> Work {
        let context = &self.store.context;
        let availability = self.availability().await;
        Work {
            templates: self.templates.clone(),
            zone: (self.zone)(),
            now_ms: context.clock.now_ms(),
            automations: context
                .switches
                .enabled(hub_contracts::modules::ModuleId::Schedules),
            availability,
        }
    }

    async fn write<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Work, &Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let work = self.work().await;
        crate::sql::write(&self.store.context.db, move |sql| run(&work, sql)).await
    }

    async fn read<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Work, &Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let work = self.work().await;
        crate::sql::read(&self.store.context.db, move |sql| run(&work, sql)).await
    }

    fn require_agent(principal: &Principal) -> Result<()> {
        match principal.agent() {
            Some(agent) if RUN_PROFILE_CLIS.contains(&agent.cli_kind.as_str()) => Err(refused(
                403,
                "run_cannot_schedule",
                "Un run no administra schedules.",
            )),
            _ => Ok(()),
        }
    }

    /// `input` is validated by the schema of the tool.
    pub async fn create(&self, principal: Principal, input: JsValue) -> Result<JsValue> {
        Self::require_agent(&principal)?;
        let (answer, created) = self
            .write(move |work, sql| create(work, sql, &principal, &input))
            .await?;
        if created {
            self.waker.wake();
        }
        Ok(answer)
    }

    /// `patch` holds the fields to change.
    pub async fn update(
        &self,
        principal: Principal,
        id: String,
        revision: f64,
        patch: JsValue,
    ) -> Result<JsValue> {
        Self::require_agent(&principal)?;
        let answer = self
            .write(move |work, sql| update(work, sql, &principal, &id, revision, &patch))
            .await?;
        self.waker.wake();
        Ok(answer)
    }

    pub async fn pause(
        &self,
        principal: Principal,
        id: String,
        revision: f64,
        reason: Option<String>,
    ) -> Result<JsValue> {
        Self::require_agent(&principal)?;
        self.write(move |work, sql| {
            let ledger = work.ledger(sql);
            let current = work.mutable(&ledger, &id, Some(revision))?;
            if current.state == "paused" {
                return work.answer(sql, "Ya estaba en pausa", &current);
            }
            let patch = [
                ("state", "paused".into()),
                ("paused_by", principal.kind().into()),
                ("next_run_at", Param::Null),
            ];
            let row = ledger
                .update_schedule(&id, revision, &patch)?
                .ok_or_else(stale)?;
            let payload = reason_payload(reason.as_deref());
            work.event(&ledger, "schedule.paused", &id, &principal, None, payload)?;
            work.answer(sql, "Pausé", &row)
        })
        .await
    }

    pub async fn resume(
        &self,
        principal: Principal,
        id: String,
        revision: f64,
        reason: Option<String>,
    ) -> Result<JsValue> {
        Self::require_agent(&principal)?;
        let (answer, resumed) = self
            .write(move |work, sql| {
                work.require_automations()?;
                let ledger = work.ledger(sql);
                let current = work.mutable(&ledger, &id, Some(revision))?;
                if current.state == "active" {
                    return Ok((work.answer(sql, "Ya estaba activo", &current)?, false));
                }
                let by_other = current.paused_by.as_deref().is_some_and(|by| by != "agent");
                if principal.agent().is_some() && by_other {
                    let message = "Solo la persona puede reanudar este schedule desde la app.";
                    return Err(refused(409, "paused_by_human", message));
                }
                let patch = [
                    ("state", "active".into()),
                    ("paused_by", Param::Null),
                    ("next_run_at", work.first_run(&current.recurrence).into()),
                ];
                let row = ledger
                    .update_schedule(&id, revision, &patch)?
                    .ok_or_else(stale)?;
                let payload = reason_payload(reason.as_deref());
                work.event(&ledger, "schedule.resumed", &id, &principal, None, payload)?;
                Ok((work.answer(sql, "Reanudé", &row)?, true))
            })
            .await?;
        if resumed {
            self.waker.wake();
        }
        Ok(answer)
    }

    /// `constraint` is honored for a person only: it keeps the goal from being created again.
    pub async fn cancel(
        &self,
        principal: Principal,
        id: String,
        revision: f64,
        reason: Option<String>,
        constraint: Option<String>,
    ) -> Result<JsValue> {
        Self::require_agent(&principal)?;
        let schedule = id.clone();
        let row = self
            .write(move |work, sql| {
                cancel(
                    work,
                    sql,
                    &principal,
                    &schedule,
                    revision,
                    reason.as_deref(),
                    constraint.as_deref(),
                )
            })
            .await?;
        self.waker.stop_run(&id).await?;
        self.read(move |work, sql| work.answer(sql, "Cancelé", &row))
            .await
    }

    /// Undoes a cancellation of the person while its window lasts.
    pub async fn restore_cancelled(
        &self,
        principal: Principal,
        id: String,
        revision: f64,
    ) -> Result<JsValue> {
        if principal.agent().is_some() {
            let message = "Solo la persona puede deshacer una cancelación, desde la app.";
            return Err(refused(403, "restore_human_only", message));
        }
        let (answer, active) = self
            .write(move |work, sql| restore(work, sql, &principal, &id, revision))
            .await?;
        if active {
            self.waker.wake();
        }
        Ok(answer)
    }

    pub async fn run_now(
        &self,
        principal: Principal,
        id: String,
        request: String,
    ) -> Result<JsValue> {
        Self::require_agent(&principal)?;
        let (answer, created) = self
            .write(move |work, sql| run_now(work, sql, &principal, &id, &request))
            .await?;
        if created {
            self.waker.wake();
        }
        Ok(answer)
    }

    pub async fn list(
        &self,
        principal: Principal,
        scope: Scope,
        filter: JsValue,
    ) -> Result<JsValue> {
        self.read(move |work, sql| {
            let number = |name: &str| match filter.get(name) {
                Some(JsValue::Number(number)) => *number as i64,
                _ => 0,
            };
            let mine = truthy(filter.get("created_by_me"));
            let agent = principal.agent().filter(|_| mine);
            let (rows, total) = work.ledger(sql).list_schedules(
                &scope,
                text(&filter, "project_id").as_deref(),
                text(&filter, "state").as_deref(),
                agent.map(|agent| agent.agent_id.as_str()),
                number("limit"),
                number("offset"),
            )?;
            let items = rows
                .iter()
                .map(|row| work.view(sql, row))
                .collect::<Result<_>>()?;
            Ok(object([
                ("items", JsValue::Array(items)),
                ("total", JsValue::Number(total)),
                ("limit", JsValue::Number(number("limit") as f64)),
                ("offset", JsValue::Number(number("offset") as f64)),
                ("delivery_available", availability_json(&work.availability)),
            ]))
        })
        .await
    }

    pub async fn get(&self, scope: Scope, id: String, runs: i64) -> Result<JsValue> {
        self.read(move |work, sql| {
            let ledger = work.ledger(sql);
            let row = ledger.schedule(&id)?.ok_or_else(missing_schedule)?;
            let (_, recent) = match runs {
                0 => (JsValue::Null, JsValue::Array(Vec::new())),
                runs => run_list_plain(&ledger, &id, runs)?,
            };
            let last = match &recent {
                JsValue::Array(items) => items.first(),
                _ => None,
            };
            let artifact_run = last
                .filter(|last| truthy(last.get("artifact_id")))
                .and_then(|last| string(last.get("id")));
            let mut answer = Data::default();
            answer.put("schedule".into(), work.view(sql, &row)?);
            answer.put("runs".into(), recent.clone());
            let incidents = ledger.incidents(&scope, None, Some(&id), None)?;
            answer.put("incidents".into(), jsons(&incidents)?);
            if let Some(run) = artifact_run {
                answer.put("last_artifact".into(), run_detail(&ledger, &scope, &run)?);
            }
            Ok(answer.into_value())
        })
        .await
    }

    pub async fn run_detail(&self, scope: Scope, run: String) -> Result<JsValue> {
        self.read(move |work, sql| run_detail(&work.ledger(sql), &scope, &run))
            .await
    }

    /// The list of the app: `total` and `items`.
    pub async fn run_list(&self, mut filter: RunFilter, scope: Scope) -> Result<JsValue> {
        filter.visible_only = Some(scope);
        self.read(move |work, sql| {
            let (total, items) = run_list(&work.ledger(sql), &filter)?;
            Ok(object([("total", total), ("items", items)]))
        })
        .await
    }

    /// The `schedule_runs` tool: one run in full, or a page of them with the incidents.
    pub async fn runs(&self, scope: Scope, input: JsValue) -> Result<JsValue> {
        if let Some(run) = text(&input, "run_id").filter(|run| !run.is_empty()) {
            return self.run_detail(scope, run).await;
        }
        self.read(move |work, sql| {
            let ledger = work.ledger(sql);
            let number = |name: &str| match input.get(name) {
                Some(JsValue::Number(number)) => *number,
                _ => 0.0,
            };
            let schedule = text(&input, "schedule_id");
            let project = text(&input, "project_id");
            let filter = RunFilter {
                visible_only: Some(scope.clone()),
                schedule_id: schedule.clone(),
                project_id: project.clone(),
                state: text(&input, "state"),
                unread: None,
                kind: None,
                limit: number("limit") as i64,
                offset: number("offset") as i64,
            };
            let (total, items) = run_list(&ledger, &filter)?;
            let incidents =
                ledger.incidents(&scope, None, schedule.as_deref(), project.as_deref())?;
            Ok(object([
                ("total", total),
                ("items", items),
                ("limit", JsValue::Number(number("limit"))),
                ("offset", JsValue::Number(number("offset"))),
                ("incidents", jsons(&incidents)?),
            ]))
        })
        .await
    }

    /// Refuses the deletion of a project with actions in flight; otherwise cancels and stops its
    /// schedules.
    pub async fn before_project_delete(&self, project: String) -> Result<()> {
        let entity = project.clone();
        let cancelled = self
            .write(move |work, sql| {
                let found = one(
                    sql,
                    "SELECT kind FROM entities WHERE id=$1",
                    &[entity.as_str().into()],
                )?;
                if found.as_ref().and_then(|row| row.text("kind")) != Some("project") {
                    return Ok(Vec::new());
                }
                let ledger = work.ledger(sql);
                if ledger.blocking_items(&entity)? > 0.0 {
                    let message = "El proyecto tiene acciones en curso o inciertas; resolvelas \
                                   antes de eliminarlo.";
                    return Err(refused(409, "project_has_inflight_actions", message));
                }
                let (rows, _) =
                    ledger.list_schedules(&Scope::default(), Some(&entity), None, None, 200, 0)?;
                let mut cancelled = Vec::new();
                for row in rows {
                    if !["active", "paused"].contains(&row.state.as_str()) {
                        continue;
                    }
                    ledger.touch_schedule(
                        &row.id,
                        &[
                            ("state", "cancelled".into()),
                            ("next_run_at", Param::Null),
                            ("cancelled_at", iso(work.now_ms).into()),
                            ("cancelled_by", "system".into()),
                            ("cancel_reason", "project_deleted".into()),
                        ],
                    )?;
                    ledger.cancel_live_runs(&row.id, "schedule_cancelled")?;
                    cancelled.push(row.id);
                }
                Ok(cancelled)
            })
            .await?;
        for schedule in cancelled {
            self.waker.stop_run(&schedule).await?;
        }
        Ok(())
    }
}

/// The recent runs of one schedule, as `schedule_get` lists them: without deliveries or decision.
fn run_list_plain(
    ledger: &Ledger<'_, '_>,
    schedule: &str,
    limit: i64,
) -> Result<(JsValue, JsValue)> {
    let page = ledger.list_runs(&RunFilter {
        schedule_id: Some(schedule.to_owned()),
        limit,
        ..RunFilter::default()
    })?;
    Ok((JsValue::Number(page.total), jsons(&page.items)?))
}

fn reason_payload(reason: Option<&str>) -> JsValue {
    let mut payload = Data::default();
    if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
        payload.put("reason".into(), js(reason));
    }
    payload.into_value()
}

fn create(
    work: &Work,
    sql: &Transaction<'_>,
    principal: &Principal,
    input: &JsValue,
) -> Result<(JsValue, bool)> {
    work.require_automations()?;
    let ledger = work.ledger(sql);
    let unknown = || refused(400, "template_unknown", "Plantilla no admitida.");
    let name = text(input, "template").unwrap_or_default();
    let template = work
        .template(&name)
        .filter(|_| name != "team_health")
        .ok_or_else(unknown)?;
    let spec = *template.spec();
    let request = text(input, "request_id").unwrap_or_default();
    let reference = principal.reference();
    let replayed = ledger.event_by_request(&reference, &request)?;
    if let Some(schedule) = replayed
        .as_ref()
        .and_then(|event| event.text("schedule_id"))
        && let Some(existing) = ledger.schedule(schedule)?
    {
        return Ok((work.answer(sql, "Ya estaba programado", &existing)?, false));
    }
    let empty = JsValue::Object(Vec::new());
    let params = template
        .params(given(input, "params").unwrap_or(&empty))
        .ok_or_else(|| {
            refused(
                400,
                "params_invalid",
                "Los parámetros no cumplen la plantilla.",
            )
        })?;
    let project = (spec.scope == "project")
        .then(|| text(input, "project_id"))
        .flatten();
    if spec.scope == "project" {
        let Some(project) = project.as_deref().filter(|project| !project.is_empty()) else {
            let message = "La plantilla requiere un proyecto.";
            return Err(refused(400, "project_required", message));
        };
        let found = one(
            sql,
            "SELECT kind FROM entities WHERE id=$1",
            &[project.into()],
        )?;
        if found.as_ref().and_then(|row| row.text("kind")) != Some("project") {
            return Err(refused(404, "project_not_found", "El proyecto no existe."));
        }
    }
    let recurrence = given(input, "recurrence").cloned().unwrap_or(JsValue::Null);
    work.check_recurrence(&recurrence, spec.min_interval_minutes)?;
    work.check_expiry(given(input, "expires_at"))?;
    let delivery = given(input, "delivery").cloned().unwrap_or(JsValue::Null);
    work.check_delivery(&strings(Some(&delivery)), spec.allowed_targets)?;
    let key = target_key(&object([
        ("scope", js(spec.scope)),
        ("project_id", js(project.clone())),
        ("template", js(spec.id)),
        ("identity", template.identity(&params)),
    ]));
    let agent = principal.agent();
    let (by_agent, by_owner, by_template) = ledger.live_counts(
        agent.map(|agent| agent.agent_id.as_str()),
        project.as_deref(),
        spec.id,
    )?;
    if agent.is_some() && by_agent >= MAX_PER_AGENT {
        let message = format!("Un agente puede tener hasta {MAX_PER_AGENT} schedules vivos.");
        return Err(refused(409, "quota_agent", &message));
    }
    if by_owner >= MAX_PER_OWNER {
        let message = format!("Hay {MAX_PER_OWNER} schedules vivos en total.");
        return Err(refused(409, "quota_owner", &message));
    }
    if by_template >= f64::from(spec.max_live_per_project) {
        let message = "Se alcanzó el máximo de schedules vivos de esta plantilla.";
        return Err(refused(409, "quota_template", message));
    }
    if let Some(constraint) = ledger.constraint_for(project.as_deref(), spec.id, &key)? {
        let reason = constraint
            .text("reason")
            .filter(|reason| !reason.is_empty())
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        let message = format!("Una persona canceló este schedule{reason}; no lo vuelvas a crear.");
        return Err(refused(409, "schedule_constrained", &message));
    }
    if let Some(duplicate) = ledger.live_by_target(&key)? {
        let message = format!(
            "Ya existe un schedule vivo para este objetivo ({}).",
            duplicate.id
        );
        return Err(refused(409, "duplicate_target", &message));
    }
    let misfire = text(input, "misfire").unwrap_or_else(|| spec.misfire.to_owned());
    let origin = match agent {
        Some(agent) => {
            let mut origin = Data::default();
            origin.put("cli_kind".into(), js(agent.cli_kind.as_str()));
            if let Some(cwd) = &agent.cwd {
                origin.put("cwd".into(), js(cwd.as_str()));
            }
            origin.into_value()
        }
        None => JsValue::Object(Vec::new()),
    };
    let row = ledger.insert_schedule(&NewSchedule {
        id: new_id(),
        scope: spec.scope.to_owned(),
        project_id: project,
        template: spec.id.to_owned(),
        template_version: f64::from(spec.version),
        kind: spec.kind.to_owned(),
        title: text(input, "title").unwrap_or_default(),
        instructions: text(input, "instructions").unwrap_or_default(),
        params,
        recurrence: recurrence.clone(),
        delivery,
        misfire,
        grace_minutes: spec.grace_minutes as f64,
        grace_policy: spec.grace_policy.to_owned(),
        grace_until: spec.grace_until.map(str::to_owned),
        target_key: key,
        next_run_at: work.first_run(&recurrence),
        expires_at: text(input, "expires_at"),
        created_by_kind: principal.kind().to_owned(),
        created_by_agent: agent.map(|agent| agent.agent_id.clone()),
        created_by_session: agent.map(|agent| agent.session_id.clone()),
        origin,
    })?;
    let payload = object([("template", js(spec.id))]);
    work.event(
        &ledger,
        "schedule.created",
        &row.id,
        principal,
        Some(&request),
        payload,
    )?;
    Ok((work.answer(sql, "Programé", &row)?, true))
}

fn update(
    work: &Work,
    sql: &Transaction<'_>,
    principal: &Principal,
    id: &str,
    revision: f64,
    patch: &JsValue,
) -> Result<JsValue> {
    work.require_automations()?;
    let ledger = work.ledger(sql);
    let current = work.mutable(&ledger, id, Some(revision))?;
    let template = work.template(&current.template).ok_or_else(|| {
        let message = "La plantilla del schedule ya no está registrada.";
        refused(409, "template_unknown", message)
    })?;
    let spec = *template.spec();
    let mut changes: Vec<(&'static str, Param)> = Vec::new();
    // A field the person changed from the app stays theirs.
    let kept = strings(Some(&current.human_override));
    let touched: Vec<&str> = ["recurrence", "delivery"]
        .into_iter()
        .filter(|field| given(patch, field).is_some())
        .collect();
    if principal.agent().is_some() && touched.iter().any(|field| kept.iter().any(|k| k == field)) {
        let message = "La persona cambió este campo desde la app; solo ella puede volver a \
                       modificarlo.";
        return Err(refused(409, "human_override", message));
    }
    if principal.agent().is_none() && !touched.is_empty() {
        let mut all = kept.clone();
        for field in &touched {
            if !all.iter().any(|known| known == field) {
                all.push((*field).to_owned());
            }
        }
        let all = all.iter().map(|field| js(field.as_str())).collect();
        changes.push(("human_override", Param::Json(JsValue::Array(all))));
    }
    for name in ["title", "instructions", "misfire"] {
        if let Some(value) = text(patch, name) {
            changes.push((name, value.into()));
        }
    }
    if let Some(expires_at) = given(patch, "expires_at") {
        work.check_expiry(Some(expires_at))?;
        changes.push(("expires_at", string(Some(expires_at)).into()));
    }
    if let Some(delivery) = given(patch, "delivery") {
        work.check_delivery(&strings(Some(delivery)), spec.allowed_targets)?;
        changes.push(("delivery", Param::Json(delivery.clone())));
    }
    if let Some(recurrence) = given(patch, "recurrence") {
        work.check_recurrence(recurrence, spec.min_interval_minutes)?;
        changes.push(("recurrence", Param::Json(recurrence.clone())));
        if current.state == "active" {
            changes.push(("next_run_at", work.first_run(recurrence).into()));
        }
    }
    let mut new_key = None;
    if let Some(params) = given(patch, "params") {
        let params = template.params(params).ok_or_else(|| {
            refused(
                400,
                "params_invalid",
                "Los parámetros no cumplen la plantilla.",
            )
        })?;
        let key = target_key(&object([
            ("scope", js(current.scope.as_str())),
            ("project_id", js(current.project_id.clone())),
            ("template", js(current.template.as_str())),
            ("identity", template.identity(&params)),
        ]));
        changes.push(("params", Param::Json(params)));
        changes.push(("target_key", key.as_str().into()));
        new_key = Some(key);
    }
    // A new identity passes the checks of a new schedule.
    if let Some(key) = new_key.filter(|key| *key != current.target_key) {
        let project = current.project_id.as_deref();
        if ledger
            .constraint_for(project, &current.template, &key)?
            .is_some()
        {
            let message = "Una persona canceló este schedule; no lo vuelvas a crear.";
            return Err(refused(409, "schedule_constrained", message));
        }
        if let Some(duplicate) = ledger.live_by_target(&key)?.filter(|row| row.id != id) {
            let message = format!(
                "Ya existe un schedule vivo para este objetivo ({}).",
                duplicate.id
            );
            return Err(refused(409, "duplicate_target", &message));
        }
    }
    let row = ledger
        .update_schedule(id, revision, &changes)?
        .ok_or_else(stale)?;
    let fields = changes.iter().map(|(column, _)| js(*column)).collect();
    let payload = object([("fields", JsValue::Array(fields))]);
    work.event(&ledger, "schedule.updated", id, principal, None, payload)?;
    work.answer(sql, "Actualicé", &row)
}

fn cancel(
    work: &Work,
    sql: &Transaction<'_>,
    principal: &Principal,
    id: &str,
    revision: f64,
    reason: Option<&str>,
    constraint: Option<&str>,
) -> Result<ScheduleRow> {
    let ledger = work.ledger(sql);
    let current = work.mutable(&ledger, id, Some(revision))?;
    let row = ledger
        .update_schedule(
            id,
            revision,
            &[
                ("state", "cancelled".into()),
                ("next_run_at", Param::Null),
                ("cancelled_at", iso(work.now_ms).into()),
                ("cancelled_by", principal.kind().into()),
                ("cancel_reason", reason.into()),
            ],
        )?
        .ok_or_else(stale)?;
    ledger.cancel_live_runs(id, "schedule_cancelled")?;
    let mut constraint_id = None;
    if let (Principal::Human(user), Some(scope)) = (principal, constraint) {
        let created = ledger.add_constraint(&Constraint {
            subject: &current.scope,
            project_id: current.project_id.as_deref(),
            template: &current.template,
            scope,
            target_key: (scope == "target").then_some(current.target_key.as_str()),
            schedule_id: id,
            user,
            reason: reason.filter(|reason| !reason.is_empty()),
        })?;
        // An equivalent restriction that was there is not this cancellation's to lift.
        if ledger.constraint_exists(&created)? {
            constraint_id = Some(created);
        }
        let payload = object([("scope", js(scope))]);
        work.event(
            &ledger,
            "schedule.constrained",
            id,
            principal,
            None,
            payload,
        )?;
    }
    let mut payload = Data::new(Some(&reason_payload(reason)));
    let mut put = |key: &str, value: JsValue| payload.put(key.into(), value);
    put("previous_state", js(current.state.as_str()));
    put("previous_paused_by", js(current.paused_by.clone()));
    put("previous_next_run_at", js(current.next_run_at.clone()));
    put("constraint_id", js(constraint_id));
    work.event(
        &ledger,
        "schedule.cancelled",
        id,
        principal,
        None,
        payload.into_value(),
    )?;
    Ok(row)
}

fn restore(
    work: &Work,
    sql: &Transaction<'_>,
    principal: &Principal,
    id: &str,
    revision: f64,
) -> Result<(JsValue, bool)> {
    let ledger = work.ledger(sql);
    let row = ledger.schedule(id)?.ok_or_else(missing_schedule)?;
    if row.state != "cancelled" {
        let message = format!("El schedule está {}.", row.state);
        return Err(refused(409, "schedule_not_cancelled", &message));
    }
    if row.revision != revision {
        return Err(stale());
    }
    let cancelled_at = row
        .cancelled_at
        .clone()
        .filter(|at| !at.is_empty() && row.cancelled_by.as_deref() == Some("human"));
    let not_restorable = |message: &str| refused(409, "schedule_not_restorable", message);
    let cancelled_at = cancelled_at
        .ok_or_else(|| not_restorable("Solo se deshace una cancelación hecha por la persona."))?;
    if parse_date(&cancelled_at).is_some_and(|at| work.now_ms - at > RESTORE_WINDOW_MS) {
        let message = "Venció el plazo para deshacer la cancelación.";
        return Err(refused(409, "restore_window_expired", message));
    }
    let event = row_json(ledger.last_event(id, "schedule.cancelled")?)?;
    let payload = event.get("payload").cloned().unwrap_or(JsValue::Null);
    let previous = text(&payload, "previous_state")
        .filter(|state| state == "active" || state == "paused")
        .ok_or_else(|| not_restorable("La cancelación no guardó el estado anterior."))?;
    let active = previous == "active";
    if active {
        work.require_automations()?;
    }
    if ledger
        .live_by_target(&row.target_key)?
        .is_some_and(|taken| taken.id != id)
    {
        let message = "Ya hay otro schedule activo para el mismo objetivo.";
        return Err(refused(409, "schedule_target_taken", message));
    }
    let paused_by = (!active).then(|| {
        text(&payload, "previous_paused_by")
            .filter(|by| ["agent", "human", "system"].contains(&by.as_str()))
            .unwrap_or_else(|| "human".to_owned())
    });
    let kept = text(&payload, "previous_next_run_at")
        .filter(|at| parse_date(at).is_some_and(|at| at > work.now_ms));
    let next = match active {
        true => kept.or_else(|| work.first_run(&row.recurrence)),
        false => None,
    };
    let aborted = ledger.runs_stopped_by_cancel(id, &cancelled_at)?;
    let restored = ledger
        .update_schedule(
            id,
            revision,
            &[
                ("state", previous.as_str().into()),
                ("paused_by", paused_by.into()),
                ("next_run_at", next.into()),
                ("cancelled_at", Param::Null),
                ("cancelled_by", Param::Null),
                ("cancel_reason", Param::Null),
            ],
        )?
        .ok_or_else(stale)?;
    let lifted = match text(&payload, "constraint_id").filter(|id| !id.is_empty()) {
        Some(constraint) => ledger
            .lift_constraint(&constraint, &principal.reference())?
            .is_some(),
        None => false,
    };
    let recorded = object([
        ("previous_state", js(previous.as_str())),
        ("constraint_lifted", JsValue::Bool(lifted)),
        ("aborted_runs", JsValue::Number(aborted.len() as f64)),
    ]);
    work.event(&ledger, "schedule.restored", id, principal, None, recorded)?;
    let aborted = aborted.iter().map(|run| js(run.as_str())).collect();
    let restore = object([
        ("previous_state", js(previous.as_str())),
        ("constraint_lifted", JsValue::Bool(lifted)),
        ("aborted_runs", JsValue::Array(aborted)),
        ("aborted_runs_resumed", JsValue::Bool(false)),
    ]);
    let answer = object([
        ("schedule", work.view(sql, &restored)?),
        ("restore", restore),
        ("announce", js(work.announce("Restauré", &restored))),
    ]);
    Ok((answer, active))
}

fn run_now(
    work: &Work,
    sql: &Transaction<'_>,
    principal: &Principal,
    id: &str,
    request: &str,
) -> Result<(JsValue, bool)> {
    work.require_automations()?;
    let ledger = work.ledger(sql);
    let current = work.mutable(&ledger, id, None)?;
    if current.state != "active" {
        let message = "Reanudá el schedule antes de ejecutarlo.";
        return Err(refused(409, "schedule_paused", message));
    }
    let reference = principal.reference();
    let answer = |run: &str| -> Result<JsValue> {
        Ok(object([
            ("run_id", js(run)),
            ("schedule", work.view(sql, &current)?),
        ]))
    };
    let replayed = ledger.event_by_request(&reference, request)?;
    if let Some(run) = replayed.as_ref().and_then(|event| event.text("run_id")) {
        return Ok((answer(run)?, false));
    }
    let running = |message: &str| refused(409, "run_in_progress", message);
    if ledger.live_run_of(id, false)?.is_some() {
        return Err(running("Ya hay una ejecución en curso o pendiente."));
    }
    let now = iso(work.now_ms);
    let created = ledger
        .insert_run(&NewRun {
            schedule_id: id,
            scheduled_for: &now,
            schedule_revision: current.revision,
            definition: snapshot_of(&current),
            trigger: "run_now",
            state: "pending",
            skip_reason: None,
        })?
        .ok_or_else(|| running("Ya hay una ejecución en este instante."))?;
    ledger.add_event(&Event {
        kind: "run.started",
        schedule_id: Some(id),
        run_id: Some(&created),
        actor_kind: principal.kind(),
        actor_ref: Some(&reference),
        request_id: Some(request),
        payload: object([("trigger", js("run_now"))]),
    })?;
    Ok((answer(&created)?, true))
}
