//! The private notices of the hub: an agent that stopped without a word, a request nobody
//! answered, a message that did not arrive, a process that is gone. Each one is left once, and
//! goes away by itself when it no longer applies.

use hub_js::{JsValue, format_number, parse};
use hub_store::{Param, Row};

use super::access::{Membership, iso, membership};
use super::reading;
use super::room::{Room, between_hubs, id_of};
use super::turns::waits;
use crate::data::{Data, list, new_id, object, string};
use crate::error::Result;
use crate::presence::ACTIVE_PLANS;
use crate::sql::{exists, one, text};

/// Between two notices about the same session to the same one.
const COOLDOWN_MS: i64 = 300_000;
const DAY_MS: i64 = 86_400_000;
const RESPONSE: &str = "response:";
const STALLED: &str = "stalled:";

/// Who has to know what a session did.
pub(super) struct RouteTo {
    pub source: Row,
    pub recipient: Row,
    /// The first thread of its plan.
    pub root: Option<Row>,
}

/// A request, for the notice that it has no answer yet.
#[derive(Clone, Copy)]
struct Request<'a> {
    message: &'a str,
    /// The session that owes something.
    from: &'a str,
    /// The one that waits, which gets the notice.
    to: &'a str,
    thread: &'a str,
}

struct Notice<'a> {
    session: &'a str,
    turn: String,
    cause: &'a str,
    channel: Option<&'a str>,
    team: Option<&'a str>,
    to: &'a str,
    thread: Option<String>,
    text: String,
}

/// Why the process of a member is out of reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lost {
    Restart,
    Exited,
    Unowned,
}

impl Room<'_, '_> {
    /// To be offline does not matter here: the notice waits for its leader.
    pub(super) fn route_of(&self, turn: &Row) -> Result<Option<RouteTo>> {
        self.route(
            turn.text("session_id").unwrap_or_default(),
            turn.text("channel_id"),
            turn.text("team_id"),
        )
    }

    fn route(
        &self,
        session: &str,
        channel: Option<&str>,
        team: Option<&str>,
    ) -> Result<Option<RouteTo>> {
        let source = one(
            self.sql,
            "SELECT s.* FROM chat_sessions s JOIN chat_channels c ON c.id=s.channel_id WHERE \
             s.id=$1 AND s.channel_id=$2 AND s.removed_at IS NULL AND s.cli_kind<>'hub' AND \
             c.closed_at IS NULL AND (c.kind<>'virtual' OR c.activated_at IS NOT NULL)",
            &[session.into(), channel.into()],
        )?;
        let Some(source) = source else {
            return Ok(None);
        };
        let mut to = text(&source, "channel_id");
        let mut root = None;
        if let Some(team) = team.filter(|team| !team.is_empty()) {
            let query = format!(
                "SELECT p.* FROM chat_team_plans p JOIN chat_team_members m ON m.team_id=p.id JOIN \
                 chat_channels c ON c.id=p.master_channel_id JOIN chat_sessions leader ON \
                 leader.id=p.created_by WHERE p.id=$1 AND m.session_id=$2 AND m.channel_id=$3 AND \
                 m.state='joined' AND p.state IN ({ACTIVE_PLANS}) AND c.closed_at IS NULL AND \
                 c.leader_id=p.created_by AND leader.channel_id=c.id AND leader.removed_at IS NULL"
            );
            let params = [team.into(), session.into(), to.as_str().into()];
            let Some(plan) = one(self.sql, &query, &params)? else {
                return Ok(None);
            };
            to = text(&plan, "master_channel_id");
            let query = "SELECT * FROM chat_threads WHERE id=$1 AND channel_id=$2";
            let params = [plan.text("root_thread_id").into(), to.as_str().into()];
            root = one(self.sql, query, &params)?;
            if root.is_none() {
                return Ok(None);
            }
        }
        // A leader may be at home in another channel.
        let recipient = one(
            self.sql,
            "SELECT s.* FROM chat_channels c JOIN chat_sessions s ON s.id=c.leader_id WHERE \
             c.id=$1 AND c.closed_at IS NULL AND s.removed_at IS NULL AND s.cli_kind<>'hub'",
            &[to.into()],
        )?;
        let recipient = recipient.filter(|found| found.text("id") != source.text("id"));
        Ok(recipient.map(|recipient| RouteTo {
            source,
            recipient,
            root,
        }))
    }

