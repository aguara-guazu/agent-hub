//! The work that a session says it does in a thread, apart from what the hub knows of it.

use std::sync::LazyLock;

use hub_contracts::core::sha256;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, number, one_of, string};
use hub_js::{JsValue, parse_date, stringify};
use hub_store::{Param, Row};
use serde_json::Value;

use super::access::{iso, may_write};
use super::presence::{column, presence_by};
use super::reading::Readable;
use super::room::{Room, date, field, refused};
use super::{keyed, paged};
use crate::data::{Data, js, object, string as text_of};
use crate::error::Result;
use crate::presence::ACTIVE_PLANS;
use crate::sql::{json, one, text};

/// An observation older than this says nothing of now.
const FRESH_MS: i64 = 60_000;

pub static UPDATE: LazyLock<Schema> = LazyLock::new(|| {
    fn waits(input: &Value) -> Result<bool, &'static str> {
        Ok((input["event"] == "waiting") == input["waiting_for"].is_string())
    }
    fn reports(input: &Value) -> Result<bool, &'static str> {
        Ok((input["event"] == "completed") == input["report_message_id"].is_string())
    }
    let events = one_of(&["started", "progress", "waiting", "completed"]);
    let reasons = one_of(&["human", "permission", "agent", "tool", "schedule"]);
    keyed(vec![
        ("thread_id", id()),
        ("work_id", string().trim().min(1).max(200)),
        ("request_id", string().min(1).max(200)),
        ("expected_version", number().int().min(0)),
        ("event", events),
        ("summary", string().trim().min(1).max(2000)),
        ("waiting_for", reasons.optional()),
        ("report_message_id", id().optional()),
    ])
    .refine_with(
        waits,
        "waiting_for corresponde únicamente al evento waiting",
    )
    .refine_with(
        reports,
        "completed requiere el mensaje de reporte; otros eventos no lo aceptan",
    )
});
pub static LIST: LazyLock<Schema> = LazyLock::new(|| keyed(paged(vec![("thread_id", id())])));

impl Room<'_, '_> {
    /// The thread, once the session may work in it.
    fn workplace(&self, who: &Row, id: &str) -> Result<Row> {
        let thread = self.thread(id)?;
        let thread = thread.ok_or_else(|| refused(404, "Hilo inexistente"))?;
        let channel = text(&thread, "channel_id");
        self.reachable(&channel)?;
        let own = who.text("id").unwrap_or_default();
        let rooted = self.team_root(&thread)?;
        if !rooted && may_write(self.sql, own, &channel)?.is_some() {
            self.writable(&channel)?;
            return Ok(thread);
        }
        self.writable(who.text("channel_id").unwrap_or_default())?;
        let team = self.team_of_thread(who, &thread)?;
        let message = "El hilo no pertenece a tu canal o equipo activo";
        check(team.is_some(), message, 403)?;
        Ok(thread)
    }

