//! Looks at the work that the agents registered and writes down what somebody should do about it.
//! It asks nobody anything and starts nothing.

use std::time::Duration;

use hub_contracts::core::sha256;
use hub_js::{JsValue, stringify};
use hub_store::{Param, Row};
use tokio::time::MissedTickBehavior;

use super::access::iso;
use super::chat::Chat;
use super::presence::presence_by;
use super::room::{Room, date};
use crate::data::{Data, js, object};
use crate::error::Result;
use crate::sql::text;

const POLICY: &str = "2";
const BATCH: i32 = 100;
const EVERY_MS: i64 = 30_000;
const HISTORY: i32 = 1000;
const IDLE_GRACE_MS: i64 = 120_000;
const OBSERVATION_AGE_MS: i64 = 120_000;
const STATUS_COOLDOWN_MS: i64 = 120_000;
const STATUS_ATTEMPTS: i32 = 2;
const DELIVERY_ATTEMPTS: f64 = 5.0;
const LONGEST_DATE: i64 = 8_640_000_000_000_000;
const TICK: Duration = Duration::from_secs(5);

fn config() -> JsValue {
    let ms = |value: i64| js(value as f64);
    object([
        ("idleGraceMs", ms(IDLE_GRACE_MS)),
        ("observationMaxAgeMs", ms(OBSERVATION_AGE_MS)),
        ("statusCooldownMs", ms(STATUS_COOLDOWN_MS)),
        ("maxStatusAttempts", js(STATUS_ATTEMPTS)),
        ("maxDeliveryAttempts", js(DELIVERY_ATTEMPTS)),
    ])
}

#[derive(Clone, Debug, PartialEq)]
struct Decision {
    action: &'static str,
    reason: &'static str,
    evidence: Vec<String>,
    next: Option<i64>,
}

fn decide(action: &'static str, reason: &'static str, evidence: &[&str]) -> Decision {
    Decision {
        action,
        reason,
        evidence: evidence.iter().map(|&it| it.to_owned()).collect(),
        next: None,
    }
}

fn unknown(reason: &'static str) -> Decision {
    decide("UNKNOWN", reason, &[])
}

impl Decision {
    fn until(mut self, next: i64) -> Self {
        self.next = Some(next);
        self
    }

    fn told(&self) -> JsValue {
        object([
            ("action", js(self.action)),
            ("reason", js(self.reason)),
            ("evidence", js(self.evidence.clone())),
            ("nextEvaluationAt", ms(self.next)),
        ])
    }
}

fn ms(value: Option<i64>) -> JsValue {
    value.map_or(JsValue::Null, |value| js(value as f64))
}

/// A date that was written and that is not one.
const BROKEN: i64 = i64::MIN;

/// `None` when there is none, `BROKEN` when it is not a date.
fn moment(row: &Row, column: &str) -> Option<i64> {
    row.text(column)
        .map(|_| date(row, column).unwrap_or(BROKEN))
}

struct Delivery {
    notified: Option<i64>,
    read: Option<i64>,
    handled: Option<i64>,
    cancelled: Option<i64>,
    attempts: f64,
    next: Option<i64>,
    error: Option<String>,
}

impl Delivery {
    fn of(row: &Row) -> Option<Self> {
        row.text("delivery_message_id")?;
        Some(Self {
            notified: moment(row, "notified_at"),
            read: moment(row, "read_at"),
            handled: moment(row, "handled_at"),
            cancelled: moment(row, "cancelled_at"),
            attempts: row.number("attempts").unwrap_or_default(),
            next: moment(row, "next_attempt_at"),
            error: row.text("delivery_error").map(str::to_owned),
        })
    }

    fn told(&self) -> JsValue {
        object([
            ("notifiedAt", told_moment(self.notified)),
            ("readAt", told_moment(self.read)),
            ("handledAt", told_moment(self.handled)),
            ("cancelledAt", told_moment(self.cancelled)),
            ("attempts", js(self.attempts)),
            ("nextAttemptAt", told_moment(self.next)),
            ("error", self.error.as_deref().map_or(JsValue::Null, js)),
        ])
    }