    /// Without the ids of what is out of sight.
    pub(super) fn pending(&self, session: &str) -> Result<JsValue> {
        self.cancel_stale_notices()?;
        let found = self.sql.query(
            "SELECT * FROM (SELECT d.message_id,m.thread_id,m.created_at,t.channel_id,c.kind AS \
             channel_kind FROM chat_deliveries d JOIN chat_messages m ON m.id=d.message_id JOIN \
             chat_threads t ON t.id=m.thread_id JOIN chat_channels c ON c.id=t.channel_id WHERE \
             d.recipient_id=$1 AND d.read_at IS NULL AND d.cancelled_at IS NULL AND ($2=1 OR \
             c.kind<>'inter-hub') UNION ALL SELECT id AS message_id,NULL AS \
             thread_id,created_at,channel_id,(SELECT kind FROM chat_channels WHERE id=channel_id) \
             AS channel_kind FROM chat_status_notices WHERE recipient_id=$1 AND read_at IS NULL AND \
             handled_at IS NULL AND cancelled_at IS NULL AND ($2=1 OR channel_id IS NULL OR \
             channel_id NOT IN (SELECT id FROM chat_channels WHERE kind='inter-hub'))) ORDER BY \
             created_at,message_id LIMIT 100",
            &[session.into(), self.flags()],
        )?;
        let told = |row: &Row| {
            let of = |name| super::presence::column(row, name);
            object([
                ("message_id", of("message_id")),
                ("thread_id", of("thread_id")),
                ("created_at", of("created_at")),
            ])
        };
        Ok(JsValue::Array(found.iter().map(told).collect()))
    }

