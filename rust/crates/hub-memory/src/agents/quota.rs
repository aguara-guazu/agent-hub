//! The notices to who coordinates about the quota of its agents and the session of their
//! programs. They are of the hub: nobody wrote them, and they order nothing.

use hub_contracts::memory::trimmed;
use hub_js::{JsValue, sort_compare};
use hub_store::{Param, Row};

use super::room::Room;
use crate::data::{Data, js, new_id, object};
use crate::error::Result;
use crate::presence::ACTIVE_PLANS;
use crate::sql::{jsons, one, text};

const LOW: [&str; 3] = ["low", "exhausted", "cooldown"];
const CHANGED: &str = "Agent Hub: team quota availability changed. Read memory_usage_status with \
                       your session_key for state and notices. Save progress before reassigning; \
                       notices do not authorize account, model or spend changes. No polling.";
const SESSION: &str = "Agent Hub: Claude Code session notice for your team. Read memory_chat_inbox \
                       with your session_key (usage_notices). No polling.";

/// A change of the quota of an account.
#[derive(Clone, Debug)]
pub struct QuotaChange {
    pub key: String,
    pub cli: String,
    pub state: String,
    pub previous: String,
    /// The agents that spend it, with their profile.
    pub bindings: Vec<String>,
    /// The ones it is for, when it is not for all.
    pub models: Vec<String>,
    /// As it is told.
    pub told: JsValue,
}

/// What the hub did with the members of a team, or what they wait for.
#[derive(Clone, Debug)]
pub struct TeamNotice {
    pub key: String,
    pub team: String,
    pub observed_at: String,
}

struct Target {
    recipient: String,
    channel: String,
    /// It leads a channel where the quota is spent, apart from its teams.
    direct: bool,
    teams: Vec<String>,
}

fn texts(items: &[String]) -> JsValue {
    JsValue::Array(items.iter().map(|item| js(item.as_str())).collect())
}

fn routing(direct: bool, teams: &[String]) -> JsValue {
    object([("direct_channel", js(direct)), ("team_ids", texts(teams))])
}