    pub(super) fn update_work(&self, who: &Row, input: &Value) -> Result<JsValue> {
        self.workplace(who, field(input, "thread_id"))?;
        let own = who.text("id").unwrap_or_default();
        let of = |key: &str| input[key].as_str();
        let told = |key: &str| of(key).map_or(JsValue::Null, js);
        let expected = input["expected_version"].as_f64().unwrap_or_default();
        let asked = object([
            ("thread_id", told("thread_id")),
            ("work_id", told("work_id")),
            ("expected_version", JsValue::Number(expected)),
            ("event", told("event")),
            ("summary", told("summary")),
            ("waiting_for", told("waiting_for")),
            ("report_message_id", told("report_message_id")),
        ]);
        let hash = sha256(stringify(&asked).as_bytes());
        let request: [Param; 2] = [own.into(), field(input, "request_id").into()];
        let query = "SELECT request_hash,snapshot FROM chat_work_events WHERE session_id=$1 AND \
                     request_id=$2";
        if let Some(prior) = one(self.sql, query, &request)? {
            let same = prior.text("request_hash") == Some(&hash);
            let message = "request_id ya usado con otro estado de trabajo";
            check(same, message, 409)?;
            return Ok(prior.json("snapshot")?.cloned().unwrap_or(JsValue::Null));
        }
        let (work, thread, event) = (
            field(input, "work_id"),
            field(input, "thread_id"),
            field(input, "event"),
        );
        let query = "SELECT * FROM chat_work_state WHERE session_id=$1 AND work_id=$2";
        let current = one(self.sql, query, &[own.into(), work.into()])?;
        let version = current
            .as_ref()
            .and_then(|current| current.number("version"));
        let version = version.unwrap_or_default();
        let message = "Versión de trabajo desactualizada; volvé a leer el estado";
        check(version == expected, message, 409)?;
        if let Some(current) = &current {
            let same = current.text("thread_id") == Some(thread);
            check(same, "El trabajo pertenece a otro hilo", 409)?;
            let done = current.text("status") == Some("completed");
            let message = "Un trabajo finalizado no se reabre; usá otro work_id";
            check(!done, message, 409)?;
        }
        let begins = event == "started";
        let message = "Primero registrá started; un trabajo existente no se inicia de nuevo";
        check(begins == current.is_none(), message, 409)?;
        let report = of("report_message_id");
        if let Some(report) = report {
            let query =
                "SELECT id FROM chat_messages WHERE id=$1 AND thread_id=$2 AND author_id=$3";
            let mine = self.has(query, &[report.into(), thread.into(), own.into()])?;
            let message = "El reporte debe ser un mensaje propio del mismo hilo";
            check(mine, message, 400)?;
            self.deliver_report(own, thread, report)?;
        }
        let now = iso(self.now);
        let status = match event {
            "waiting" | "completed" => event,
            _ => "active",
        };
        // To begin, to be connected or to stop does not prove that the work goes forward.
        let before = current
            .as_ref()
            .and_then(|current| current.text("last_progress_at"));
        let progress = if event == "progress" {
            Some(now.as_str())
        } else {
            before
        };
        let saved = one(
            self.sql,
            "INSERT INTO chat_work_state(session_id,work_id,thread_id,status,summary,waiting_for,\
             last_progress_at,reported_at,report_message_id,version,updated_at) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT(session_id,work_id) DO UPDATE \
             SET status=excluded.status,summary=excluded.summary,waiting_for=excluded.waiting_for,\
             last_progress_at=excluded.last_progress_at,reported_at=excluded.reported_at,\
             report_message_id=excluded.report_message_id,version=excluded.version,\
             updated_at=excluded.updated_at RETURNING *",
            &[
                own.into(),
                work.into(),
                thread.into(),
                status.into(),
                field(input, "summary").into(),
                of("waiting_for").into(),
                progress.into(),
                report.map(|_| now.as_str()).into(),
                report.into(),
                (version + 1.0).into(),
                now.as_str().into(),
            ],
        )?;
        let saved = saved.ok_or_else(|| refused(500, "error interno"))?;
        let mut answer = Data::new(Some(&json(&saved)?));
        answer.set("source", "agent");
        let receipt = report.map_or(JsValue::Null, |_| js("persisted"));
        answer.put("report_receipt".into(), receipt);
        let answer = answer.into_value();
        let [session, request] = request;
        self.sql.query(
            "INSERT INTO chat_work_events(session_id,request_id,request_hash,snapshot) \
             VALUES($1,$2,$3,$4)",
            &[session, request, hash.into(), Param::Json(answer.clone())],
        )?;
        Ok(answer)
    }