    fn leave(&self, notice: Notice<'_>) -> Result<()> {
        self.sql.query(
            "INSERT OR IGNORE INTO chat_status_notices(id,session_id,turn_id,cause,channel_id,\
             team_id,recipient_id,work_thread_id,text,created_at) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            &[
                new_id().into(),
                notice.session.into(),
                notice.turn.into(),
                notice.cause.into(),
                notice.channel.into(),
                notice.team.into(),
                notice.to.into(),
                notice.thread.into(),
                notice.text.into(),
                iso(self.now).into(),
            ],
        )?;
        Ok(())
    }

    fn has_pending_notice(&self, from: &str, to: &str) -> Result<bool> {
        let query = "SELECT 1 FROM chat_status_notices WHERE session_id=$1 AND recipient_id=$2 AND \
                     handled_at IS NULL AND cancelled_at IS NULL";
        self.has(query, &[from.into(), to.into()])
    }

    /// Of the turns that ended some time ago, those that nobody reported.
    pub(super) fn silent_turns(&self, grace: i64) -> Result<Vec<Row>> {
        self.cancel_stale_notices()?;
        let query = "SELECT t.session_id,t.turn_id FROM chat_turns t WHERE t.terminal_at IS NOT \
                     NULL AND t.terminal_at<=$1 AND t.alerted_at IS NULL AND t.chat_sent_at IS \
                     NULL ORDER BY t.opened_at DESC";
        let params = [iso(self.now.saturating_sub(grace)).into()];
        Ok(self.sql.query(query, &params)?)
    }

    /// Tells the coordinator, once, that an agent stopped without saying anything.
    pub(super) fn tell_silence(&self, turn: &Row, grace: i64) -> Result<()> {
        let (session, id) = (text(turn, "session_id"), text(turn, "turn_id"));
        let limit = iso(self.now.saturating_sub(grace));
        let turn = self.turn(&session, &id)?.filter(|turn| {
            let ended = turn.text("terminal_at");
            let told = turn.text("alerted_at").is_some() || turn.text("chat_sent_at").is_some();
            !told && ended.is_some_and(|ended| ended <= limit.as_str())
        });
        let Some(turn) = turn else {
            return Ok(());
        };
        let finish = || {
            let query = "UPDATE chat_turns SET alerted_at=$3 WHERE session_id=$1 AND turn_id=$2";
            let params: [Param; 3] = [
                session.as_str().into(),
                id.as_str().into(),
                iso(self.now).into(),
            ];
            self.sql.query(query, &params).map(|_| ())
        };
        // With a newer turn, this silence is of the past.
        let query = "SELECT 1 FROM chat_turns WHERE session_id=$1 AND opened_at>$2 LIMIT 1";
        let params = [session.as_str().into(), turn.text("opened_at").into()];
        if self.has(query, &params)? {
            return Ok(finish()?);
        }
        let waited = turn.number("waiting_at_close").unwrap_or_default() != 0.0;
        let route = self.route_of(&turn)?.filter(|route| {
            let busy = route.source.text("state") == Some("busy");
            !waited && !busy
        });
        let Some(route) = route else {
            return Ok(finish()?);
        };
        let work = self.unfinished_work(&session)?;
        if !work.is_empty() && work.iter().all(waits) {
            return Ok(finish()?);
        }
        let (from, to) = (id_of(&route.source), id_of(&route.recipient));
        let recent = self.has(
            "SELECT 1 FROM chat_status_notices WHERE session_id=$1 AND recipient_id=$2 AND \
             ((handled_at IS NULL AND cancelled_at IS NULL) OR created_at>$3) LIMIT 1",
            &[
                from.as_str().into(),
                to.as_str().into(),
                iso(self.now.saturating_sub(COOLDOWN_MS)).into(),
            ],
        )?;
        if recent {
            // It waits: what is missing now must not be lost because of the last one.
            return Ok(());
        }
        let thread = self.work_thread(&turn, &route)?;
        let label = text(&route.source, "label");
        self.leave(Notice {
            session: &from,
            turn: id.clone(),
            cause: turn.text("terminal_cause").unwrap_or_default(),
            channel: turn.text("channel_id"),
            team: turn.text("team_id"),
            to: &to,
            thread,
            text: format!(
                "{label} ended activity and missed the report deadline without notifying the \
                 coordinator. Mention it in the work thread to request a Hub status report. Never \
                 read its terminal, output, logs or transcript; never restart or close processes. \
                 Already reported or explicit wait: handle this notice without waking it. Offline: \
                 report that limitation. Private notice, not a thread."
            ),
        })?;
        Ok(finish()?)
    }

    /// Where to ask the agent: the thread of its work, the one of its plan or the last one of its
    /// channel where it took part.
    fn work_thread(&self, turn: &Row, route: &RouteTo) -> Result<Option<String>> {
        let session = route.source.text("id");
        let query = "SELECT work_thread_id FROM chat_team_members WHERE team_id=$1 AND \
                     session_id=$2";
        let params = [turn.text("team_id").into(), session.into()];
        let given = one(self.sql, query, &params)?;
        let given = given.and_then(|row| row.text("work_thread_id").map(str::to_owned));
        if given.is_some() {
            return Ok(given);
        }
        if let Some(root) = &route.root {
            return Ok(Some(id_of(root)));
        }
        let last = one(
            self.sql,
            "SELECT h.id FROM chat_threads h JOIN chat_messages m ON m.thread_id=h.id WHERE \
             h.channel_id=$1 AND h.archived_notice=0 AND h.state='open' AND (m.author_id=$2 OR \
             EXISTS(SELECT 1 FROM chat_deliveries d WHERE d.message_id=m.id AND \
             d.recipient_id=$2)) ORDER BY m.seq DESC LIMIT 1",
            &[route.source.text("channel_id").into(), session.into()],
        )?;
        Ok(last.map(|last| id_of(&last)))
    }

    /// The requests that wait for an answer since before `grace`.
    pub(super) fn unanswered(&self, grace: i64) -> Result<Vec<Row>> {
        Ok(self.sql.query(
            "SELECT \
             d.recipient_id,m.id,m.author_id,m.thread_id,t.channel_id,s.label,s.state,s.event_at,\
             s.output_at,s.lease_until,s.closed_at,s.removed_at FROM chat_deliveries d JOIN \
             chat_messages m ON m.id=d.message_id JOIN chat_threads t ON t.id=m.thread_id JOIN \
             chat_sessions s ON s.id=d.recipient_id JOIN chat_channels c ON c.id=t.channel_id WHERE \
             d.response_required=1 AND d.response_message_id IS NULL AND d.cancelled_at IS NULL AND \
             d.response_alerted_at IS NULL AND m.created_at<=$1 AND t.state='open' AND c.closed_at \
             IS NULL AND c.deleted_at IS NULL",
            &[iso(self.now.saturating_sub(grace)).into()],
        )?)
    }

    pub(super) fn tell_unanswered(&self, item: &Row) -> Result<()> {
        if super::presence::presence(item, self.now).state == "busy" {
            return Ok(());
        }
        let of = |name| item.text(name).unwrap_or_default();
        let request = Request {
            message: of("id"),
            from: of("recipient_id"),
            to: of("author_id"),
            thread: of("thread_id"),
        };
        if !self.still_unanswered(request)? || self.has_pending_notice(request.from, request.to)? {
            return Ok(());
        }
        let (label, thread, message) = (of("label"), request.thread, request.message);
        self.leave(Notice {
            session: request.from,
            turn: format!("{RESPONSE}{message}"),
            cause: "response_due",
            channel: item.text("channel_id"),
            team: None,
            to: request.to,
            thread: Some(thread.to_owned()),
            text: format!(
                "{label} has not answered your request. Check thread {thread}, message {message}, \
                 and delivery state before deciding. Keep follow-up in that thread; never \
                 duplicate the task or restart the agent. A read or ack is not a reply."
            ),
        })?;
        self.sql.query(
            "UPDATE chat_deliveries SET response_alerted_at=$3 WHERE message_id=$1 AND \
             recipient_id=$2",
            &[message.into(), request.from.into(), iso(self.now).into()],
        )?;
        Ok(())
    }

    /// The mentions that the hub had to deliver by itself and could not. A session of a program
    /// that asks for its own is not here.
    pub(super) fn undelivered(&self, grace: i64) -> Result<Vec<Row>> {
        Ok(self.sql.query(
            "SELECT d.recipient_id,d.attempts,m.id,m.author_id,m.thread_id,t.channel_id,s.label,\
             s.state FROM chat_deliveries d JOIN chat_messages m ON m.id=d.message_id JOIN \
             chat_threads t ON t.id=m.thread_id JOIN chat_sessions s ON s.id=d.recipient_id JOIN \
             chat_channels c ON c.id=t.channel_id WHERE d.read_at IS NULL AND d.notified_at IS NULL \
             AND d.cancelled_at IS NULL AND s.capability IN ('codex_queue','hub_fleet') AND \
             s.closed_at IS NULL AND s.removed_at IS NULL AND m.created_at<=$1 AND m.created_at>$2 \
             AND d.response_alerted_at IS NULL AND t.state='open' AND c.closed_at IS NULL AND \
             c.deleted_at IS NULL",
            &[
                iso(self.now.saturating_sub(grace)).into(),
                iso(self.now.saturating_sub(DAY_MS)).into(),
            ],
        )?)
    }

    pub(super) fn tell_undelivered(&self, item: &Row, grace: i64) -> Result<()> {
        let of = |name| item.text(name).unwrap_or_default();
        let request = Request {
            message: of("id"),
            from: of("recipient_id"),
            to: of("author_id"),
            thread: of("thread_id"),
        };
        if !self.still_undelivered(request)? || self.has_pending_notice(request.from, request.to)? {
            return Ok(());
        }
        let (label, state, message) = (of("label"), of("state"), request.message);
        let attempts = format_number(item.number("attempts").unwrap_or_default());
        let minutes = grace.saturating_add(30_000) / 60_000;
        self.leave(Notice {
            session: request.from,
            turn: format!("{STALLED}{message}"),
            cause: "delivery_stalled",
            channel: item.text("channel_id"),
            team: None,
            to: request.to,
            thread: Some(request.thread.to_owned()),
            text: format!(
                "Message {message} to {label} has not been delivered for over {minutes} minutes \
                 (recipient state: {state}, wake attempts: {attempts}). A busy Kiro or Claude \
                 worker cannot take input mid-turn, so this can be a long turn; an idle or unowned \
                 recipient is a transport failure. Check the recipient state through the Hub \
                 before deciding. If it is an idle Hub worker you coordinate, nudge it with \
                 team_control send; otherwise tell the person. Never duplicate the message, \
                 restart the agent or read its terminal. Private notice, not a thread."
            ),
        })
    }

    fn still_unanswered(&self, request: Request<'_>) -> Result<bool> {
        let pending = "d.response_required=1 AND d.response_message_id IS NULL";
        self.in_scope(request, pending, false)
    }

    fn still_undelivered(&self, request: Request<'_>) -> Result<bool> {
        let query = "SELECT 1 FROM chat_sessions WHERE id=$1 AND closed_at IS NULL AND removed_at \
                     IS NULL";
        if !self.has(query, &[request.from.into()])? {
            return Ok(false);
        }
        self.in_scope(request, "d.read_at IS NULL AND d.notified_at IS NULL", true)
    }

    /// Whether both still have to do with the thread of the request. `strict` also asks that who
    /// owes it is still of the team.
    fn in_scope(&self, request: Request<'_>, pending: &str, strict: bool) -> Result<bool> {
        let (from, to) = (request.from, request.to);
        let query = format!(
            "SELECT m.author_id FROM chat_deliveries d JOIN chat_messages m ON m.id=d.message_id \
             WHERE m.id=$1 AND d.recipient_id=$2 AND {pending} AND d.cancelled_at IS NULL"
        );
        let asked = one(self.sql, &query, &[request.message.into(), from.into()])?;
        if asked.is_none_or(|asked| asked.text("author_id") != Some(to)) {
            return Ok(false);
        }
        let query = "SELECT t.* FROM chat_threads t JOIN chat_channels c ON c.id=t.channel_id \
                     WHERE t.id=$1 AND t.state='open' AND c.closed_at IS NULL AND c.deleted_at IS \
                     NULL";
        let thread = one(self.sql, query, &[request.thread.into()])?;
        let query = "SELECT * FROM chat_sessions WHERE id=$1 AND closed_at IS NULL AND removed_at \
                     IS NULL";
        let author = one(self.sql, query, &[to.into()])?;
        let (Some(thread), Some(author)) = (thread, author) else {
            return Ok(false);
        };
        if self.team_root(&thread)? {
            let Some(team) = self.team_of_thread(&author, &thread)? else {
                return Ok(false);
            };
            // Who is offline still owes the answer. Being put out cancels the delivery elsewhere.
            return Ok(!strict || self.belongs(&team, from)?);
        }
        let channel = text(&thread, "channel_id");
        let kind = self.channel(&channel)?;
        if kind.as_ref().is_some_and(between_hubs) {
            let there =
                |who: &str| -> Result<Option<Membership>> { membership(self.sql, who, &channel) };
            return Ok(there(to)?.is_some() && there(from)?.is_some());
        }
        let query = "SELECT 1 FROM chat_sessions WHERE id=$1 AND channel_id=$2 AND removed_at IS \
                     NULL";
        let same = author.text("channel_id") == Some(&channel);
        Ok(same && self.has(query, &[from.into(), channel.as_str().into()])?)
    }

    fn belongs(&self, team: &Row, session: &str) -> Result<bool> {
        self.has(
            "SELECT 1 FROM chat_sessions s WHERE s.id=$1 AND s.removed_at IS NULL AND ((s.id=$2 \
             AND s.channel_id=$3) OR EXISTS(SELECT 1 FROM chat_team_members m WHERE m.team_id=$4 \
             AND m.session_id=s.id AND m.channel_id=s.channel_id AND m.state='joined'))",
            &[
                session.into(),
                team.text("created_by").into(),
                team.text("master_channel_id").into(),
                team.text("id").into(),
            ],
        )
    }

    /// The members whose process the hub should have.
    pub(super) fn managed_members(&self) -> Result<Vec<Row>> {
        let query = format!(
            "SELECT s.id AS session_id,m.id AS \
             member_id,m.team_id,m.work_thread_id,s.channel_id,s.label,m.runtime,EXISTS(SELECT 1 \
             FROM process_incidents i WHERE i.subject_kind='fleet_member' AND i.subject_id=m.id AND \
             i.generation=m.runtime->>'generation' AND i.cause='hub_restart') AS hub_restart FROM \
             chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id JOIN chat_sessions s ON \
             s.id=m.session_id JOIN chat_channels master ON master.id=p.master_channel_id JOIN \
             chat_sessions leader ON leader.id=p.created_by WHERE m.state='joined' AND m.session_id \
             IS NOT NULL AND m.channel_id=s.channel_id AND s.closed_at IS NULL AND s.removed_at IS \
             NULL AND s.capability='hub_fleet' AND p.state IN ({ACTIVE_PLANS}) AND master.closed_at \
             IS NULL AND master.leader_id=p.created_by AND leader.channel_id=master.id AND \
             leader.removed_at IS NULL"
        );
        Ok(self.sql.query(&query, &[])?)
    }

    /// Tells the coordinator that the process of a member is gone, with what to do about it.
    pub(super) fn tell_lost(&self, member: &Row, lost: Lost) -> Result<()> {
        let runtime = Data::new(member.json("runtime")?);
        let Some(generation) = runtime.string("generation") else {
            return Ok(());
        };
        let of = |name| member.text(name).unwrap_or_default();
        let session = of("session_id");
        let (channel, team) = (member.text("channel_id"), member.text("team_id"));
        let Some(route) = self.route(session, channel, team)? else {
            return Ok(());
        };
        let turn = format!("liveness:{generation}");
        let query = "SELECT 1 FROM chat_status_notices WHERE session_id=$1 AND turn_id=$2 LIMIT 1";
        if self.has(query, &[session.into(), turn.as_str().into()])? {
            return Ok(());
        }
        let to = id_of(&route.recipient);
        self.sql.query(
            "UPDATE chat_status_notices SET cancelled_at=now(),error='Superado por aviso de \
             liveness' WHERE session_id=$1 AND recipient_id=$2 AND cause<>'liveness' AND \
             handled_at IS NULL AND cancelled_at IS NULL",
            &[session.into(), to.as_str().into()],
        )?;
        self.sql.query(
            "UPDATE chat_status_notices SET cancelled_at=now(),error='Superado por liveness de una \
             generación posterior' WHERE session_id=$1 AND recipient_id=$2 AND cause='liveness' AND \
             turn_id<>$3 AND handled_at IS NULL AND cancelled_at IS NULL",
            &[session.into(), to.as_str().into(), turn.as_str().into()],
        )?;
        let why = match lost {
            Lost::Restart => "the Hub restarted and no longer owns its process",
            Lost::Unowned => "the Hub no longer controls the current process; cause unconfirmed",
            Lost::Exited => "its process exited or failed",
        };
        let state = |key: &str| shown(runtime.get(key), "undefined");
        let text = format!(
            "{} is not reachable: {why} (runtime {}, since {}; {}).{} Mentions to it will not be \
             delivered. This notice replaces pending response_due and delivery_stalled notices for \
             this worker: after relaunching, re-check every request and mention to it that is \
             still pending. A registered wait does not cover a lost process. Never read its \
             terminal, output, logs or transcript. Private notice, not a thread.",
            of("label"),
            state("state"),
            state("updated_at"),
            diagnosis(&runtime),
            remedy(&runtime),
        );
        self.leave(Notice {
            session,
            turn,
            cause: "liveness",
            channel,
            team,
            to: &to,
            thread: member.text("work_thread_id").map(str::to_owned),
            text,
        })
    }

    /// A stop of the hub outlives itself in the notice that it came back. The others need a stop
    /// that goes on and that still waits for who got the notice.
    fn stop_stands(&self, notice: &Row) -> Result<bool> {
        let to = notice.text("recipient_id");
        let query = "SELECT 1 FROM chat_sessions WHERE id=$1 AND removed_at IS NULL";
        if !self.has(query, &[to.into()])? {
            return Ok(false);
        }
        let payload = match notice.json("payload") {
            Ok(Some(payload)) => Some(payload.clone()),
            _ => notice.text("payload").and_then(|text| parse(text).ok()),
        };
        let stop = payload.and_then(|payload| string(payload.get("stop_id")));
        let Some(stop) = stop else {
            return Ok(false);
        };
        if notice.text("cause") == Some("hub_resumed") {
            return Ok(true);
        }
        self.has(
            "SELECT 1 FROM hub_stops h JOIN hub_stop_targets t ON t.stop_id=h.id WHERE h.id=$1 AND \
             h.state NOT IN ('resumed','postponed','cancelled') AND t.session_id=$2 AND \
             t.invalidated_at IS NULL LIMIT 1",
            &[stop.into(), to.into()],
        )
    }

    /// Before a notice is read or wakes anybody: a stored one never gives back a lost part.
    pub(super) fn cancel_stale_notices(&self) -> Result<()> {
        let query = "SELECT * FROM chat_status_notices WHERE handled_at IS NULL AND cancelled_at \
                     IS NULL";
        for notice in &self.sql.query(query, &[])? {
            if let Some(why) = self.stale(notice)? {
                self.sql.query(
                    "UPDATE chat_status_notices SET cancelled_at=now(),error=$2 WHERE id=$1",
                    &[notice.text("id").into(), why.into()],
                )?;
            }
        }
        Ok(())
    }

    fn stale(&self, notice: &Row) -> Result<Option<&'static str>> {
        let cause = notice.text("cause").unwrap_or_default();
        let turn = notice.text("turn_id").unwrap_or_default();
        let request = |prefix: &str| Request {
            message: turn.get(prefix.len()..).unwrap_or_default(),
            from: notice.text("session_id").unwrap_or_default(),
            to: notice.text("recipient_id").unwrap_or_default(),
            thread: notice.text("work_thread_id").unwrap_or_default(),
        };
        let (stands, why) = match cause {
            cause if cause.starts_with("read_") => (
                reading::notice_stands(self.sql, notice)?,
                "Pedido de lectura resuelto o alcance revocado",
            ),
            cause if cause.starts_with("interhub_") => (
                self.escalation_stands(notice)?,
                "Escalada resuelta, reasignada o destinatario fuera del canal",
            ),
            // Owed to who lost the channel, also while it is offline.
            cause if cause.starts_with("leadership_") => (
                exists(
                    self.sql,
                    "SELECT 1 FROM chat_sessions WHERE id=$1 AND removed_at IS NULL",
                    &[notice.text("recipient_id").into()],
                )?,
                "Destinatario expulsado",
            ),
            "stop_requested" | "stop_grace" | "hub_resumed" => (
                self.stop_stands(notice)?,
                "Parada superada, objetivo invalidado o destinatario expulsado",
            ),
            "response_due" => (
                self.still_unanswered(request(RESPONSE))?,
                "Pedido respondido o alcance cerrado",
            ),
            "delivery_stalled" => (
                self.still_undelivered(request(STALLED))?,
                "Entrega resuelta o alcance cerrado",
            ),
            _ => {
                let route = self.route_of(notice)?;
                let ours = route
                    .is_some_and(|route| route.recipient.text("id") == notice.text("recipient_id"));
                let newer = self.has(
                    "SELECT 1 FROM chat_turns WHERE session_id=$1 AND opened_at>(SELECT opened_at \
                     FROM chat_turns WHERE session_id=$1 AND turn_id=$2) LIMIT 1",
                    &[notice.text("session_id").into(), turn.into()],
                )?;
                (ours && !newer, "Aviso superado o alcance revocado")
            }
        };
        Ok((!stands).then_some(why))
    }

    /// The ones among `deliveries` that go to a channel out of sight. They wait there.
    pub(super) fn hidden(&self, session: &str, ids: &[String]) -> Result<Vec<String>> {
        if self.sharing || ids.is_empty() {
            return Ok(Vec::new());
        }
        let found = self.sql.query(
            "SELECT d.message_id AS id FROM chat_deliveries d JOIN chat_messages m ON \
             m.id=d.message_id JOIN chat_threads t ON t.id=m.thread_id JOIN chat_channels c ON \
             c.id=t.channel_id WHERE d.recipient_id=$1 AND d.message_id IN (SELECT value FROM \
             json_each($2)) AND c.kind='inter-hub' UNION ALL SELECT id FROM chat_status_notices \
             WHERE recipient_id=$1 AND id IN (SELECT value FROM json_each($2)) AND channel_id IN \
             (SELECT id FROM chat_channels WHERE kind='inter-hub')",
            &[session.into(), list(ids)],
        )?;
        Ok(crate::sql::texts(&found, "id"))
    }
}

