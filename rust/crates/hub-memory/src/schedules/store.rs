//! SQL of the scheduler. Every read and write runs in the transaction and at the instant of the
//! [`Ledger`] that makes it.

use hub_js::{JsValue, stringify};
use hub_store::{Param, Row, Transaction};
use sha2::{Digest, Sha256};

use crate::Scope;
use crate::agents::access::iso;
use crate::data::{js, new_id, object, string};
use crate::error::{Error, Result};
use crate::sql::{count, exists, json, jsons, one, text};

const DAY_MS: i64 = 86_400_000;

/// States in which a run no longer advances by itself.
pub const TERMINAL_RUN_STATES: [&str; 6] = [
    "succeeded",
    "partial",
    "failed",
    "uncertain",
    "skipped",
    "cancelled",
];

/// SHA-256 of `JSON.stringify(parts)`: what makes two schedules the same goal.
pub fn target_key(parts: &JsValue) -> String {
    digest(parts)
}

pub(super) fn digest(value: &JsValue) -> String {
    let digest = Sha256::digest(stringify(value).as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Debug)]
pub struct ScheduleRow {
    pub id: String,
    /// `owner` or `project`.
    pub scope: String,
    pub project_id: Option<String>,
    pub template: String,
    pub template_version: f64,
    pub kind: String,
    pub title: String,
    pub instructions: String,
    pub params: JsValue,
    pub recurrence: JsValue,
    pub delivery: JsValue,
    pub misfire: String,
    pub grace_minutes: f64,
    pub grace_policy: String,
    pub grace_until: Option<String>,
    pub target_key: String,
    pub state: String,
    pub paused_by: Option<String>,
    pub next_run_at: Option<String>,
    pub expires_at: Option<String>,
    pub revision: f64,
    pub created_by_kind: String,
    pub created_by_agent: Option<String>,
    pub created_by_session: Option<String>,
    pub origin: JsValue,
    pub human_override: JsValue,
    pub cancelled_at: Option<String>,
    pub cancelled_by: Option<String>,
    pub cancel_reason: Option<String>,
}

fn optional(row: &Row, name: &str) -> Option<String> {
    row.text(name).map(str::to_owned)
}

fn value(row: &JsValue, name: &str) -> JsValue {
    row.get(name).cloned().unwrap_or(JsValue::Null)
}

fn schedule_row(row: &Row) -> Result<ScheduleRow> {
    let all = json(row)?;
    Ok(ScheduleRow {
        id: text(row, "id"),
        scope: text(row, "scope"),
        project_id: optional(row, "project_id"),
        template: text(row, "template"),
        template_version: row.number("template_version").unwrap_or_default(),
        kind: text(row, "kind"),
        title: text(row, "title"),
        instructions: text(row, "instructions"),
        params: value(&all, "params"),
        recurrence: value(&all, "recurrence"),
        delivery: value(&all, "delivery"),
        misfire: text(row, "misfire"),
        grace_minutes: row.number("grace_minutes").unwrap_or_default(),
        grace_policy: text(row, "grace_policy"),
        grace_until: optional(row, "grace_until"),
        target_key: text(row, "target_key"),
        state: text(row, "state"),
        paused_by: optional(row, "paused_by"),
        next_run_at: optional(row, "next_run_at"),
        expires_at: optional(row, "expires_at"),
        revision: row.number("revision").unwrap_or_default(),
        created_by_kind: text(row, "created_by_kind"),
        created_by_agent: optional(row, "created_by_agent"),
        created_by_session: optional(row, "created_by_session"),
        origin: value(&all, "origin"),
        human_override: value(&all, "human_override"),
        cancelled_at: optional(row, "cancelled_at"),
        cancelled_by: optional(row, "cancelled_by"),
        cancel_reason: optional(row, "cancel_reason"),
    })
}

/// The mutable columns of a schedule, as `schedule_runs.definition` keeps them for one occurrence.
pub fn snapshot_of(row: &ScheduleRow) -> JsValue {
    let maybe = |value: &Option<String>| js(value.clone());
    object([
        ("template", js(row.template.as_str())),
        ("template_version", JsValue::Number(row.template_version)),
        ("kind", js(row.kind.as_str())),
        ("title", js(row.title.as_str())),
        ("instructions", js(row.instructions.as_str())),
        ("params", row.params.clone()),
        ("recurrence", row.recurrence.clone()),
        ("delivery", row.delivery.clone()),
        ("misfire", js(row.misfire.as_str())),
        ("grace_minutes", JsValue::Number(row.grace_minutes)),
        ("grace_policy", js(row.grace_policy.as_str())),
        ("grace_until", maybe(&row.grace_until)),
        ("expires_at", maybe(&row.expires_at)),
        ("scope", js(row.scope.as_str())),
        ("project_id", maybe(&row.project_id)),
    ])
}

#[derive(Clone, Debug)]
pub struct RunRow {
    pub id: String,
    pub schedule_id: String,
    pub scheduled_for: String,
    pub definition: JsValue,
    pub trigger: String,
    pub state: String,
    pub phase: String,
    pub generation: f64,
    pub skip_reason: Option<String>,
    pub deferred_reason: Option<String>,
    pub next_attempt_at: Option<String>,
    pub quota: JsValue,
    pub artifact_id: Option<String>,
    pub continuity: Option<String>,
    pub error_code: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

impl RunRow {
    /// A text field of the frozen definition.
    pub fn defined(&self, name: &str) -> Option<String> {
        string(self.definition.get(name))
    }
}

fn run_row(row: &Row) -> Result<RunRow> {
    let all = json(row)?;
    Ok(RunRow {
        id: text(row, "id"),
        schedule_id: text(row, "schedule_id"),
        scheduled_for: text(row, "scheduled_for"),
        definition: value(&all, "definition"),
        trigger: text(row, "trigger"),
        state: text(row, "state"),
        phase: text(row, "phase"),
        generation: row.number("generation").unwrap_or_default(),
        skip_reason: optional(row, "skip_reason"),
        deferred_reason: optional(row, "deferred_reason"),
        next_attempt_at: optional(row, "next_attempt_at"),
        quota: value(&all, "quota"),
        artifact_id: optional(row, "artifact_id"),
        continuity: optional(row, "continuity"),
        error_code: optional(row, "error_code"),
        started_at: optional(row, "started_at"),
        finished_at: optional(row, "finished_at"),
    })
}

/// A schedule before it is stored; its state is `active`.
#[derive(Clone, Debug)]
pub struct NewSchedule {
    pub id: String,
    pub scope: String,
    pub project_id: Option<String>,
    pub template: String,
    pub template_version: f64,
    pub kind: String,
    pub title: String,
    pub instructions: String,
    pub params: JsValue,
    pub recurrence: JsValue,
    pub delivery: JsValue,
    pub misfire: String,
    pub grace_minutes: f64,
    pub grace_policy: String,
    pub grace_until: Option<String>,
    pub target_key: String,
    pub next_run_at: Option<String>,
    pub expires_at: Option<String>,
    pub created_by_kind: String,
    pub created_by_agent: Option<String>,
    pub created_by_session: Option<String>,
    pub origin: JsValue,
}

/// An occurrence to create.
#[derive(Clone, Debug)]
pub struct NewRun<'a> {
    pub schedule_id: &'a str,
    pub scheduled_for: &'a str,
    pub schedule_revision: f64,
    pub definition: JsValue,
    pub trigger: &'a str,
    /// `pending` or `skipped`.
    pub state: &'a str,
    pub skip_reason: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub struct Event<'a> {
    pub kind: &'a str,
    pub schedule_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub actor_kind: &'a str,
    pub actor_ref: Option<&'a str>,
    pub request_id: Option<&'a str>,
    pub payload: JsValue,
}