    /// The report of a member goes to the coordinator of its plan, also when it did not mention
    /// it. A delivery that was cancelled goes out again.
    fn deliver_report(&self, own: &str, thread: &str, report: &str) -> Result<()> {
        let query = format!(
            "SELECT p.created_by FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id \
             WHERE m.session_id=$1 AND m.state='joined' AND p.state IN ({ACTIVE_PLANS}) LIMIT 1"
        );
        let plan = one(self.sql, &query, &[own.into()])?;
        let leader = plan.map(|plan| text(&plan, "created_by"));
        let Some(leader) = leader.filter(|leader| leader != own) else {
            return Ok(());
        };
        let channel = self
            .thread(thread)?
            .map(|thread| text(&thread, "channel_id"));
        let reads = match channel {
            Some(channel) => Readable::of(self.sql, &leader, self.now)?.has(self.sql, &channel)?,
            None => false,
        };
        let message = "El coordinador del plan no puede leer este hilo; reportá el cierre en tu \
                       work_thread_id.";
        check(reads, message, 409)?;
        let params: [Param; 2] = [report.into(), leader.as_str().into()];
        let query = "INSERT OR IGNORE INTO chat_deliveries(message_id,recipient_id) VALUES($1,$2)";
        self.sql.query(query, &params)?;
        self.sql.query(
            "UPDATE chat_deliveries SET cancelled_at=NULL,error=NULL,notified_at=CASE WHEN read_at \
             IS NULL THEN NULL ELSE notified_at END,attempts=CASE WHEN read_at IS NULL THEN 0 ELSE \
             attempts END,next_attempt_at=CASE WHEN read_at IS NULL THEN now() ELSE \
             next_attempt_at END WHERE message_id=$1 AND recipient_id=$2 AND cancelled_at IS NOT \
             NULL AND handled_at IS NULL",
            &params,
        )?;
        let query = "SELECT 1 FROM chat_deliveries WHERE message_id=$1 AND recipient_id=$2 AND \
                     (cancelled_at IS NULL OR handled_at IS NOT NULL)";
        let message = "No se pudo dejar activa la entrega del reporte al coordinador; volvé a \
                       intentarlo.";
        check(self.has(query, &params)?, message, 409)?;
        let query = "SELECT turn_id FROM chat_turns WHERE session_id=$1 AND terminal_at IS NULL \
                     ORDER BY opened_at DESC LIMIT 1";
        let Some(turn) = one(self.sql, query, &[own.into()])? else {
            return Ok(());
        };
        self.sql.query(
            "UPDATE chat_turns SET chat_sent_at=COALESCE(chat_sent_at,now()),report_recipient_id=$3 \
             WHERE session_id=$1 AND turn_id=$2",
            &[
                own.into(),
                turn.text("turn_id").into(),
                leader.as_str().into(),
            ],
        )?;
        self.sql.query(
            "UPDATE chat_status_notices SET cancelled_at=now(),error='El agente ya reportó al \
             coordinador' WHERE session_id=$1 AND recipient_id=$2 AND turn_id IN (SELECT turn_id \
             FROM chat_turns WHERE session_id=$1 AND terminal_at IS NULL) AND cause NOT IN \
             ('liveness','response_due','delivery_stalled') AND handled_at IS NULL AND \
             cancelled_at IS NULL",
            &[own.into(), leader.into()],
        )?;
        Ok(())
    }

    pub(super) fn work(&self, who: &Row, input: &Value) -> Result<JsValue> {
        let thread = self.workplace(who, field(input, "thread_id"))?;
        let query = "SELECT w.*,s.state AS session_state,s.closed_at AS session_closed_at,'agent' \
                     AS source,s.removed_at,s.lease_until,s.event_at,s.output_at,o.work_version AS \
                     observed_version,o.policy_version,o.decision,o.last_observed_at,o.snapshot,\
                     t.state AS thread_state,c.closed_at AS channel_closed_at,c.leader_id AS \
                     to_id,r.closed_at AS to_closed_at,r.removed_at AS to_removed_at,\
                     r.lease_until AS to_lease_until,d.message_id AS receipt_id,d.notified_at,\
                     d.read_at,d.handled_at,d.cancelled_at,d.attempts,d.next_attempt_at,d.error \
                     FROM chat_work_state w JOIN chat_sessions s ON s.id=w.session_id JOIN \
                     chat_threads t ON t.id=w.thread_id JOIN chat_channels c ON c.id=t.channel_id \
                     LEFT JOIN chat_sessions r ON r.id=c.leader_id LEFT JOIN \
                     chat_watchdog_observations o ON o.session_id=w.session_id AND \
                     o.work_id=w.work_id LEFT JOIN chat_deliveries d ON \
                     d.message_id=w.report_message_id AND d.recipient_id=c.leader_id WHERE \
                     w.thread_id=$1";
        let order = "updated_at DESC,session_id,work_id";
        let page = self.page(query, vec![thread.text("id").into()], order, input)?;
        let mut items = Vec::with_capacity(page.rows.len());
        for work in &page.rows {
            items.push(self.told_work(work)?);
        }
        Ok(page.answer(items))
    }