/// `${value ?? missing}`.
fn shown(value: Option<&JsValue>, missing: &str) -> String {
    match value {
        None | Some(JsValue::Null) => missing.to_owned(),
        Some(value) => crate::data::to_text(value),
    }
}

fn diagnosis(runtime: &Data) -> String {
    let none = [
        ("error_code", "none"),
        ("phase", "unknown"),
        ("acp_error_code", "none"),
        ("exit_code", "none"),
        ("exit_signal", "none"),
        ("hub_signal", "none"),
        ("stderr_category", "none"),
        ("recovery_state", "none"),
        ("recovery_instruction_state", "none"),
    ];
    let told = none.map(|(key, missing)| format!("{key}={}", shown(runtime.get(key), missing)));
    told.join(", ")
}

fn remedy(runtime: &Data) -> &'static str {
    let of = |key: &str| runtime.string(key).unwrap_or_default();
    let (error, recovery) = (of("error_code"), of("recovery_state"));
    let instruction = of("recovery_instruction_state");
    let unauthorized =
        error == "fleet_kiro_auth_required" || error == "fleet_kiro_auth_required_load";
    let pending = [
        "auth_required_load",
        "load_failed",
        "recovery_instruction_failed",
    ]
    .contains(&recovery.as_str())
        || ["pending", "in_progress", "rejected", "uncertain"].contains(&instruction.as_str());
    if recovery == "resume_unsupported" {
        " Kiro no anunció loadSession. team_control start sólo reintenta la misma sesión; no se \
         abrirá otra. Usá clear únicamente para reemplazarla de forma explícita."
    } else if unauthorized {
        " Kiro authentication failed: verificá la autenticación de Kiro (CLI login/credentials), \
         then relaunch with team_control start; it retries the same native session without \
         repeating the prompt."
    } else if pending {
        " Kiro no pudo cargar la sesión: verificá la autenticación de Kiro y reintentá \
         team_control start; la sesión se conserva y clear es el único reemplazo explícito."
    } else {
        " Relaunch it with team_control start using the current generation from team_status, then \
         re-check pending requests in its work thread."
    }
}