    /// Of a report that was written down and that somebody has to read.
    fn decide(&self, now: i64) -> Decision {
        const HAS: &str = "report_persisted";
        let times = [self.notified, self.read, self.handled, self.cancelled];
        let is_whole = self.attempts >= 0.0 && self.attempts.fract() == 0.0;
        let valid = times.iter().flatten().all(|&at| is_past(at, now))
            && is_whole
            && self.next.is_none_or(is_date);
        if !valid {
            return decide("UNKNOWN", "invalid_delivery_state", &[HAS]);
        }
        if self.cancelled.is_some() {
            return decide("WAIT", "delivery_cancelled", &[HAS]);
        }
        if self.handled.is_some() {
            return decide("WAIT", "report_handled", &[HAS, "recipient_handled"]);
        }
        if self.read.is_some() {
            return decide("WAIT", "report_read_unhandled", &[HAS, "recipient_read"]);
        }
        let spent = self.attempts >= DELIVERY_ATTEMPTS;
        // An empty error counts as none.
        let failed = self.error.as_deref().is_some_and(|it| !it.is_empty());
        let notified = self.notified.is_some() && !failed;
        if notified && !spent {
            let evidence = [HAS, "transport_notified"];
            return decide("WAIT", "report_notified_unread", &evidence);
        }
        if !notified && self.attempts == 0.0 {
            return decide("WAIT", "delivery_pending", &[HAS]);
        }
        let Some(next) = self.next else {
            return decide("UNKNOWN", "delivery_deadline_unknown", &[HAS]);
        };
        if next > now {
            return decide("WAIT", "delivery_cooldown", &[HAS]).until(next);
        }
        match (notified, spent, failed) {
            // That the queue took it does not tell that anybody read it.
            (true, _, _) => decide(
                "ALERT",
                "unread_notification_budget_exhausted",
                &[HAS, "transport_notified", "recipient_not_read"],
            ),
            (_, true, _) => decide("ALERT", "delivery_attempts_exhausted", &[HAS]),
            (_, _, failed) => {
                let reason = match failed {
                    true => "delivery_failed",
                    false => "delivery_unread_after_deadline",
                };
                decide("RETRY_DELIVERY", reason, &[HAS, "transport_retry_due"])
            }
        }
    }
}

/// A broken date is told as what is left of it in JSON: nothing.
fn told_moment(value: Option<i64>) -> JsValue {
    ms(value.filter(|&at| at != BROKEN))
}

fn is_date(at: i64) -> bool {
    (0..=LONGEST_DATE).contains(&at)
}

fn is_past(at: i64, now: i64) -> bool {
    is_date(at) && at <= now
}

struct Look {
    now: i64,
    status: String,
    updated: i64,
    progress: Option<i64>,
    waits_for: Option<String>,
    report: Option<String>,
    state: String,
    seen: Option<i64>,
    since: Option<i64>,
    lease: Option<i64>,
    delivery: Option<Delivery>,
}

impl Look {
    fn of(row: &Row, now: i64) -> Self {
        let of_session = |name: &str| match name {
            "state" => row.text("session_state"),
            "closed_at" => row.text("session_closed_at"),
            name => row.text(name),
        };
        let own = |name: &str| row.text(name).map(str::to_owned);
        Self {
            now,
            status: text(row, "status"),
            updated: moment(row, "updated_at").unwrap_or(BROKEN),
            progress: moment(row, "last_progress_at"),
            waits_for: own("waiting_for"),
            report: own("report_message_id"),
            state: presence_by(of_session, now).state,
            seen: moment(row, "last_seen_at"),
            since: moment(row, "event_at"),
            lease: moment(row, "lease_until"),
            delivery: Delivery::of(row),
        }
    }

    fn told(&self, recipient: Option<&str>, is_there: bool) -> JsValue {
        let own = |value: &Option<String>| value.as_deref().map_or(JsValue::Null, js);
        object([
            ("now", ms(Some(self.now))),
            (
                "work",
                object([
                    ("status", js(self.status.as_str())),
                    ("updatedAt", told_moment(Some(self.updated))),
                    ("lastProgressAt", told_moment(self.progress)),
                    ("waitingFor", own(&self.waits_for)),
                    ("reportMessageId", own(&self.report)),
                ]),
            ),
            (
                "session",
                object([
                    ("state", js(self.state.as_str())),
                    ("observedAt", told_moment(self.seen)),
                    ("stateSince", told_moment(self.since)),
                    ("leaseUntil", told_moment(self.lease)),
                ]),
            ),
            (
                "recovery",
                object([
                    ("statusAttempts", js(0)),
                    ("lastStatusAttemptAt", JsValue::Null),
                    ("alertedAt", JsValue::Null),
                ]),
            ),
            ("delivery", self.told_delivery()),
            ("recipientId", recipient.map_or(JsValue::Null, js)),
            ("recipientAvailable", js(is_there)),
        ])
    }

    fn told_delivery(&self) -> JsValue {
        self.delivery.as_ref().map_or(JsValue::Null, Delivery::told)
    }