    fn told_work(&self, work: &Row) -> Result<JsValue> {
        let all = json(work)?;
        let of_session = |name: &str| match name {
            "state" => work.text("session_state"),
            "closed_at" => work.text("session_closed_at"),
            name => work.text(name),
        };
        let status = presence_by(of_session, self.now);
        let mut told = Data::new(Some(&all));
        for key in [
            "removed_at",
            "lease_until",
            "event_at",
            "output_at",
            "observed_version",
            "policy_version",
            "decision",
            "last_observed_at",
            "snapshot",
            "thread_state",
            "channel_closed_at",
            "to_id",
            "to_closed_at",
            "to_removed_at",
            "to_lease_until",
            "receipt_id",
            "notified_at",
            "read_at",
            "handled_at",
            "cancelled_at",
            "attempts",
            "next_attempt_at",
            "error",
        ] {
            told.remove(key);
        }
        told.set("session_state", status.state.as_str());
        told.put(
            "session_state_reason".into(),
            status.reason.map_or(JsValue::Null, js),
        );
        told.put("session_state_observed_at".into(), column(work, "event_at"));
        told.set("connection_state", status.connection);
        let of = |key: &str| all.get(key).cloned().unwrap_or(JsValue::Null);
        let watchdog = match work.text("last_observed_at") {
            None => JsValue::Null,
            Some(observed) => object([
                ("mode", js("shadow")),
                ("work_version", of("observed_version")),
                ("policy_version", of("policy_version")),
                ("decision", of("decision")),
                ("last_observed_at", js(observed)),
                ("stale", js(self.is_stale(work, &of, &status.state))),
            ]),
        };
        told.put("watchdog".into(), watchdog);
        Ok(told.into_value())
    }

    /// Whether anything the observation looked at is not as it was.
    fn is_stale(&self, work: &Row, of: &impl Fn(&str) -> JsValue, state: &str) -> bool {
        let snapshot = of("snapshot");
        let seen = |key: &str| snapshot.get(key).cloned();
        let observed = date(work, "last_observed_at");
        let session = seen("session").and_then(|session| text_of(session.get("state")));
        let to = work.text("to_id");
        let connected = date(work, "to_lease_until").is_some_and(|until| until > self.now);
        let there = to.is_some_and(|to| !to.is_empty())
            && work.text("to_closed_at").is_none()
            && work.text("to_removed_at").is_none()
            && connected;
        let same_recipient = match (to, seen("recipientId")) {
            (Some(to), Some(JsValue::String(seen))) => seen.to_string_lossy() == to,
            (None, Some(JsValue::Null)) => true,
            _ => false,
        };
        let later = date(work, "event_at") > observed && observed.is_some();
        let old = observed.is_some_and(|observed| {
            self.now.saturating_sub(observed) > FRESH_MS || observed > self.now
        });
        of("observed_version") != of("version")
            || work.text("thread_state") != Some("open")
            || work.text("channel_closed_at").is_some()
            || session.as_deref() != Some(state)
            || !same_recipient
            || seen("recipientAvailable") != Some(JsValue::Bool(there))
            || seen("delivery").map(|delivery| stringify(&delivery))
                != Some(stringify(&receipt(work, of)))
            || later
            || old
    }
}

/// How the report reached who leads, as the observation keeps it.
fn receipt(work: &Row, of: &impl Fn(&str) -> JsValue) -> JsValue {
    if work.text("receipt_id").is_none() {
        return JsValue::Null;
    }
    let at = |key: &str| {
        let at = work.text(key).and_then(parse_date);
        at.map_or(JsValue::Null, js)
    };
    object([
        ("notifiedAt", at("notified_at")),
        ("readAt", at("read_at")),
        ("handledAt", at("handled_at")),
        ("cancelledAt", at("cancelled_at")),
        ("attempts", of("attempts")),
        ("nextAttemptAt", at("next_attempt_at")),
        ("error", of("error")),
    ])
}
