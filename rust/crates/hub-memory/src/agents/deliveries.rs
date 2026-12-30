//! What waits for a session that is not looking: its mentions and notices are taken, told to its
//! program, and either marked as told or left for a later attempt.

use hub_js::JsValue;
use hub_store::{Param, Row};

use super::access::iso;
use super::guidance;
use super::quota::wake_text;
use super::room::Room;
use crate::data::Data;
use crate::error::Result;
use crate::sql::texts;

/// Five attempts, further and further apart.
const NEXT: &str = "attempts=attempts+1,next_attempt_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||\
                    min(300,30*(attempts+1))||' seconds')";
const DUE: &str = "read_at IS NULL AND notified_at IS NULL AND attempts<5 AND \
                   next_attempt_at<=now()";
/// `$2`: also what goes between hubs.
const MENTION_SEEN: &str = "($2=1 OR EXISTS(SELECT 1 FROM chat_messages m JOIN chat_threads t ON \
                            t.id=m.thread_id JOIN chat_channels c ON c.id=t.channel_id WHERE \
                            m.id=d.message_id AND c.kind<>'inter-hub'))";
const NOTICE_SEEN: &str = "($2=1 OR n.channel_id IS NULL OR n.channel_id NOT IN (SELECT id FROM \
                           chat_channels WHERE kind='inter-hub'))";
/// Without an answer to the last one for half a minute, up to five times.
const NOT_ONBOARDED: &str = "team_seen=0 AND bootstrap_attempts<5 AND closed_at IS NULL AND \
                             state='idle' AND (bootstrap_sent_at IS NULL OR \
                             bootstrap_sent_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 seconds'))";

const UNCERTAIN: &str = "Entrega incierta; no se reenvía automáticamente. El mensaje sigue en \
                         inbox.";
const UNREACHABLE: &str = "No se pudo notificar a la sesión; comprobá versión, sesión y conexión. \
                           Se reintentará hasta 5 veces.";

/// When a session may be interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Moment {
    Idle,
    /// Codex keeps in its queue what arrives during a turn.
    Queued,
    /// Who owns its process said that it takes input now, whatever the row says.
    Ready,
}

/// What was taken to be told, all at once.
#[derive(Debug, Default)]
pub(super) struct Taken {
    mentions: Vec<String>,
    notices: Vec<String>,
    usage: Vec<Row>,
}

impl Taken {
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    pub fn count(&self) -> usize {
        self.mentions.len() + self.notices.len() + self.usage.len()
    }

    fn messages(&self) -> Vec<String> {
        [self.mentions.as_slice(), &self.notices].concat()
    }

    fn usage(&self) -> Vec<String> {
        texts(&self.usage, "id")
    }

    pub fn ids(&self) -> Vec<String> {
        [self.messages(), self.usage()].concat()
    }

    pub fn text(&self) -> String {
        let messages = self.messages();
        let mut parts = Vec::new();
        if !messages.is_empty() {
            parts.push(guidance::wake(&messages));
        }
        if !self.usage.is_empty() {
            parts.push(wake_text(&self.usage));
        }
        parts.join("\n")
    }
}

impl Room<'_, '_> {
    /// Whether anything is due for the session of `s`.
    fn something_due() -> String {
        format!(
            "(EXISTS(SELECT 1 FROM chat_deliveries d WHERE d.recipient_id=s.id AND d.cancelled_at \
             IS NULL AND {DUE} AND {MENTION_SEEN}) OR EXISTS(SELECT 1 FROM chat_status_notices n \
             WHERE n.recipient_id=s.id AND n.handled_at IS NULL AND n.cancelled_at IS NULL AND \
             {DUE} AND {NOTICE_SEEN}) OR EXISTS(SELECT 1 FROM usage_quota_notices u WHERE \
             u.recipient_id=s.id AND {DUE}))"
        )
    }

    /// The sessions the hub can wake that have something to know. The ones that would hear of a
    /// message nobody received go last: it may still arrive in this round.
    pub(super) fn to_wake(&self) -> Result<Vec<Row>> {
        let due = Self::something_due().replace("$2", "$1");
        let query = format!(
            "SELECT s.* FROM chat_sessions s JOIN chat_channels c ON c.id=s.channel_id WHERE \
             s.nickname IS NOT NULL AND s.closed_at IS NULL AND c.closed_at IS NULL AND \
             (s.capability='hub_fleet' OR (s.capability='codex_queue' AND s.native_id IS NOT NULL \
             AND (s.state='idle' OR (s.state='busy' AND s.cli_kind='codex_cli')))) AND \
             (c.kind<>'virtual' OR c.activated_at IS NOT NULL OR EXISTS(SELECT 1 FROM \
             chat_channels led WHERE led.leader_id=s.id AND led.closed_at IS NULL)) AND {due} ORDER \
             BY EXISTS(SELECT 1 FROM chat_status_notices n WHERE n.recipient_id=s.id AND \
             n.cause='delivery_stalled' AND n.handled_at IS NULL AND n.cancelled_at IS NULL)"
        );
        Ok(self.sql.query(&query, &[self.flags()])?)
    }