    fn decide(&self) -> Decision {
        let now = self.now;
        if !is_date(now) {
            return unknown("invalid_now");
        }
        let progressed = |at: i64| is_past(at, now) && at <= self.updated;
        if !is_past(self.updated, now) || !self.progress.is_none_or(progressed) {
            return unknown("invalid_work_timestamps");
        }
        let given = |value: &Option<String>| value.clone().filter(|it| !it.is_empty());
        if given(&self.report).is_some() {
            let missing = || decide("UNKNOWN", "delivery_receipt_unknown", &["report_persisted"]);
            let delivery = self.delivery.as_ref();
            return delivery.map_or_else(missing, |delivery| delivery.decide(now));
        }
        match (self.status.as_str(), given(&self.waits_for)) {
            ("completed", _) => return unknown("completed_without_report"),
            ("waiting", None) => return unknown("waiting_reason_unknown"),
            ("waiting", Some(what)) => {
                let evidence = format!("waiting_for:{what}");
                return decide("WAIT", "explicit_wait", &[&evidence]);
            }
            ("active", None) => {}
            _ => return unknown("inconsistent_work_state"),
        }
        self.of_session()
    }

    fn of_session(&self) -> Decision {
        let now = self.now;
        let past = |at: Option<i64>| at.filter(|&at| is_past(at, now));
        let lease = self.lease;
        let (Some(seen), Some(since)) = (past(self.seen), past(self.since)) else {
            return unknown("invalid_session_timestamps");
        };
        if since > seen || !lease.is_none_or(is_date) {
            return unknown("invalid_session_timestamps");
        }
        if now - seen > OBSERVATION_AGE_MS {
            return unknown("session_observation_stale");
        }
        let state = self.state.as_str();
        let told = format!("session:{state}");
        if state == "removed" || state == "offline" {
            return decide("UNKNOWN", "session_unavailable", &[&told]);
        }
        if lease.is_none_or(|lease| lease <= now) {
            return unknown("session_lease_expired");
        }
        if state != "idle" {
            return decide("UNKNOWN", "session_not_confirmed_idle", &[&told]);
        }
        let evidence = [
            "tracked_incomplete_work",
            "fresh_idle_observation",
            "valid_session_lease",
        ];
        let deadline = since.max(self.updated) + IDLE_GRACE_MS;
        if !is_date(deadline) {
            return unknown("invalid_idle_deadline");
        }
        if now < deadline {
            return decide("WAIT", "idle_grace", &evidence).until(deadline);
        }
        decide("ASK_STATUS", "incomplete_work_idle", &evidence)
    }
}

/// The channel of the thread is who coordinates: the leader of the channel of a member is not
/// its master. A thread of a team without a plan that is going on has nobody.
const DUE: &str = "SELECT w.*,s.agent_id,s.state AS session_state,s.closed_at AS \
    session_closed_at,s.last_seen_at,s.event_at,s.output_at,s.lease_until,c.leader_id AS \
    recipient_id,recipient.closed_at AS recipient_closed_at,recipient.removed_at AS \
    recipient_removed_at,recipient.lease_until AS recipient_lease_until,d.notified_at,d.read_at,\
    d.handled_at,d.cancelled_at,d.attempts,d.next_attempt_at,d.error AS delivery_error,\
    d.message_id AS delivery_message_id,o.fingerprint AS previous_fingerprint FROM \
    chat_work_state w JOIN chat_sessions s ON s.id=w.session_id JOIN chat_threads t ON \
    t.id=w.thread_id JOIN chat_channels c ON c.id=t.channel_id JOIN chat_channels own ON \
    own.id=s.channel_id LEFT JOIN chat_team_plans p ON \
    p.root_thread_id=COALESCE(t.team_root_thread_id,t.id) LEFT JOIN chat_sessions recipient ON \
    recipient.id=c.leader_id LEFT JOIN chat_deliveries d ON d.message_id=w.report_message_id AND \
    d.recipient_id=c.leader_id LEFT JOIN chat_watchdog_observations o ON \
    o.session_id=w.session_id AND o.work_id=w.work_id WHERE s.removed_at IS NULL AND c.closed_at \
    IS NULL AND own.closed_at IS NULL AND t.state='open' AND (c.kind<>'virtual' OR c.activated_at \
    IS NOT NULL) AND (own.kind<>'virtual' OR own.activated_at IS NOT NULL) AND ((p.id IS NULL AND \
    t.team_root_thread_id IS NULL AND s.channel_id=t.channel_id) OR (p.state IN \
    ('launching','launched','partial','uncertain','active') AND p.master_channel_id=t.channel_id \
    AND p.created_by=c.leader_id AND EXISTS(SELECT 1 FROM chat_sessions leader WHERE \
    leader.id=p.created_by AND leader.removed_at IS NULL AND leader.closed_at IS NULL) AND \
    ((s.id=p.created_by AND s.channel_id=p.master_channel_id) OR EXISTS(SELECT 1 FROM \
    chat_team_members member WHERE member.team_id=p.id AND member.session_id=s.id AND \
    member.channel_id=s.channel_id AND member.state='joined')))) AND (o.session_id IS NULL OR \
    o.work_version<>w.version OR o.next_scan_at<=$1) ORDER BY \
    COALESCE(o.next_scan_at,'1970-01-01T00:00:00.000Z'),w.session_id,w.work_id LIMIT $2";