impl<'a> Event<'a> {
    /// An event of the Hub itself, without a request behind it.
    pub fn system(kind: &'a str, payload: JsValue) -> Self {
        Self {
            kind,
            schedule_id: None,
            run_id: None,
            actor_kind: "system",
            actor_ref: None,
            request_id: None,
            payload,
        }
    }

    pub fn of_run(mut self, schedule: &'a str, run: &'a str) -> Self {
        self.schedule_id = Some(schedule);
        self.run_id = Some(run);
        self
    }
}

/// Which runs a list shows.
#[derive(Clone, Debug, Default)]
pub struct RunFilter {
    /// Leaves out what the archive hides.
    pub visible_only: Option<Scope>,
    pub schedule_id: Option<String>,
    pub project_id: Option<String>,
    pub state: Option<String>,
    pub unread: Option<bool>,
    pub kind: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Page {
    pub items: Vec<Row>,
    pub total: f64,
}

/// A part of the record of a run.
#[derive(Clone, Debug)]
pub struct Attempt<'a> {
    pub run_id: &'a str,
    pub generation: f64,
    pub phase: &'a str,
    pub profile: &'a str,
    pub cli: Option<&'a str>,
    pub model: Option<&'a str>,
    pub boot_id: &'a str,
    pub deadline_at: &'a str,
}

#[derive(Clone, Debug)]
pub struct Constraint<'a> {
    pub subject: &'a str,
    pub project_id: Option<&'a str>,
    pub template: &'a str,
    /// `target` or `template_project`.
    pub scope: &'a str,
    pub target_key: Option<&'a str>,
    pub schedule_id: &'a str,
    pub user: &'a str,
    pub reason: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub struct Incident<'a> {
    pub subject_kind: &'a str,
    pub subject_id: &'a str,
    pub generation: Option<String>,
    pub schedule_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub team_id: Option<&'a str>,
    pub member_id: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub cause: &'a str,
    pub action: &'a str,
    pub pid: Option<f64>,
    pub process_started: Option<&'a str>,
    pub boot_id: Option<&'a str>,
    pub detail: JsValue,
}

fn placeholders(count: usize, from: usize) -> String {
    let each = (0..count).map(|index| format!("${}", index + from));
    each.collect::<Vec<_>>().join(",")
}

fn texts_of(ids: &[String]) -> Vec<Param> {
    ids.iter().map(|id| Param::from(id.as_str())).collect()
}

fn missing() -> Error {
    Error::Store(hub_store::Error::rejected("schedule_row_missing"))
}

/// The scheduler's tables inside one transaction.
pub struct Ledger<'a, 'b> {
    pub sql: &'a Transaction<'b>,
    pub now_ms: i64,
}

impl<'a, 'b> Ledger<'a, 'b> {
    pub fn new(sql: &'a Transaction<'b>, now_ms: i64) -> Self {
        Self { sql, now_ms }
    }

    pub fn now(&self) -> String {
        iso(self.now_ms)
    }

    fn rows(&self, query: &str, params: &[Param]) -> Result<Vec<Row>> {
        Ok(self.sql.query(query, params)?)
    }

    fn schedules(&self, query: &str, params: &[Param]) -> Result<Vec<ScheduleRow>> {
        self.rows(query, params)?.iter().map(schedule_row).collect()
    }

    fn runs(&self, query: &str, params: &[Param]) -> Result<Vec<RunRow>> {
        self.rows(query, params)?.iter().map(run_row).collect()
    }

    pub fn insert_schedule(&self, input: &NewSchedule) -> Result<ScheduleRow> {
        let text = |value: &str| Param::from(value);
        let maybe = |value: &Option<String>| Param::from(value.clone());
        let stored = |value: &JsValue| Param::Json(value.clone());
        self.rows(
            "INSERT INTO schedules(id,scope,project_id,template,template_version,kind,title,\
             instructions,params,recurrence,delivery,misfire,grace_minutes,grace_policy,\
             grace_until,target_key,state,next_run_at,expires_at,created_by_kind,\
             created_by_agent,created_by_session,origin,created_at,updated_at) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,\
             $22,$23,$24,$24)",
            &[
                text(&input.id),
                text(&input.scope),
                maybe(&input.project_id),
                text(&input.template),
                input.template_version.into(),
                text(&input.kind),
                text(&input.title),
                text(&input.instructions),
                stored(&input.params),
                stored(&input.recurrence),
                stored(&input.delivery),
                text(&input.misfire),
                input.grace_minutes.into(),
                text(&input.grace_policy),
                maybe(&input.grace_until),
                text(&input.target_key),
                text("active"),
                maybe(&input.next_run_at),
                maybe(&input.expires_at),
                text(&input.created_by_kind),
                maybe(&input.created_by_agent),
                maybe(&input.created_by_session),
                stored(&input.origin),
                self.now().into(),
            ],
        )?;
        self.schedule(&input.id)?.ok_or_else(missing)
    }

    pub fn schedule(&self, id: &str) -> Result<Option<ScheduleRow>> {
        let query = "SELECT * FROM schedules WHERE id=$1";
        Ok(self.schedules(query, &[id.into()])?.into_iter().next())
    }

