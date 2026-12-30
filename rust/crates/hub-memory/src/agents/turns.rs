//! The turns of a session, as its own events tell them. They prove when it works, not that it
//! finished anything.

use hub_store::Row;

use super::room::{Room, id_of};
use crate::error::Result;
use crate::sql::text;

const BEGINNINGS: [&str; 3] = ["HubPromptSubmit", "UserPromptSubmit", "BeforeAgent"];
const ENDS: [&str; 5] = [
    "Stop",
    "AfterAgent",
    "SessionEnd",
    "StopFailure",
    "Interrupt",
];
/// What a work can wait for without anybody having to ask about it.
const WAITS: [&str; 5] = ["human", "permission", "schedule", "agent", "tool"];

pub(super) fn begins(event: &str) -> bool {
    BEGINNINGS.contains(&event)
}

pub(super) fn ends(event: &str) -> bool {
    ENDS.contains(&event)
}

pub(super) fn waits(work: &Row) -> bool {
    let reason = work.text("waiting_for").unwrap_or_default();
    work.text("status") == Some("waiting") && WAITS.contains(&reason)
}

impl Room<'_, '_> {
    pub(super) fn turn(&self, session: &str, turn: &str) -> Result<Option<Row>> {
        let query = "SELECT * FROM chat_turns WHERE session_id=$1 AND turn_id=$2";
        crate::sql::one(self.sql, query, &[session.into(), turn.into()])
    }

    fn open_turn(&self, session: &str) -> Result<Option<Row>> {
        let query = "SELECT * FROM chat_turns WHERE session_id=$1 AND terminal_at IS NULL ORDER BY \
                     opened_at DESC LIMIT 1";
        crate::sql::one(self.sql, query, &[session.into()])
    }

    pub(super) fn unfinished_work(&self, session: &str) -> Result<Vec<Row>> {
        let query = "SELECT status,waiting_for,updated_at FROM chat_work_state WHERE session_id=$1 \
                     AND status<>'completed'";
        Ok(self.sql.query(query, &[session.into()])?)
    }

    pub(super) fn record_turn(
        &self,
        session: &str,
        event: &str,
        at: &str,
        turn: Option<&str>,
    ) -> Result<()> {
        if begins(event) {
            return self.begin_turn(session, at, turn);
        }
        if !ends(event) {
            return Ok(());
        }
        let current = match turn {
            Some(turn) => self.turn(session, turn)?,
            None => self.open_turn(session)?,
        };
        let Some(current) = current.filter(|turn| {
            let late = |column: &str| turn.text(column).is_some_and(|then| then > at);
            turn.text("terminal_at").is_none() && !late("opened_at") && !late("last_event_at")
        }) else {
            return Ok(());
        };
        let cause = match event {
            "Stop" | "AfterAgent" => "normal",
            event => event,
        };
        let work = self.unfinished_work(session)?;
        let opened = text(&current, "opened_at");
        let during = |work: &Row| {
            let updated = work.text("updated_at").unwrap_or_default();
            updated >= opened.as_str() && updated <= at
        };
        let waiting = cause == "normal" && work.iter().any(during) && work.iter().all(waits);
        self.sql.query(
            "UPDATE chat_turns SET terminal_at=$3,terminal_cause=$4,last_event_at=$3,\
             waiting_at_close=$5 WHERE session_id=$1 AND turn_id=$2 AND terminal_at IS NULL",
            &[
                session.into(),
                text(&current, "turn_id").into(),
                at.into(),
                cause.into(),
                i32::from(waiting).into(),
            ],
        )?;
        Ok(())
    }