fn observe(room: &Room<'_, '_>, may: &dyn Fn(&str) -> bool) -> Result<()> {
    let now = room.now;
    let at = iso(now);
    let config = Param::Json(config());
    for row in room.sql.query(DUE, &[at.as_str().into(), BATCH.into()])? {
        let look = Look::of(&row, now);
        let recipient = row.text("recipient_id");
        let may = may(&text(&row, "agent_id"));
        let has_report = look.report.as_deref().is_some_and(|it| !it.is_empty());
        let mut decision = match may {
            true => look.decide(),
            false => decide("WAIT", "client_disabled", &[]),
        };
        if may && has_report && row.text("session_id") == recipient {
            let evidence = ["report_persisted", "worker_is_coordinator"];
            decision = decide("WAIT", "coordinator_report_persisted", &evidence);
        }
        let is_there = recipient.is_some_and(|it| !it.is_empty())
            && row.text("recipient_closed_at").is_none()
            && row.text("recipient_removed_at").is_none()
            && date(&row, "recipient_lease_until") > Some(now);
        if decision.action == "RETRY_DELIVERY" && !is_there {
            let evidence = ["report_persisted"];
            decision = decide("UNKNOWN", "report_recipient_unavailable", &evidence);
        }
        // Without the clocks, which always change.
        let mut same = Data::default();
        same.set("policy", POLICY);
        same.put("config".into(), self::config());
        same.set("version", row.number("version").unwrap_or_default());
        same.set("action", decision.action);
        same.set("reason", decision.reason);
        same.put("evidence".into(), js(decision.evidence.clone()));
        same.set("recipient", recipient);
        same.put("delivery".into(), look.told_delivery());
        let same = stringify(&same.into_value());
        let fingerprint = sha256(same.as_bytes());
        let next = decision.next.unwrap_or(i64::MAX).min(now + EVERY_MS);
        let snapshot = Param::Json(look.told(recipient, is_there));
        let told = Param::Json(decision.told());
        let version = Param::from(row.number("version"));
        let [session, work] = ["session_id", "work_id"].map(|it| Param::from(row.text(it)));
        room.sql.query(
            "INSERT INTO chat_watchdog_observations(session_id,work_id,work_version,\
             policy_version,policy_config,decision,snapshot,fingerprint,first_observed_at,\
             last_observed_at,next_scan_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$9,$10) ON \
             CONFLICT(session_id,work_id) DO UPDATE SET work_version=excluded.work_version,\
             policy_version=excluded.policy_version,policy_config=excluded.policy_config,\
             decision=excluded.decision,snapshot=excluded.snapshot,\
             fingerprint=excluded.fingerprint,last_observed_at=excluded.last_observed_at,\
             next_scan_at=excluded.next_scan_at",
            &[
                session.clone(),
                work.clone(),
                version.clone(),
                POLICY.into(),
                config.clone(),
                told.clone(),
                snapshot.clone(),
                fingerprint.as_str().into(),
                at.as_str().into(),
                iso(next.max(now + 1)).into(),
            ],
        )?;
        if row.text("previous_fingerprint") != Some(&fingerprint) {
            room.sql.query(
                "INSERT INTO chat_watchdog_events(session_id,work_id,work_version,\
                 policy_version,policy_config,decision,snapshot,observed_at) \
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
                &[
                    session,
                    work,
                    version,
                    POLICY.into(),
                    config.clone(),
                    told,
                    snapshot,
                    at.as_str().into(),
                ],
            )?;
        }
    }
    let query = "DELETE FROM chat_watchdog_events WHERE seq <= (SELECT max(seq)-$1 FROM \
                 chat_watchdog_events)";
    room.sql.query(query, &[HISTORY.into()])?;
    Ok(())
}

/// Looks once. Nothing while the collaboration is off.
pub async fn look_once(chat: &Chat) -> Result<()> {
    if !chat.store.context.switches.collaboration() {
        return Ok(());
    }
    let own = chat.clone();
    chat.write(move |room| observe(room, &|agent| own.may_ask(agent)))
        .await
}

/// Looks every time that something changes, and every few seconds, until it is dropped.
pub async fn watch(chat: Chat) {
    let mut changes = chat.changes();
    let mut every = tokio::time::interval(TICK);
    every.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = every.tick() => {}
            changed = changes.changed() => if changed.is_err() {
                return;
            },
        }
        if look_once(&chat).await.is_err() {
            let message = "No se pudo registrar la observación del watchdog local";
            chat.store.context.log.write(message, "");
        }
    }
}