/// `binding` without the profile of its program.
fn client_of(binding: &str) -> &str {
    let hex = |text: &str| {
        text.len() == 64
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    match binding.rsplit_once(":profile:") {
        Some((client, profile)) if hex(profile) => client,
        _ => binding,
    }
}

/// Whether the notice is still for who it was left for.
fn valid() -> String {
    format!(
        "EXISTS(SELECT 1 FROM chat_sessions s JOIN chat_channels c ON c.id=s.channel_id WHERE \
         s.id=usage_quota_notices.recipient_id AND s.closed_at IS NULL AND s.removed_at IS NULL \
         AND c.id=usage_quota_notices.channel_id AND c.closed_at IS NULL AND c.leader_id=s.id) AND \
         (json_extract(payload,'$.routing.direct_channel')=1 OR EXISTS(SELECT 1 FROM \
         chat_team_plans t JOIN json_each(usage_quota_notices.payload,'$.routing.team_ids') \
         association ON association.value=t.id WHERE \
         t.created_by=usage_quota_notices.recipient_id AND \
         t.master_channel_id=usage_quota_notices.channel_id AND t.state IN ({ACTIVE_PLANS})) OR \
         (json_type(payload,'$.routing') IS NULL AND (team_id IS NULL OR EXISTS(SELECT 1 FROM \
         chat_team_plans t WHERE t.id=usage_quota_notices.team_id AND \
         t.created_by=usage_quota_notices.recipient_id AND t.state IN ({ACTIVE_PLANS})))))"
    )
}

/// What wakes who has these notices.
pub fn wake_text(notices: &[Row]) -> String {
    let kind = |notice: &Row| {
        let payload = Data::new(notice.json("payload").ok().flatten());
        payload.string("kind").as_deref() == Some("claude_session")
    };
    let sessions = notices.iter().filter(|notice| kind(notice)).count();
    let mut parts = Vec::new();
    if sessions < notices.len() {
        parts.push(CHANGED);
    }
    if sessions > 0 {
        parts.push(SESSION);
    }
    parts.join("\n")
}

impl Room<'_, '_> {
    /// `false` when that notice was already left.
    fn leave_usage(
        &self,
        key: &str,
        recipient: &str,
        channel: &str,
        team: Option<&str>,
        payload: JsValue,
    ) -> Result<bool> {
        self.has(
            "INSERT INTO usage_quota_notices(id,event_key,recipient_id,channel_id,team_id,payload) \
             VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(event_key,recipient_id) DO NOTHING RETURNING id",
            &[
                new_id().into(),
                key.into(),
                recipient.into(),
                channel.into(),
                team.into(),
                Param::Json(payload),
            ],
        )
    }

    /// Whether anybody has to know it.
    pub fn tell_quota(&self, change: &QuotaChange) -> Result<bool> {
        let low = |state: &str| LOW.contains(&state);
        if !low(&change.state) && !(change.state == "available" && low(&change.previous)) {
            return Ok(false);
        }
        let mut targets: Vec<Target> = Vec::new();
        for binding in &change.bindings {
            self.aim(change, client_of(binding), &mut targets)?;
        }
        for target in &mut targets {
            let first = target.teams.first().cloned();
            let first = first.filter(|_| !target.direct);
            target.teams.sort_by(|a, b| sort_compare(a, b));
            let mut payload = Data::new(Some(&change.told));
            payload.put("routing".into(), routing(target.direct, &target.teams));
            let payload = payload.into_value();
            let (to, channel) = (&target.recipient, &target.channel);
            self.leave_usage(&change.key, to, channel, first.as_deref(), payload)?;
        }
        Ok(!targets.is_empty())
    }

    fn aim(&self, change: &QuotaChange, client: &str, targets: &mut Vec<Target>) -> Result<()> {
        let params: [Param; 2] = [client.into(), change.cli.as_str().into()];
        let at = |targets: &mut Vec<Target>, recipient: String, channel: String| {
            let known = targets.iter().position(|one| one.recipient == recipient);
            known.unwrap_or_else(|| {
                targets.push(Target {
                    recipient,
                    channel,
                    direct: false,
                    teams: Vec::new(),
                });
                targets.len() - 1
            })
        };
        let channels = self.sql.query(
            "SELECT DISTINCT c.id,c.leader_id FROM chat_channels c JOIN chat_sessions source ON \
             source.channel_id=c.id AND source.agent_id=$1 AND source.cli_kind=$2 JOIN \
             chat_sessions leader ON leader.id=c.leader_id WHERE c.closed_at IS NULL AND \
             source.closed_at IS NULL AND source.removed_at IS NULL AND leader.closed_at IS NULL \
             AND leader.removed_at IS NULL",
            &params,
        )?;
        for channel in &channels {
            let place = at(targets, text(channel, "leader_id"), text(channel, "id"));
            if let Some(target) = targets.get_mut(place) {
                target.direct = true;
            }
        }
        let query = format!(
            "SELECT DISTINCT t.id,t.master_channel_id,t.created_by,m.model FROM chat_team_plans t \
             JOIN chat_channels c ON c.id=t.master_channel_id AND c.leader_id=t.created_by AND \
             c.closed_at IS NULL JOIN chat_sessions leader ON leader.id=t.created_by AND \
             leader.closed_at IS NULL AND leader.removed_at IS NULL JOIN chat_team_members m ON \
             m.team_id=t.id AND m.state='joined' JOIN chat_sessions source ON source.id=m.session_id \
             AND source.agent_id=$1 AND source.cli_kind=$2 WHERE t.state IN ({ACTIVE_PLANS}) AND \
             source.closed_at IS NULL AND source.removed_at IS NULL"
        );
        for team in &self.sql.query(&query, &params)? {
            let model = text(team, "model");
            if !change.models.is_empty() && !change.models.contains(&model) {
                continue;
            }
            let leader = text(team, "created_by");
            let place = at(targets, leader, text(team, "master_channel_id"));
            let id = text(team, "id");
            if let Some(target) = targets.get_mut(place)
                && !target.teams.contains(&id)
            {
                target.teams.push(id);
            }
        }
        Ok(())
    }

    fn led_team(&self, team: &str) -> Result<Option<Row>> {
        let query = format!(
            "SELECT t.created_by,t.master_channel_id FROM chat_team_plans t JOIN chat_channels c \
             ON c.id=t.master_channel_id AND c.leader_id=t.created_by AND c.closed_at IS NULL JOIN \
             chat_sessions leader ON leader.id=t.created_by AND leader.closed_at IS NULL AND \
             leader.removed_at IS NULL WHERE t.id=$1 AND t.state IN ({ACTIVE_PLANS})"
        );
        one(self.sql, &query, &[team.into()])
    }

    fn leave_to_team(
        &self,
        notice: &TeamNotice,
        team: &Row,
        payload: [(&'static str, JsValue); 4],
    ) -> Result<bool> {
        let [kind, state, members, message] = payload;
        let mut told = Data::default();
        told.put(kind.0.into(), kind.1);
        told.set("key", notice.key.as_str());
        told.put(state.0.into(), state.1);
        told.set("observed_at", notice.observed_at.as_str());
        told.put(members.0.into(), members.1);
        if message.1 != JsValue::Null {
            told.put(message.0.into(), message.1);
        }
        let teams = [notice.team.clone()];
        told.put("routing".into(), routing(false, &teams));
        self.leave_usage(
            &notice.key,
            team.text("created_by").unwrap_or_default(),
            team.text("master_channel_id").unwrap_or_default(),
            Some(&notice.team),
            told.into_value(),
        )
    }

    /// What the hub did with the members of a team when their quota came back.
    pub fn tell_resumption(&self, notice: &TeamNotice, members: Vec<JsValue>) -> Result<bool> {
        let Some(team) = self.led_team(&notice.team)?.filter(|_| !members.is_empty()) else {
            return Ok(false);
        };
        let payload = [
            ("kind", js("fleet_resumption")),
            ("state", js("restored")),
            ("members", JsValue::Array(members)),
            ("message", JsValue::Null),
        ];
        self.leave_to_team(notice, &team, payload)
    }

    /// The quota came back and who leads is gone, so the members wait. The person sees it in the
    /// team, and the leader if it opens again.
    pub fn tell_leader_gone(&self, notice: &TeamNotice, members: &[String]) -> Result<bool> {
        let query = format!(
            "SELECT t.created_by,t.master_channel_id,t.objective FROM chat_team_plans t JOIN \
             chat_channels c ON c.id=t.master_channel_id AND c.closed_at IS NULL WHERE t.id=$1 AND \
             t.state IN ({ACTIVE_PLANS})"
        );
        let team = one(self.sql, &query, &[notice.team.as_str().into()])?;
        let Some(team) = team.filter(|_| !members.is_empty()) else {
            return Ok(false);
        };
        let objective = text(&team, "objective");
        let words: Vec<&str> = objective
            .split(|letter: char| trimmed(letter.encode_utf8(&mut [0; 4])).is_empty())
            .filter(|word| !word.is_empty())
            .collect();
        let objective = crate::data::head(&words.join(" "), 80).to_string_lossy();
        let message = format!(
            "El líder del equipo «{objective}» está cerrado; reábrelo para que el equipo continúe \
             ({} esperan su reanudación por cuota).",
            members.join(", ")
        );
        let payload = [
            ("kind", js("leader_closed")),
            ("state", js("restored")),
            ("members", texts(members)),
            ("message", js(message.as_str())),
        ];
        if !self.leave_to_team(notice, &team, payload)? {
            return Ok(false);
        }
        let what = object([
            ("message", js(message)),
            ("members", texts(members)),
            ("observed_at", js(notice.observed_at.as_str())),
        ]);
        self.sql.query(
            "INSERT INTO chat_team_events(id,team_id,type,source_channel_id,payload) \
             VALUES($1,$2,'quota_leader_closed',$3,$4)",
            &[
                new_id().into(),
                notice.team.as_str().into(),
                team.text("master_channel_id").into(),
                Param::Json(what),
            ],
        )?;
        Ok(true)
    }

    /// The members that stopped because the session of Claude Code expired, and that it is back.
    /// The hub starts nobody again.
    pub fn tell_session(
        &self,
        notice: &TeamNotice,
        required: bool,
        members: &[String],
    ) -> Result<bool> {
        let Some(team) = self.led_team(&notice.team)? else {
            return Ok(false);
        };
        let names = members.join(", ");
        let (state, message) = match required {
            true => (
                "required",
                format!(
                    "Claude Code session expired. Stopped so far: {names}; team status lists any \
                     later ones with the same cause. The Hub asked the person to sign in; wait for \
                     the restored notice before starting them. If it does not arrive, start one \
                     member to check: a session that is still expired is reported again."
                ),
            ),
            false => (
                "restored",
                format!(
                    "Claude Code session restored. Members stopped by the expiry: {names}. The Hub \
                     restarted none of them: start the ones you still need."
                ),
            ),
        };
        let payload = [
            ("kind", js("claude_session")),
            ("state", js(state)),
            ("members", texts(members)),
            ("message", js(message)),
        ];
        self.leave_to_team(notice, &team, payload)
    }

    /// A program that may not ask for its quota only gets what is of its session.
    fn usage_scope(&self, recipient: &str) -> Result<Option<String>> {
        let Some(session) = self.session(recipient)? else {
            return Ok(None);
        };
        let agent = session.text("agent_id").unwrap_or_default();
        let only = match (self.quotas)(agent) {
            true => "",
            false => " AND json_extract(payload,'$.kind')='claude_session'",
        };
        Ok(Some(format!("{}{only}", valid())))
    }

    pub(super) fn usage_notices(&self, recipient: &str, read: bool) -> Result<JsValue> {
        let Some(scope) = self.usage_scope(recipient)? else {
            return Ok(JsValue::Array(Vec::new()));
        };
        let query = format!(
            "SELECT id,payload,created_at FROM usage_quota_notices WHERE recipient_id=$1 AND \
             read_at IS NULL AND {scope} ORDER BY created_at,id LIMIT 50"
        );
        let found = self.sql.query(&query, &[recipient.into()])?;
        for notice in found.iter().filter(|_| read) {
            let query = "UPDATE usage_quota_notices SET read_at=COALESCE(read_at,now()) WHERE \
                         id=$1 AND recipient_id=$2";
            let params = [notice.text("id").into(), recipient.into()];
            self.sql.query(query, &params)?;
        }
        jsons(&found)
    }

    /// The ones to tell now to a session that does not know of them.
    pub fn claim_usage(&self, recipient: &str) -> Result<Vec<Row>> {
        let Some(scope) = self.usage_scope(recipient)? else {
            return Ok(Vec::new());
        };
        let query = format!(
            "UPDATE usage_quota_notices SET \
             attempts=attempts+1,next_attempt_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||\
             min(300,30*(attempts+1))||' seconds') WHERE recipient_id=$1 AND read_at IS NULL AND \
             notified_at IS NULL AND attempts<5 AND next_attempt_at<=now() AND {scope} RETURNING \
             id,payload,created_at"
        );
        Ok(self.sql.query(&query, &[recipient.into()])?)
    }

    pub fn told_usage(&self, recipient: &str, ids: &[String]) -> Result<()> {
        for id in ids {
            let query = "UPDATE usage_quota_notices SET notified_at=COALESCE(notified_at,now()) \
                         WHERE id=$1 AND recipient_id=$2";
            self.sql
                .query(query, &[id.as_str().into(), recipient.into()])?;
        }
        Ok(())
    }
}