    pub fn list_schedules(
        &self,
        scope: &Scope,
        project: Option<&str>,
        state: Option<&str>,
        agent: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<ScheduleRow>, f64)> {
        let filter = format!(
            "{} AND ($1 IS NULL OR project_id=$1) AND ($2 IS NULL OR state=$2) AND \
             ($3 IS NULL OR created_by_agent=$3)",
            scope.project("schedules.project_id")
        );
        let mut params: Vec<Param> = vec![project.into(), state.into(), agent.into()];
        let total = one(
            self.sql,
            &format!("SELECT count(*) AS count FROM schedules WHERE {filter}"),
            &params,
        )?;
        params.extend([Param::Integer(limit), Param::Integer(offset)]);
        let items = self.schedules(
            &format!(
                "SELECT * FROM schedules WHERE {filter} ORDER BY (state='active') DESC,\
                 next_run_at IS NULL,next_run_at,created_at DESC LIMIT $4 OFFSET $5"
            ),
            &params,
        )?;
        Ok((items, count(total.as_ref(), "count")))
    }

    fn update(&self, set: &str, filter: &str, params: &[Param]) -> Result<Vec<Row>> {
        self.rows(&format!("UPDATE {set} WHERE {filter}"), params)
    }

    /// Optimistic update: `None` when the revision no longer matches.
    pub fn update_schedule(
        &self,
        id: &str,
        revision: f64,
        patch: &[(&'static str, Param)],
    ) -> Result<Option<ScheduleRow>> {
        let sets: String = patch
            .iter()
            .enumerate()
            .map(|(index, (column, _))| format!("{column}=${},", index + 3))
            .collect();
        let mut params: Vec<Param> = vec![id.into(), revision.into()];
        params.extend(patch.iter().map(|(_, value)| value.clone()));
        params.push(self.now().into());
        let query = format!(
            "UPDATE schedules SET {sets}revision=revision+1,updated_at=${} \
             WHERE id=$1 AND revision=$2 RETURNING *",
            patch.len() + 3
        );
        Ok(self.schedules(&query, &params)?.into_iter().next())
    }

    /// A change of the Hub, outside the optimistic concurrency.
    pub fn touch_schedule(&self, id: &str, patch: &[(&'static str, Param)]) -> Result<()> {
        let sets: Vec<String> = patch
            .iter()
            .enumerate()
            .map(|(index, (column, _))| format!("{column}=${}", index + 2))
            .collect();
        let mut params: Vec<Param> = vec![id.into()];
        params.extend(patch.iter().map(|(_, value)| value.clone()));
        params.push(self.now().into());
        let set = format!(
            "schedules SET {},updated_at=${}",
            sets.join(","),
            patch.len() + 2
        );
        self.update(&set, "id=$1", &params)?;
        Ok(())
    }

    /// Schedules that are active or paused: of an agent, of the owner and of a template.
    pub fn live_counts(
        &self,
        agent: Option<&str>,
        project: Option<&str>,
        template: &str,
    ) -> Result<(f64, f64, f64)> {
        let row = one(
            self.sql,
            "SELECT coalesce(sum(created_by_agent=$1),0) AS agent, count(*) AS owner, \
             coalesce(sum(template=$3 AND ($2 IS NULL AND project_id IS NULL OR project_id=$2)),0) \
             AS project_template FROM schedules WHERE state IN ('active','paused')",
            &[agent.into(), project.into(), template.into()],
        )?;
        let row = row.as_ref();
        Ok((
            count(row, "agent"),
            count(row, "owner"),
            count(row, "project_template"),
        ))
    }

    pub fn live_by_target(&self, key: &str) -> Result<Option<ScheduleRow>> {
        let query = "SELECT * FROM schedules WHERE target_key=$1 AND state IN ('active','paused')";
        Ok(self.schedules(query, &[key.into()])?.into_iter().next())
    }

    pub fn due_schedules(&self) -> Result<Vec<ScheduleRow>> {
        self.schedules(
            "SELECT * FROM schedules WHERE state='active' AND next_run_at IS NOT NULL AND \
             next_run_at<=$1 ORDER BY next_run_at",
            &[self.now().into()],
        )
    }

    pub fn expired_schedules(&self) -> Result<Vec<ScheduleRow>> {
        self.schedules(
            "SELECT * FROM schedules WHERE state IN ('active','paused') AND expires_at IS NOT NULL \
             AND expires_at<=$1",
            &[self.now().into()],
        )
    }

    pub fn daily_schedules(&self) -> Result<Vec<ScheduleRow>> {
        self.schedules(
            "SELECT * FROM schedules WHERE state='active' AND \
             json_extract(recurrence,'$.type')='daily'",
            &[],
        )
    }

    /// Projects with a live `project_status` schedule, for the templates of the owner.
    pub fn status_projects(&self) -> Result<Vec<String>> {
        let rows = self.rows(
            "SELECT DISTINCT project_id FROM schedules WHERE template='project_status' AND state \
             IN ('active','paused') AND project_id IS NOT NULL AND project_id NOT IN (SELECT \
             project_id FROM archived_projects)",
            &[],
        )?;
        Ok(rows.iter().map(|row| text(row, "project_id")).collect())
    }

    /// The restriction a person left on this goal, if it still holds.
    pub fn constraint_for(
        &self,
        project: Option<&str>,
        template: &str,
        key: &str,
    ) -> Result<Option<Row>> {
        one(
            self.sql,
            "SELECT * FROM schedule_constraints WHERE lifted_at IS NULL AND template=$2 AND \
             COALESCE(project_id,'')=COALESCE($1,'') AND (scope='template_project' OR \
             (scope='target' AND target_key=$3)) ORDER BY created_at DESC LIMIT 1",
            &[project.into(), template.into(), key.into()],
        )
    }

    pub fn add_constraint(&self, input: &Constraint<'_>) -> Result<String> {
        let id = new_id();
        self.rows(
            "INSERT INTO schedule_constraints(id,subject,project_id,template,scope,target_key,\
             schedule_id,created_by_user,reason,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) \
             ON CONFLICT DO NOTHING",
            &[
                id.as_str().into(),
                input.subject.into(),
                input.project_id.into(),
                input.template.into(),
                input.scope.into(),
                input.target_key.into(),
                input.schedule_id.into(),
                input.user.into(),
                input.reason.into(),
                self.now().into(),
            ],
        )?;
        Ok(id)
    }

    pub fn lift_constraint(&self, id: &str, user: &str) -> Result<Option<Row>> {
        one(
            self.sql,
            "UPDATE schedule_constraints SET lifted_at=$2,lifted_by_user=$3 WHERE id=$1 AND \
             lifted_at IS NULL RETURNING id,lifted_at",
            &[id.into(), self.now().into(), user.into()],
        )
    }

    pub fn list_constraints(&self, limit: i64, offset: i64) -> Result<JsValue> {
        jsons(&self.rows(
            "SELECT id,subject,project_id,template,scope,target_key,schedule_id,reason,created_at,\
             lifted_at FROM schedule_constraints ORDER BY created_at DESC LIMIT $1 OFFSET $2",
            &[Param::Integer(limit), Param::Integer(offset)],
        )?)
    }

    pub fn constraint_exists(&self, id: &str) -> Result<bool> {
        let query = "SELECT 1 FROM schedule_constraints WHERE id=$1";
        exists(self.sql, query, &[id.into()])
    }

    /// Idempotent by actor and request: a repeated one adds nothing.
    pub fn add_event(&self, event: &Event<'_>) -> Result<()> {
        self.rows(
            "INSERT INTO schedule_events(id,schedule_id,run_id,type,actor_kind,actor_ref,\
             request_id,payload,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) \
             ON CONFLICT DO NOTHING RETURNING seq",
            &[
                new_id().into(),
                event.schedule_id.into(),
                event.run_id.into(),
                event.kind.into(),
                event.actor_kind.into(),
                event.actor_ref.into(),
                event.request_id.into(),
                Param::Json(event.payload.clone()),
                self.now().into(),
            ],
        )?;
        Ok(())
    }

    pub fn last_event(&self, schedule: &str, kind: &str) -> Result<Option<Row>> {
        one(
            self.sql,
            "SELECT * FROM schedule_events WHERE schedule_id=$1 AND type=$2 ORDER BY seq DESC \
             LIMIT 1",
            &[schedule.into(), kind.into()],
        )
    }

    /// Runs that a cancellation at or after `since` skipped or aborted.
    pub fn runs_stopped_by_cancel(&self, schedule: &str, since: &str) -> Result<Vec<String>> {
        let rows = self.rows(
            "SELECT id FROM schedule_runs WHERE schedule_id=$1 AND finished_at>=$2 AND \
             (skip_reason='schedule_cancelled' OR error_code='schedule_cancelled') ORDER BY \
             scheduled_for",
            &[schedule.into(), since.into()],
        )?;
        Ok(rows.iter().map(|row| text(row, "id")).collect())
    }

    pub fn event_by_request(&self, actor: &str, request: &str) -> Result<Option<Row>> {
        one(
            self.sql,
            "SELECT * FROM schedule_events WHERE actor_ref=$1 AND request_id=$2",
            &[actor.into(), request.into()],
        )
    }

    pub fn max_seq(&self) -> Result<f64> {
        let row = one(self.sql, "SELECT max(seq) AS seq FROM schedule_events", &[])?;
        Ok(count(row.as_ref(), "seq"))
    }

    pub fn events_after(&self, after: i64) -> Result<Vec<Row>> {
        self.rows(
            "SELECT e.seq,e.type,e.actor_kind,e.schedule_id,e.run_id,e.payload,e.created_at,\
             s.title,s.project_id,a.kind AS artifact_kind FROM schedule_events e LEFT JOIN \
             schedules s ON s.id=e.schedule_id LEFT JOIN schedule_artifacts a ON a.run_id=e.run_id \
             WHERE e.seq>$1 AND (s.project_id IS NULL OR NOT EXISTS( SELECT 1 FROM \
             project_archive_state a WHERE a.project_id=s.project_id AND (a.archived_at IS NOT \
             NULL OR a.resumed_at>=e.created_at))) ORDER BY e.seq LIMIT $2",
            &[Param::Integer(after), Param::Integer(200)],
        )
    }

    /// The occurrence, or `None` when it already exists.
    pub fn insert_run(&self, input: &NewRun<'_>) -> Result<Option<String>> {
        let id = new_id();
        let now = self.now();
        let skipped = input.state == "skipped";
        let row = one(
            self.sql,
            "INSERT INTO schedule_runs(id,schedule_id,scheduled_for,schedule_revision,definition,\
             trigger,state,phase,skip_reason,error_code,created_at,updated_at,finished_at) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11,$12) ON \
             CONFLICT(schedule_id,scheduled_for) DO NOTHING RETURNING id",
            &[
                id.into(),
                input.schedule_id.into(),
                input.scheduled_for.into(),
                input.schedule_revision.into(),
                Param::Json(input.definition.clone()),
                input.trigger.into(),
                input.state.into(),
                if skipped { "done" } else { "collect" }.into(),
                input.skip_reason.into(),
                Param::Null,
                now.as_str().into(),
                skipped.then_some(now.as_str()).into(),
            ],
        )?;
        Ok(row.map(|row| text(&row, "id")))
    }

    fn one_run(&self, query: &str, params: &[Param]) -> Result<Option<RunRow>> {
        Ok(self.runs(query, params)?.into_iter().next())
    }

    pub fn run(&self, id: &str) -> Result<Option<RunRow>> {
        self.one_run("SELECT * FROM schedule_runs WHERE id=$1", &[id.into()])
    }

    pub fn last_run_of(&self, schedule: &str) -> Result<Option<RunRow>> {
        self.one_run(
            "SELECT * FROM schedule_runs WHERE schedule_id=$1 ORDER BY scheduled_for DESC LIMIT 1",
            &[schedule.into()],
        )
    }

    /// `ignore_run_now` leaves out manual runs, which never overlap a one-off occurrence.
    pub fn live_run_of(&self, schedule: &str, ignore_run_now: bool) -> Result<Option<RunRow>> {
        let manual = if ignore_run_now {
            " AND trigger<>'run_now'"
        } else {
            ""
        };
        self.one_run(
            &format!(
                "SELECT * FROM schedule_runs WHERE schedule_id=$1 AND state IN \
                 ('pending','running','deferred','interrupted'){manual} ORDER BY scheduled_for \
                 LIMIT 1"
            ),
            &[schedule.into()],
        )
    }

    /// Takes over a run a previous process left running: the next generation fences the old one.
    pub fn reclaim_running(&self, id: &str, generation: f64) -> Result<Option<RunRow>> {
        self.one_run(
            "UPDATE schedule_runs SET generation=generation+1,updated_at=$3 WHERE id=$1 AND \
             generation=$2 AND state='running' RETURNING *",
            &[id.into(), generation.into(), self.now().into()],
        )
    }

    pub fn running_runs(&self) -> Result<Vec<RunRow>> {
        self.runs(
            "SELECT * FROM schedule_runs WHERE state='running' ORDER BY scheduled_for",
            &[],
        )
    }

    pub fn deferred_for_quota(&self) -> Result<Vec<RunRow>> {
        self.runs(
            "SELECT * FROM schedule_runs WHERE state='deferred' AND deferred_reason='quota'",
            &[],
        )
    }

    /// Skips every run that has not started or is waiting; returns how many.
    pub fn cancel_all_live_runs(&self, reason: &str) -> Result<usize> {
        let rows = self.rows(
            "UPDATE schedule_runs SET state='skipped',phase='done',skip_reason=$1,finished_at=$2,\
             updated_at=$2,next_attempt_at=NULL,generation=generation+1 WHERE state IN \
             ('pending','deferred','interrupted') RETURNING id",
            &[reason.into(), self.now().into()],
        )?;
        Ok(rows.len())
    }

    pub fn cancel_live_runs(&self, schedule: &str, reason: &str) -> Result<usize> {
        let rows = self.rows(
            "UPDATE schedule_runs SET state='skipped',phase='done',skip_reason=$2,finished_at=$3,\
             updated_at=$3,next_attempt_at=NULL,generation=generation+1 WHERE schedule_id=$1 AND \
             state IN ('pending','deferred','interrupted') RETURNING id",
            &[schedule.into(), reason.into(), self.now().into()],
        )?;
        Ok(rows.len())
    }

    /// Fleet members a previous process of the Hub owned and nobody reconciled yet.
    pub fn fleet_members_to_reconcile(&self) -> Result<Vec<Row>> {
        self.rows(
            "SELECT m.id,m.team_id,m.session_id,m.runtime->>'generation' AS \
             generation,m.runtime->>'state' AS state,CAST(m.runtime->>'pid' AS INTEGER) AS \
             pid,m.runtime->>'process_started' AS process_started, m.runtime->>'cwd' AS cwd FROM \
             chat_team_members m WHERE m.runtime IS NOT NULL AND m.runtime->>'state' IN \
             ('starting','busy','idle','waiting_input','failed','unknown') AND NOT \
             EXISTS(SELECT 1 FROM process_incidents i WHERE i.subject_kind='fleet_member' AND \
             i.subject_id=m.id AND i.generation IS m.runtime->>'generation' AND \
             i.cause='hub_restart')",
            &[],
        )
    }

    pub fn failed_phase_count(&self, run: &str) -> Result<f64> {
        let row = one(
            self.sql,
            "SELECT count(DISTINCT generation) AS n FROM schedule_run_phases WHERE run_id=$1 AND \
             state='failed'",
            &[run.into()],
        )?;
        Ok(count(row.as_ref(), "n"))
    }

    /// Pending, interrupted, or deferred whose time has come.
    pub fn runnable(&self) -> Result<Vec<RunRow>> {
        self.runs(
            "SELECT * FROM schedule_runs WHERE state IN ('pending','interrupted') OR \
             (state='deferred' AND (next_attempt_at IS NULL OR next_attempt_at<=$1)) ORDER BY \
             scheduled_for",
            &[self.now().into()],
        )
    }

    /// Only the caller that saw `generation` owns the next one.
    pub fn claim_run(&self, id: &str, generation: f64) -> Result<Option<RunRow>> {
        self.one_run(
            "UPDATE schedule_runs SET \
             state='running',generation=generation+1,started_at=COALESCE(started_at,$3),\
             deferred_reason=NULL,next_attempt_at=NULL,quota=NULL,updated_at=$3 WHERE id=$1 AND \
             generation=$2 AND state IN ('pending','interrupted','deferred') RETURNING *",
            &[id.into(), generation.into(), self.now().into()],
        )
    }

    /// `false` when another generation owns the run.
    pub fn set_run(
        &self,
        id: &str,
        generation: f64,
        patch: &[(&'static str, Param)],
    ) -> Result<bool> {
        let sets: Vec<String> = patch
            .iter()
            .enumerate()
            .map(|(index, (column, _))| format!("{column}=${}", index + 3))
            .collect();
        let mut params: Vec<Param> = vec![id.into(), generation.into()];
        params.extend(patch.iter().map(|(_, value)| value.clone()));
        params.push(self.now().into());
        let query = format!(
            "UPDATE schedule_runs SET {},updated_at=${} WHERE id=$1 AND generation=$2 RETURNING id",
            sets.join(","),
            patch.len() + 3
        );
        Ok(!self.rows(&query, &params)?.is_empty())
    }

    pub fn list_runs(&self, filter: &RunFilter) -> Result<Page> {
        let mut condition = "($1 IS NULL OR r.schedule_id=$1) AND ($2 IS NULL OR s.project_id=$2) \
             AND ($3 IS NULL OR r.state=$3) AND ($4 IS NULL OR ($4=1 AND a.id IS NOT NULL AND \
             a.read_at IS NULL) OR ($4=0 AND a.read_at IS NOT NULL)) AND \
             ($5 IS NULL OR a.kind=$5)"
            .to_owned();
        if let Some(scope) = &filter.visible_only {
            condition = format!("{condition} AND {}", scope.project("s.project_id"));
        }
        let mut params: Vec<Param> = vec![
            filter.schedule_id.clone().into(),
            filter.project_id.clone().into(),
            filter.state.clone().into(),
            filter
                .unread
                .map(|unread| f64::from(u8::from(unread)))
                .into(),
            filter.kind.clone().into(),
        ];
        let total = one(
            self.sql,
            &format!(
                "SELECT count(*) AS count FROM schedule_runs r JOIN schedules s ON \
                 s.id=r.schedule_id LEFT JOIN schedule_artifacts a ON a.run_id=r.id \
                 WHERE {condition}"
            ),
            &params,
        )?;
        params.extend([Param::Integer(filter.limit), Param::Integer(filter.offset)]);
        let items = self.rows(
            &format!(
                "SELECT r.id,r.schedule_id,r.scheduled_for,r.trigger,r.state,r.phase,\
                 r.skip_reason,r.deferred_reason,r.next_attempt_at,r.error_code,r.continuity,\
                 r.started_at,r.finished_at, s.title AS \
                 schedule_title,s.project_id,s.template,a.id AS artifact_id,a.kind AS \
                 artifact_kind,a.title,a.read_at FROM schedule_runs r JOIN schedules s ON \
                 s.id=r.schedule_id LEFT JOIN schedule_artifacts a ON a.run_id=r.id WHERE \
                 {condition} ORDER BY r.scheduled_for DESC,r.id LIMIT $6 OFFSET $7"
            ),
            &params,
        )?;
        Ok(Page {
            items,
            total: count(total.as_ref(), "count"),
        })
    }

    /// The rows of a query over a list of runs; `list_at` marks where the placeholders go.
    fn of_runs(&self, query: &str, runs: &[String]) -> Result<Vec<Row>> {
        if runs.is_empty() {
            return Ok(Vec::new());
        }
        let query = query.replace("{runs}", &placeholders(runs.len(), 1));
        self.rows(&query, &texts_of(runs))
    }

    pub fn deliveries_for_runs(&self, runs: &[String]) -> Result<Vec<Row>> {
        self.of_runs(
            "SELECT run_id,id,target,state,attempts,error_code,read_at FROM schedule_deliveries \
             WHERE run_id IN ({runs}) ORDER BY created_at",
            runs,
        )
    }

    /// Public summary of the decision of each run, from its item states and the expiry of its
    /// persist receipt.
    pub fn decision_summaries(&self, runs: &[String]) -> Result<Vec<(String, JsValue)>> {
        if runs.is_empty() {
            return Ok(Vec::new());
        }
        let counts = self.of_runs(
            "SELECT run_id,state,count(*) AS n FROM schedule_item_states WHERE run_id IN ({runs}) \
             GROUP BY run_id,state",
            runs,
        )?;
        let expiries = self.of_runs(
            "SELECT run_id,receipt->>'expires_at' AS expires_at FROM schedule_run_phases WHERE \
             phase='persist' AND state='done' AND run_id IN ({runs}) ORDER BY generation",
            runs,
        )?;
        let summary = |run: &String| {
            let of = |states: &[&str]| -> f64 {
                counts
                    .iter()
                    .filter(|row| text(row, "run_id") == *run)
                    .filter(|row| states.contains(&text(row, "state").as_str()))
                    .filter_map(|row| row.number("n"))
                    .sum()
            };
            let total: f64 = counts
                .iter()
                .filter(|row| text(row, "run_id") == *run)
                .filter_map(|row| row.number("n"))
                .sum();
            let has = |states: &[&str]| of(states) > 0.0;
            let state = if total == 0.0 {
                "none"
            } else if has(&["uncertain"]) {
                "uncertain"
            } else if has(&["dispatching", "approved"]) {
                "dispatching"
            } else if has(&["proposed"]) {
                "pending"
            } else if !has(&["succeeded", "rejected"]) {
                "expired"
            } else {
                "done"
            };
            let expires = expiries
                .iter()
                .rev()
                .filter(|row| text(row, "run_id") == *run)
                .find_map(|row| row.text("expires_at").filter(|value| !value.is_empty()));
            object([
                ("state", js(state)),
                ("expires_at", js(expires)),
                (
                    "approved",
                    JsValue::Number(of(&["approved", "dispatching", "succeeded", "uncertain"])),
                ),
                ("total", JsValue::Number(total)),
            ])
        };
        Ok(runs.iter().map(|run| (run.clone(), summary(run))).collect())
    }

    /// The parts of an hour estimate the app shows next to an item.
    pub fn estimates_by_id(&self, ids: &[String]) -> Result<Vec<Row>> {
        self.of_runs(
            "SELECT id,estimated_seconds,basis,confidence,assumptions,approved_seconds,\
             sent_seconds,state,method,model FROM hour_estimates WHERE id IN ({runs})",
            ids,
        )
    }

    /// `run_id`, `phase` and `deadline_at` of what is running.
    pub fn active_runs(&self) -> Result<Vec<Row>> {
        self.rows(
            "SELECT r.id AS run_id,r.phase,(SELECT max(deadline_at) FROM schedule_run_attempts t \
             WHERE t.run_id=r.id AND t.generation=r.generation) AS deadline_at FROM schedule_runs \
             r WHERE r.state='running'",
            &[],
        )
    }

    pub fn running_synthesis_count(&self) -> Result<f64> {
        let row = one(
            self.sql,
            "SELECT count(*) AS n FROM schedule_run_attempts WHERE profile='synthesis' AND state \
             IN ('starting','running')",
            &[],
        )?;
        Ok(count(row.as_ref(), "n"))
    }

    pub fn start_attempt(&self, attempt: &Attempt<'_>) -> Result<()> {
        self.rows(
            "INSERT INTO schedule_run_attempts(run_id,generation,phase,profile,cli,model,boot_id,\
             state,deadline_at,started_at) VALUES($1,$2,$3,$4,$5,$6,$7,'starting',$8,$9) ON \
             CONFLICT(run_id,generation) DO NOTHING",
            &[
                attempt.run_id.into(),
                attempt.generation.into(),
                attempt.phase.into(),
                attempt.profile.into(),
                attempt.cli.into(),
                attempt.model.into(),
                attempt.boot_id.into(),
                attempt.deadline_at.into(),
                self.now().into(),
            ],
        )?;
        Ok(())
    }

    pub fn end_attempt(&self, run: &str, generation: f64, state: &str) -> Result<()> {
        self.rows(
            "UPDATE schedule_run_attempts SET state=$3,ended_at=$4 WHERE run_id=$1 AND \
             generation=$2",
            &[
                run.into(),
                generation.into(),
                state.into(),
                self.now().into(),
            ],
        )?;
        Ok(())
    }

    pub fn attempts_to_reconcile(&self, boot: &str) -> Result<Vec<Row>> {
        self.rows(
            "SELECT * FROM schedule_run_attempts WHERE state IN ('starting','running') AND \
             (boot_id IS NULL OR boot_id<>$1)",
            &[boot.into()],
        )
    }

    pub fn record_phase(
        &self,
        run: &str,
        phase: &str,
        generation: f64,
        state: &str,
        receipt: &JsValue,
    ) -> Result<()> {
        let now = self.now();
        self.rows(
            "INSERT INTO schedule_run_phases(run_id,phase,generation,state,receipt,started_at,\
             finished_at) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(run_id,phase,generation) DO \
             UPDATE SET state=excluded.state,receipt=excluded.receipt,\
             finished_at=excluded.finished_at",
            &[
                run.into(),
                phase.into(),
                generation.into(),
                state.into(),
                Param::Json(receipt.clone()),
                now.as_str().into(),
                (state != "started").then_some(now.as_str()).into(),
            ],
        )?;
        Ok(())
    }

    pub fn ensure_delivery(&self, run: &str, target: &str) -> Result<Row> {
        self.rows(
            "INSERT INTO schedule_deliveries(id,run_id,target,state,created_at,updated_at) \
             VALUES($1,$2,$3,'pending',$4,$4) ON CONFLICT(run_id,target) DO NOTHING",
            &[
                new_id().into(),
                run.into(),
                target.into(),
                self.now().into(),
            ],
        )?;
        one(
            self.sql,
            "SELECT * FROM schedule_deliveries WHERE run_id=$1 AND target=$2",
            &[run.into(), target.into()],
        )?
        .ok_or_else(missing)
    }

    pub fn set_delivery(&self, id: &str, patch: &[(&'static str, Param)]) -> Result<()> {
        let sets: Vec<String> = patch
            .iter()
            .enumerate()
            .map(|(index, (column, _))| format!("{column}=${}", index + 2))
            .collect();
        let mut params: Vec<Param> = vec![id.into()];
        params.extend(patch.iter().map(|(_, value)| value.clone()));
        params.push(self.now().into());
        let set = format!(
            "schedule_deliveries SET {},updated_at=${}",
            sets.join(","),
            patch.len() + 2
        );
        self.update(&set, "id=$1", &params)?;
        Ok(())
    }

    pub fn deliveries_of(&self, run: &str) -> Result<Vec<Row>> {
        self.rows(
            "SELECT id,target,state,attempts,error_code,read_at FROM schedule_deliveries WHERE \
             run_id=$1",
            &[run.into()],
        )
    }

    /// Writes the artifact with its private effects, which no read gives back.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_artifact(
        &self,
        id: &str,
        run: &str,
        kind: &str,
        title: &str,
        body: &str,
        items: &JsValue,
        snapshot_refs: &JsValue,
        effects: &JsValue,
    ) -> Result<()> {
        self.rows(
            "INSERT INTO schedule_artifacts(id,run_id,kind,title,body_md,items,snapshot_refs,\
             effects,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT(run_id) DO NOTHING",
            &[
                id.into(),
                run.into(),
                kind.into(),
                title.into(),
                body.into(),
                Param::Json(items.clone()),
                Param::Json(snapshot_refs.clone()),
                Param::Json(effects.clone()),
                self.now().into(),
            ],
        )?;
        Ok(())
    }

    pub fn artifact_of_run(&self, run: &str) -> Result<Option<Row>> {
        one(
            self.sql,
            "SELECT id,run_id,kind,title,body_md,items,snapshot_refs,decision_request_ref,\
             authority,created_at,read_at FROM schedule_artifacts WHERE run_id=$1",
            &[run.into()],
        )
    }

    /// The effects awaiting a decision request, with the authority the artifact carries.
    pub fn pending_effects(&self, run: &str) -> Result<Option<Row>> {
        one(
            self.sql,
            "SELECT id,effects,authority,decision_request_ref FROM schedule_artifacts WHERE \
             run_id=$1",
            &[run.into()],
        )
    }

    pub fn set_decision_ref(&self, artifact: &str, reference: &str) -> Result<()> {
        self.rows(
            "UPDATE schedule_artifacts SET decision_request_ref=$2,effects='[]' WHERE id=$1 AND \
             decision_request_ref IS NULL AND authority='live'",
            &[artifact.into(), reference.into()],
        )?;
        Ok(())
    }

    /// Points the artifact to the request that replaced `old`, while it keeps its authority.
    pub fn replace_decision_ref(&self, run: &str, old: &str, new: &str) -> Result<bool> {
        let rows = self.rows(
            "UPDATE schedule_artifacts SET decision_request_ref=$3 WHERE run_id=$1 AND \
             decision_request_ref=$2 AND authority='live' RETURNING id",
            &[run.into(), old.into(), new.into()],
        )?;
        Ok(rows.len() == 1)
    }

    pub fn mark_artifact_read(&self, run: &str) -> Result<()> {
        self.rows(
            "UPDATE schedule_artifacts SET read_at=COALESCE(read_at,$2) WHERE run_id=$1",
            &[run.into(), self.now().into()],
        )?;
        Ok(())
    }

    pub fn mark_deliveries_read(&self, run: &str) -> Result<()> {
        self.rows(
            "UPDATE schedule_deliveries SET read_at=COALESCE(read_at,$2) WHERE run_id=$1 AND \
             target IN ('hub_inbox','app_window')",
            &[run.into(), self.now().into()],
        )?;
        Ok(())
    }

    /// Returns the runs whose read state changed. Marking unread leaves the deliveries as they are.
    pub fn set_runs_read(&self, runs: &[String], read: bool) -> Result<Vec<String>> {
        if runs.is_empty() {
            return Ok(Vec::new());
        }
        let mut timed: Vec<Param> = vec![self.now().into()];
        timed.extend(texts_of(runs));
        let rows = if read {
            self.rows(
                &format!(
                    "UPDATE schedule_artifacts SET read_at=$1 WHERE read_at IS NULL AND run_id IN \
                     ({}) RETURNING run_id",
                    placeholders(runs.len(), 2)
                ),
                &timed,
            )?
        } else {
            self.of_runs(
                "UPDATE schedule_artifacts SET read_at=NULL WHERE read_at IS NOT NULL AND run_id \
                 IN ({runs}) RETURNING run_id",
                runs,
            )?
        };
        if read {
            self.rows(
                &format!(
                    "UPDATE schedule_deliveries SET read_at=COALESCE(read_at,$1) WHERE target IN \
                     ('hub_inbox','app_window') AND read_at IS NULL AND run_id IN ({}) AND EXISTS \
                     (SELECT 1 FROM schedule_artifacts a WHERE a.run_id=schedule_deliveries.run_id)",
                    placeholders(runs.len(), 2)
                ),
                &timed,
            )?;
        }
        Ok(rows.iter().map(|row| text(row, "run_id")).collect())
    }

    /// Every unread run as read; with a project, also those of the schedules without one.
    pub fn mark_all_runs_read(&self, project: Option<&str>) -> Result<Vec<String>> {
        let rows = self.rows(
            "SELECT a.run_id FROM schedule_artifacts a JOIN schedule_runs r ON r.id=a.run_id JOIN \
             schedules s ON s.id=r.schedule_id WHERE (a.read_at IS NULL OR EXISTS (SELECT 1 FROM \
             schedule_deliveries d WHERE d.run_id=a.run_id AND d.target IN \
             ('hub_inbox','app_window') AND d.state='sent' AND d.read_at IS NULL)) AND ($1 IS NULL \
             OR s.project_id=$1 OR s.project_id IS NULL)",
            &[project.into()],
        )?;
        let ids: Vec<String> = rows.iter().map(|row| text(row, "run_id")).collect();
        let mut changed = Vec::new();
        for batch in ids.chunks(200) {
            changed.extend(self.set_runs_read(batch, true)?);
        }
        Ok(changed)
    }

    pub fn last_paused_at(&self, schedule: &str) -> Result<Option<String>> {
        let row = self.last_event(schedule, "schedule.paused")?;
        Ok(row.and_then(|row| optional(&row, "created_at")))
    }

    /// `live`, `unavailable` or `unknown`; a reference of another artifact is unknown.
    pub fn artifact_authority(&self, run: &str, reference: Option<&str>) -> Result<String> {
        let row = one(
            self.sql,
            "SELECT authority FROM schedule_artifacts WHERE run_id=$1 AND ($2 IS NULL OR \
             decision_request_ref=$2)",
            &[run.into(), reference.into()],
        )?;
        Ok(row.map_or_else(|| "unknown".to_owned(), |row| text(&row, "authority")))
    }

    pub fn set_item_state(
        &self,
        run: &str,
        ordinal: i64,
        kind: &str,
        effect_digest: Option<&str>,
        estimate: Option<&str>,
        state: &str,
    ) -> Result<()> {
        self.rows(
            "INSERT INTO schedule_item_states(run_id,ordinal,kind,effect_digest,estimate_id,state,\
             updated_at) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(run_id,ordinal) DO UPDATE SET \
             state=excluded.state,effect_digest=COALESCE(excluded.effect_digest,effect_digest),\
             estimate_id=COALESCE(excluded.estimate_id,estimate_id),updated_at=excluded.updated_at",
            &[
                run.into(),
                Param::Integer(ordinal),
                kind.into(),
                effect_digest.into(),
                estimate.into(),
                state.into(),
                self.now().into(),
            ],
        )?;
        Ok(())
    }

    pub fn item_states(&self, run: &str) -> Result<Vec<Row>> {
        self.rows(
            "SELECT ordinal,kind,effect_digest,estimate_id,state,updated_at FROM \
             schedule_item_states WHERE run_id=$1 ORDER BY ordinal",
            &[run.into()],
        )
    }

    /// One row per subject, generation and cause.
    pub fn add_incident(&self, incident: &Incident<'_>) -> Result<()> {
        self.rows(
            "INSERT INTO process_incidents(id,subject_kind,subject_id,generation,schedule_id,\
             run_id,team_id,member_id,session_id,project_id,cause,action,pid,process_started,\
             boot_id,observed_at,detail) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17) ON CONFLICT DO \
             NOTHING",
            &[
                new_id().into(),
                incident.subject_kind.into(),
                incident.subject_id.into(),
                incident.generation.clone().into(),
                incident.schedule_id.into(),
                incident.run_id.into(),
                incident.team_id.into(),
                incident.member_id.into(),
                incident.session_id.into(),
                incident.project_id.into(),
                incident.cause.into(),
                incident.action.into(),
                incident.pid.into(),
                incident.process_started.into(),
                incident.boot_id.into(),
                self.now().into(),
                Param::Json(incident.detail.clone()),
            ],
        )?;
        Ok(())
    }

    /// The incidents of the last seven days.
    pub fn incidents(
        &self,
        scope: &Scope,
        run: Option<&str>,
        schedule: Option<&str>,
        project: Option<&str>,
    ) -> Result<Vec<Row>> {
        self.rows(
            &format!(
                "SELECT subject_kind,subject_id,generation,schedule_id,run_id,team_id,member_id,\
                 project_id,cause,action,observed_at FROM process_incidents WHERE {} AND \
                 observed_at>=$4 AND ($1 IS NULL OR run_id=$1) AND ($2 IS NULL OR schedule_id=$2) \
                 AND ($3 IS NULL OR project_id=$3) ORDER BY observed_at DESC LIMIT 50",
                scope.project("process_incidents.project_id")
            ),
            &[
                run.into(),
                schedule.into(),
                project.into(),
                iso(self.now_ms - 7 * DAY_MS).into(),
            ],
        )
    }

    pub fn uncertain_deliveries(&self, scope: &Scope) -> Result<Vec<Row>> {
        self.rows(
            &format!(
                "SELECT d.id,d.run_id,d.target,d.updated_at,s.project_id FROM schedule_deliveries \
                 d JOIN schedule_runs r ON r.id=d.run_id JOIN schedules s ON s.id=r.schedule_id \
                 WHERE d.state='uncertain' AND {} AND ($1 IS NULL OR s.project_id=$1) ORDER BY \
                 d.updated_at DESC",
                scope.project("s.project_id")
            ),
            &[Param::Null],
        )
    }

    /// End-of-day closes lost beyond their grace in the last three days.
    pub fn overdue_closes(&self) -> Result<Vec<Row>> {
        self.rows(
            "SELECT r.id,r.scheduled_for FROM schedule_runs r JOIN schedules s ON \
             s.id=r.schedule_id WHERE s.template='daily_close' AND r.state='skipped' AND \
             r.skip_reason='misfire_out_of_grace' AND r.scheduled_for>=$1 ORDER BY \
             r.scheduled_for DESC",
            &[iso(self.now_ms - 3 * DAY_MS).into()],
        )
    }

    pub fn unread_deliveries(&self, project: Option<&str>) -> Result<Vec<Row>> {
        self.rows(
            "SELECT r.id AS run_id,a.id AS artifact_id,a.kind,a.title,r.scheduled_for FROM \
             schedule_deliveries d JOIN schedule_runs r ON r.id=d.run_id JOIN schedule_artifacts \
             a ON a.run_id=r.id JOIN schedules s ON s.id=r.schedule_id WHERE (s.project_id IS \
             NULL OR s.project_id NOT IN (SELECT project_id FROM archived_projects)) AND \
             d.target='hub_inbox' AND d.state='sent' AND d.read_at IS NULL AND ($1 IS NULL OR \
             s.project_id=$1 OR s.project_id IS NULL) ORDER BY r.scheduled_for DESC LIMIT 20",
            &[project.into()],
        )
    }

    /// The last run whose delivery to the app was sent.
    pub fn last_delivered_run(&self, schedule: &str) -> Result<Option<String>> {
        let row = one(
            self.sql,
            "SELECT r.scheduled_for FROM schedule_runs r JOIN schedule_deliveries d ON \
             d.run_id=r.id AND d.target='app_window' AND d.state='sent' WHERE r.schedule_id=$1 \
             ORDER BY r.scheduled_for DESC LIMIT 1",
            &[schedule.into()],
        )?;
        Ok(row.and_then(|row| optional(&row, "scheduled_for")))
    }

    /// Items in flight or uncertain, which keep a project from being deleted.
    pub fn blocking_items(&self, project: &str) -> Result<f64> {
        let row = one(
            self.sql,
            "SELECT count(*) AS n FROM schedule_item_states i JOIN schedule_runs r ON \
             r.id=i.run_id JOIN schedules s ON s.id=r.schedule_id WHERE s.project_id=$1 AND \
             i.state IN ('dispatching','uncertain')",
            &[project.into()],
        )?;
        Ok(count(row.as_ref(), "n"))
    }

    /// The runs that were cut and the deliveries nobody read, ten of each; `None` without any.
    pub fn attention(&self, scope: &Scope, project: Option<&str>) -> Result<Option<JsValue>> {
        let mut incidents = self.incidents(scope, None, None, project)?;
        let mut unread = self.unread_deliveries(project)?;
        if incidents.is_empty() && unread.is_empty() {
            return Ok(None);
        }
        incidents.truncate(10);
        unread.truncate(10);
        Ok(Some(object([
            ("interrupted_processes", jsons(&incidents)?),
            ("unread_deliveries", jsons(&unread)?),
        ])))
    }
}