    fn begin_turn(&self, session: &str, at: &str, turn: Option<&str>) -> Result<()> {
        let key = turn.map_or_else(|| format!("fallback:{at}"), str::to_owned);
        // The turn of a native id is one: to begin it again does not open it again.
        if self.turn(session, &key)?.is_some() {
            return Ok(());
        }
        if let Some(open) = self.open_turn(session)? {
            // Several transports tell the same beginning. Without an id, nothing says it is
            // another turn.
            if turn.is_none() && open.text("alerted_at").is_none() {
                return Ok(());
            }
            self.sql.query(
                "UPDATE chat_turns SET terminal_at=$2,terminal_cause='unobserved',alerted_at=$2 \
                 WHERE session_id=$1 AND terminal_at IS NULL",
                &[session.into(), at.into()],
            )?;
        }
        let known = self.session(session)?;
        let channel = known.and_then(|known| known.text("channel_id").map(str::to_owned));
        // Also of a team that let the session go: its turn is not of the leader of the channel.
        let team = crate::sql::one(
            self.sql,
            "SELECT m.team_id FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id \
             WHERE m.session_id=$1 AND m.channel_id=$2 ORDER BY p.created_at DESC,p.id DESC LIMIT 1",
            &[session.into(), channel.clone().into()],
        )?;
        let team = team.and_then(|team| team.text("team_id").map(str::to_owned));
        self.sql.query(
            "INSERT INTO chat_turns(session_id,turn_id,opened_at,last_event_at,channel_id,team_id) \
             VALUES($1,$2,$3,$3,$4,$5)",
            &[
                session.into(),
                key.into(),
                at.into(),
                channel.into(),
                team.into(),
            ],
        )?;
        Ok(())
    }

    /// Once the coordinator got a message of the turn, nobody has to tell it that the turn ended.
    /// `turn` is the one that was open when the message arrived.
    pub(super) fn report_turn(
        &self,
        session: &str,
        message: &Row,
        turn: Option<&str>,
        replay: bool,
    ) -> Result<()> {
        let turn = match turn {
            Some(turn) => self.turn(session, turn)?,
            None => None,
        };
        let Some(turn) =
            turn.filter(|turn| !replay || message.text("created_at") >= turn.text("opened_at"))
        else {
            return Ok(());
        };
        let Some(route) = self.route_of(&turn)? else {
            return Ok(());
        };
        let (to, id) = (id_of(&route.recipient), text(&turn, "turn_id"));
        let query = "SELECT 1 FROM chat_deliveries WHERE message_id=$1 AND recipient_id=$2 AND \
                     cancelled_at IS NULL";
        if !self.has(query, &[message.text("id").into(), to.as_str().into()])? {
            return Ok(());
        }
        let query = "UPDATE chat_turns SET chat_sent_at=now(),report_recipient_id=$3 WHERE \
                     session_id=$1 AND turn_id=$2";
        let params = [session.into(), id.into(), to.as_str().into()];
        self.sql.query(query, &params)?;
        self.sql.query(
            "UPDATE chat_status_notices SET cancelled_at=now(),error='El agente ya reportó al \
             coordinador' WHERE session_id=$1 AND recipient_id=$2 AND channel_id=$3 AND \
             (team_id=$4 OR (team_id IS NULL AND $4 IS NULL)) AND turn_id IN (SELECT turn_id FROM \
             chat_turns WHERE session_id=$1 AND opened_at<=$5) AND handled_at IS NULL AND \
             cancelled_at IS NULL",
            &[
                session.into(),
                to.into(),
                turn.text("channel_id").into(),
                turn.text("team_id").into(),
                turn.text("opened_at").into(),
            ],
        )?;
        Ok(())
    }

    /// The process of the session is gone.
    pub fn abandon_turn(&self, session: &str, at: &str) -> Result<()> {
        self.sql.query(
            "UPDATE chat_turns SET terminal_at=$2,terminal_cause='pid_exit',last_event_at=$2,\
             waiting_at_close=0 WHERE session_id=$1 AND turn_id=(SELECT turn_id FROM chat_turns \
             WHERE session_id=$1 AND terminal_at IS NULL AND opened_at<=$2 ORDER BY opened_at DESC \
             LIMIT 1) AND terminal_at IS NULL",
            &[session.into(), at.into()],
        )?;
        Ok(())
    }
}