    pub(super) fn is_awaited(&self, session: &str) -> Result<bool> {
        let due = Self::something_due();
        let query = format!("SELECT 1 FROM chat_sessions s WHERE s.id=$1 AND {due}");
        self.has(&query, &[session.into(), self.flags()])
    }

    /// Counts an attempt of each thing it takes.
    pub(super) fn take(&self, session: &str, moment: Moment) -> Result<Taken> {
        self.cancel_stale_notices()?;
        let states = match moment {
            Moment::Idle => "s.state='idle'",
            Moment::Queued => "(s.state='idle' OR (s.state='busy' AND s.cli_kind='codex_cli'))",
            Moment::Ready => "1=1",
        };
        let there = format!(
            "EXISTS(SELECT 1 FROM chat_sessions s WHERE s.id=$1 AND s.closed_at IS NULL AND \
             s.removed_at IS NULL AND {states})"
        );
        let params = [session.into(), self.flags()];
        let query = format!(
            "UPDATE chat_deliveries AS d SET {NEXT} WHERE recipient_id=$1 AND cancelled_at IS NULL \
             AND {DUE} AND {there} AND {MENTION_SEEN} RETURNING message_id"
        );
        let mentions = texts(&self.sql.query(&query, &params)?, "message_id");
        let query = format!(
            "UPDATE chat_status_notices AS n SET {NEXT} WHERE recipient_id=$1 AND handled_at IS \
             NULL AND cancelled_at IS NULL AND {DUE} AND {there} AND {NOTICE_SEEN} RETURNING id"
        );
        let notices = texts(&self.sql.query(&query, &params)?, "id");
        Ok(Taken {
            mentions,
            notices,
            usage: self.claim_usage(session)?,
        })
    }

    /// `change` over each mention and notice taken that is still to be told.
    fn of_taken(&self, session: &str, ids: &[String], change: &str, still: &str) -> Result<()> {
        for id in ids {
            let params = [session.into(), id.as_str().into()];
            for (table, column) in [
                ("chat_deliveries", "message_id"),
                ("chat_status_notices", "id"),
            ] {
                let query = format!(
                    "UPDATE {table} SET {change} WHERE recipient_id=$1 AND {column}=$2 AND \
                     cancelled_at IS NULL{still}"
                );
                self.sql.query(&query, &params)?;
            }
        }
        Ok(())
    }

    /// Sharing was turned off after it was taken: what is out of sight now waits, without losing
    /// the attempt.
    pub(super) fn leave_hidden(&self, session: &str, taken: &mut Taken) -> Result<()> {
        let hidden = self.hidden(session, &taken.messages())?;
        let change = "attempts=MAX(attempts-1,0),next_attempt_at=now(),error=NULL";
        let still = " AND notified_at IS NULL AND read_at IS NULL";
        self.of_taken(session, &hidden, change, still)?;
        for ids in [&mut taken.mentions, &mut taken.notices] {
            ids.retain(|id| !hidden.contains(id));
        }
        Ok(())
    }

    pub(super) fn told(&self, session: &str, taken: &Taken) -> Result<()> {
        self.told_usage(session, &taken.usage())?;
        let change = "notified_at=COALESCE(notified_at,now()),error=NULL";
        self.of_taken(session, &taken.messages(), change, "")?;
        let query = "UPDATE chat_sessions SET wake_error=NULL WHERE id=$1";
        self.sql.query(query, &[session.into()])?;
        Ok(())
    }

    /// It could not take input just now, which is no failure: the attempt does not count.
    pub(super) fn give_back(&self, session: &str, taken: &Taken) -> Result<()> {
        let change = "attempts=MAX(attempts-1,0)";
        let still = " AND notified_at IS NULL AND read_at IS NULL";
        self.of_taken(session, &taken.messages(), change, still)?;
        for id in taken.usage() {
            let query = format!(
                "UPDATE usage_quota_notices SET {change} WHERE id=$1 AND recipient_id=$2{still}"
            );
            self.sql.query(&query, &[id.into(), session.into()])?;
        }
        Ok(())
    }

    /// What may have arrived is never sent again.
    pub(super) fn not_told(&self, session: &str, taken: &Taken, uncertain: bool) -> Result<()> {
        let (why, error, last) = match uncertain {
            true => (UNCERTAIN, UNCERTAIN, ",attempts=5"),
            false => (UNREACHABLE, "No se pudo notificar a la CLI", ""),
        };
        let query = "UPDATE chat_sessions SET wake_error=$2 WHERE id=$1";
        self.sql.query(query, &[session.into(), why.into()])?;
        if uncertain {
            for id in taken.usage() {
                let query = "UPDATE usage_quota_notices SET attempts=5 WHERE id=$1 AND \
                             recipient_id=$2";
                self.sql.query(query, &[id.into(), session.into()])?;
            }
        }
        let change = format!("error='{error}'{last}");
        self.of_taken(session, &taken.messages(), &change, "")
    }

    /// The sessions of a channel with a leader that nobody told so yet, unless a message is going
    /// to wake them.
    pub(super) fn newcomers(&self) -> Result<Vec<Row>> {
        let query = format!(
            "SELECT s.* FROM (SELECT * FROM chat_sessions WHERE {NOT_ONBOARDED}) s JOIN \
             chat_channels c ON c.id=s.channel_id WHERE c.leader_id IS NOT NULL AND c.closed_at IS \
             NULL AND (c.kind<>'virtual' OR c.activated_at IS NOT NULL) AND s.capability IN \
             ('codex_queue','hub_fleet') AND s.native_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM \
             chat_deliveries d WHERE d.recipient_id=s.id AND d.read_at IS NULL AND d.cancelled_at \
             IS NULL) AND NOT EXISTS(SELECT 1 FROM chat_status_notices n WHERE n.recipient_id=s.id \
             AND n.read_at IS NULL AND n.cancelled_at IS NULL)"
        );
        Ok(self.sql.query(&query, &[])?)
    }

    pub(super) fn is_newcomer(&self, session: &str) -> Result<bool> {
        let query = format!("SELECT 1 FROM chat_sessions WHERE id=$1 AND {NOT_ONBOARDED}");
        self.has(&query, &[session.into()])
    }

    /// `false` when another one is telling it.
    pub(super) fn onboard(&self, session: &str) -> Result<bool> {
        let query = format!(
            "UPDATE chat_sessions SET \
             bootstrap_sent_at=now(),bootstrap_attempts=bootstrap_attempts+1 WHERE id=$1 AND \
             {NOT_ONBOARDED} RETURNING id"
        );
        self.has(&query, &[session.into()])
    }

    pub(super) fn not_onboarded(&self, session: &str) -> Result<()> {
        let query = "UPDATE chat_sessions SET wake_error='No se pudo iniciar el registro \
                     automático' WHERE id=$1";
        self.sql.query(query, &[session.into()])?;
        Ok(())
    }

    /// The process of the session is alive.
    pub(super) fn is_alive(&self, session: &str) -> Result<()> {
        let query = "UPDATE chat_sessions SET lease_until=$2 WHERE id=$1 AND closed_at IS NULL";
        self.sql
            .query(query, &[session.into(), self.lease().into()])?;
        Ok(())
    }

    /// The process of the session ended, or another one has its number.
    pub(super) fn is_gone(&self, session: &str) -> Result<()> {
        self.abandon_turn(session, &iso(self.now))?;
        let query = "UPDATE chat_sessions SET state='offline',closed_at=now(),lease_until=NULL \
                     WHERE id=$1 AND closed_at IS NULL";
        self.sql.query(query, &[session.into()])?;
        Ok(())
    }

    /// The worker wrote something during its turn. Only that turn is prolonged: what arrives late
    /// of a previous one finds nothing.
    pub(super) fn wrote(&self, session: &str, at: &str, turn: &str) -> Result<bool> {
        let written = self.has(
            "UPDATE chat_sessions SET output_at=$2 WHERE id=$1 AND capability='hub_fleet' AND \
             state='busy' AND closed_at IS NULL AND removed_at IS NULL AND (output_at IS NULL OR \
             output_at<$2) AND EXISTS(SELECT 1 FROM chat_turns t WHERE t.session_id=$1 AND \
             t.turn_id=$3 AND t.terminal_at IS NULL) RETURNING id",
            &[session.into(), at.into(), turn.into()],
        )?;
        if written {
            self.active(session)?;
        }
        Ok(written)
    }

    /// The rows of `table` after the last one that was seen.
    pub(super) fn since(
        &self,
        (table, date): (&str, &str),
        seen: &(String, String),
    ) -> Result<Vec<Row>> {
        let query = format!(
            "SELECT * FROM {table} WHERE {date}>$1 OR ({date}=$1 AND id>$2) ORDER BY {date},id \
             LIMIT 200"
        );
        let params: [Param; 2] = [seen.0.as_str().into(), seen.1.as_str().into()];
        Ok(self.sql.query(&query, &params)?)
    }
}

/// `{ messages, context }` for the hook that was waiting.
pub(super) fn wakes(ids: Vec<String>, onboards: bool, context: &str) -> JsValue {
    let mut told = Data::default();
    told.set("messages", ids);
    if onboards {
        told.set("bootstrap", true);
    }
    told.set("context", context);
    told.into_value()
}
