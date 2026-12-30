//! The sessions of the agents: how one is registered, what its program tells of it and the name it
//! chooses.

use hub_contracts::core::sha256;
use hub_contracts::error::{check, parse};
use hub_contracts::memory::trimmed;
use hub_contracts::schema::{Schema, object as fields, string};
use hub_js::{JsValue, lower, parse_date, stringify};
use hub_store::{Param, Row};
use serde_json::{Value, json};
use std::sync::LazyLock;

use super::access::{Decision, Kind, channel_project, last_liveness};
use super::folders::Place;
use super::guidance;
use super::keyed;
use super::presence::{column, told};
use super::reading::{self, GRACE_MS};
use super::room::{Asker, RESIDENT, Room, date, id_of, named, open, refused};
use super::turns::{begins, ends};
use crate::data::{Data, js, new_id, object};
use crate::error::Result;
use crate::presence::ACTIVE_PLANS;
use crate::sql::{json, one, savepoint, text};

pub static JOIN: LazyLock<Schema> =
    LazyLock::new(|| keyed(vec![("path", string().max(4000).optional())]));
pub static NICKNAME: LazyLock<Schema> =
    LazyLock::new(|| keyed(vec![("nickname", string().max(200))]));
static CHOSEN: LazyLock<Schema> = LazyLock::new(|| {
    fn visible(value: &Value) -> Result<bool, &'static str> {
        static HIDDEN: LazyLock<Option<regress::Regex>> =
            LazyLock::new(|| regress::Regex::with_flags(r"[\p{Cc}\p{Cf}]", "u").ok());
        let hidden = HIDDEN.as_ref().ok_or("")?;
        Ok(hidden.find(value.as_str().unwrap_or_default()).is_none())
    }
    fn human(value: &Value) -> Result<bool, &'static str> {
        Ok(!technical(value.as_str().unwrap_or_default()))
    }
    let nickname = string()
        .min(2)
        .max(40)
        .refine_with(
            visible,
            "El nick no puede contener caracteres invisibles ni de control",
        )
        .refine_with(human, "El nick no puede ser un identificador técnico");
    fields(vec![("nickname", nickname)])
});

/// An id of a session, or something that looks like one.
fn technical(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let hex = |text: &str| text.bytes().all(|byte| byte.is_ascii_hexdigit());
    let uuid = name.split_once('-').is_some_and(|(first, rest)| {
        first.len() == 8 && hex(first) && rest.len() == 27 && hex(&rest.replace('-', ""))
    });
    name.starts_with("native:") || (name.len() >= 32 && hex(&name)) || uuid
}

/// What a program tells through its hook.
#[derive(Clone, Debug, Default)]
pub struct Event {
    pub key: String,
    pub native: String,
    pub name: String,
    pub at: String,
    pub turn: Option<String>,
    pub process: Option<f64>,
    pub process_started: Option<String>,
    pub transport: Option<String>,
    pub model: Option<String>,
    pub source: Option<String>,
}

/// A session with what it gets when it registers.
pub struct Enrolled {
    pub session: Row,
    pub told: Data,
}

impl Enrolled {
    /// Before it has a name, a session learns nothing of the channel, the others or the work.
    pub fn answer(self) -> JsValue {
        if named(&self.session) {
            return self.told.into_value();
        }
        let session = object([
            ("id", column(&self.session, "id")),
            ("needs_nickname", js(true)),
        ]);
        let mut answer = Data::default();
        answer.put("session".into(), session);
        if let Some(key) = self.told.get("session_key") {
            answer.put("session_key".into(), key.clone());
        }
        answer.set("registration_required", true);
        answer.set("next_action", "memory_chat_set_nick");
        answer.into_value()
    }
}

/// A session as the others see it, with its part in the channel.
fn with_role(session: &Row, leader: Option<&str>, now: i64) -> JsValue {
    let mut shown = Data::new(Some(&told(session, now)));
    let leads = leader.is_some() && leader == session.text("id");
    shown.set("role", if leads { "leader" } else { "member" });
    shown.into_value()
}

impl Room<'_, '_> {
    /// Whether the key is of a session that is already here.
    pub(super) fn known_key(&self, key: &str) -> Result<Option<Row>> {
        let query = "SELECT * FROM chat_sessions WHERE key_hash=$1";
        one(self.sql, query, &[sha256(key.as_bytes()).into()])
    }

    pub(super) fn joinable(&self, channel: &str) -> Result<Row> {
        let gone = "Este canal fue eliminado. Su sesión no puede reincorporarse.";
        let channel = self.channel(channel)?.ok_or_else(|| refused(409, gone))?;
        check(channel.text("deleted_at").is_none(), gone, 409)?;
        let message = "Este canal está cerrado y no admite nuevas adhesiones.";
        check(open(&channel), message, 409)?;
        Ok(channel)
    }

    /// Who coordinates the channel and, for who joined a plan, who coordinates that.
    pub fn team(&self, channel: &str, guided: bool, session: Option<&str>) -> Result<JsValue> {
        let query = "SELECT c.leader_id,c.displaced_leader_id,s.nickname,s.label,s.closed_at,\
                     s.lease_until,s.last_seen_at,s.created_at FROM chat_channels c LEFT JOIN \
                     chat_sessions s ON s.id=c.leader_id WHERE c.id=$1";
        let missing = || refused(404, "Canal inexistente");
        let row = one(self.sql, query, &[channel.into()])?.ok_or_else(missing)?;
        let linked = match session {
            None => None,
            Some(session) => {
                let query = format!(
                    "SELECT t.id AS team_id,t.created_by AS master_leader_id,t.root_thread_id,\
                     t.master_channel_id,m.work_thread_id FROM chat_team_members m JOIN \
                     chat_team_plans t ON t.id=m.team_id JOIN chat_channels master ON \
                     master.id=t.master_channel_id JOIN chat_sessions leader ON \
                     leader.id=t.created_by WHERE m.session_id=$1 AND m.channel_id=$2 AND \
                     m.state='joined' AND t.state IN ({ACTIVE_PLANS}) AND master.closed_at IS NULL \
                     AND master.leader_id=t.created_by AND leader.closed_at IS NULL AND \
                     leader.removed_at IS NULL"
                );
                one(self.sql, &query, &[session.into(), channel.into()])?
            }
        };
        let linked = linked.as_ref().map_or(Ok(JsValue::Null), json)?;
        let leader = column(&row, "leader_id");
        let led = row.text("leader_id").is_some_and(|id| !id.is_empty());
        let live = date(&row, "lease_until").is_some_and(|until| until > self.now);
        let version = JsValue::Array(vec![
            js(guidance::VERSION.as_str()),
            leader.clone(),
            linked.clone(),
        ]);
        let version = sha256(stringify(&version).as_bytes());
        let mut answer = Data::new(Some(&object([
            ("scope", js("channel")),
            ("channel_id", js(channel)),
            ("leader_id", leader),
            (
                "leader_nickname",
                match column(&row, "nickname") {
                    JsValue::Null => column(&row, "label"),
                    nickname => nickname,
                },
            ),
            ("leader_offline", js(led && (!open(&row) || !live))),
            (
                "leader_last_liveness_at",
                match led {
                    true => js(last_liveness(&row, self.now).at),
                    false => JsValue::Null,
                },
            ),
            ("displaced_leader_id", column(&row, "displaced_leader_id")),
            ("linked_team", linked),
            (
                "guidance_version",
                js(version.get(..16).unwrap_or_default()),
            ),
        ])));
        if guided {
            answer.set("guidance", guidance::GUIDANCE.as_str());
        }
        Ok(answer.into_value())
    }

    /// With a name, a session becomes part of its channel, and leads it when nobody does.
    pub fn activate(&self, session: &str) -> Result<()> {
        let query = "SELECT 1 FROM chat_sessions WHERE id=$1 AND nickname IS NOT NULL AND \
                     trim(nickname)<>''";
        if !self.has(query, &[session.into()])? {
            return Ok(());
        }
        // A leader that was displaced only comes back by asking for it.
        let led = self.sql.query(
            "UPDATE chat_channels SET leader_id=$1 WHERE leader_id IS NULL AND closed_at IS NULL \
             AND displaced_leader_id IS NOT $1 AND (kind<>'virtual' OR activated_at IS NOT NULL) \
             AND id=(SELECT channel_id FROM chat_sessions WHERE id=$1 AND closed_at IS NULL) \
             RETURNING id",
            &[session.into()],
        )?;
        for channel in &led {
            let id = id_of(channel);
            let project = channel_project(self.sql, &id)?;
            let reason = "Asignado automáticamente al primer participante activo de un canal sin \
                          líder";
            Decision {
                channel: Some(&id),
                project: project.as_deref(),
                target: Some(session),
                evidence: object([("mode", js("auto"))]),
                ..Decision::new(Kind::Assigned, reason)
            }
            .record(self.sql)?;
        }
        self.sql.query(
            "UPDATE chat_sessions SET team_seen=1 WHERE id=$1 AND EXISTS(SELECT 1 FROM \
             chat_channels c WHERE c.id=chat_sessions.channel_id AND c.closed_at IS NULL AND \
             (c.kind<>'virtual' OR c.activated_at IS NOT NULL))",
            &[session.into()],
        )?;
        Ok(())
    }

    pub(super) fn registration(
        &self,
        session: Row,
        channel: &Row,
        key: Option<&str>,
        active: bool,
    ) -> Result<Enrolled> {
        let id = id_of(&session);
        if active {
            self.activate(&id)?;
        }
        let team = self.team(&id_of(channel), true, Some(&id))?;
        let leader = team.get("leader_id").cloned().unwrap_or(JsValue::Null);
        let name = crate::data::string(Some(&leader));
        let mut place = Data::new(Some(&json(channel)?));
        place.put("leader_id".into(), leader);
        let shown = with_role(&session, name.as_deref(), self.now);
        let mut told = Data::default();
        told.put("session".into(), shown);
        told.put("channel".into(), place.into_value());
        told.put("team".into(), team);
        if let Some(key) = key.filter(|key| !key.is_empty()) {
            told.set("session_key", key);
        }
        Ok(Enrolled { session, told })
    }

    /// `place` is where a session that was never seen works; a known one stays in its channel.
    pub(super) fn register(
        &self,
        asker: Asker<'_>,
        key: &str,
        native: Option<&str>,
        place: Option<&Place>,
        active: bool,
    ) -> Result<Enrolled> {
        let agent = asker.agent;
        let message = "La identidad del asistente la registra el Hub.";
        check(agent.agent_id != RESIDENT, message, 403)?;
        self.not_removed(Asker {
            agent,
            key: Some(key),
        })?;
        if let Some(known) = self.known_key(key)? {
            let ours = known.text("agent_id") == Some(&agent.agent_id);
            check(ours, "La identidad pertenece a otro cliente", 403)?;
            self.sql.query(
                "UPDATE chat_sessions SET gateway_session_id=COALESCE(gateway_session_id,$2) WHERE \
                 id=$1",
                &[known.text("id").into(), agent.session_id.as_str().into()],
            )?;
            let channel = self.joinable(&text(&known, "channel_id"))?;
            return self.registration(known, &channel, Some(key), active);
        }
        let missing = "La sesión necesita una carpeta de trabajo";
        let place = place.ok_or_else(|| refused(409, missing))?;
        let hashed = sha256(key.as_bytes());
        // A channel of its own, not in use yet: to share a folder does not bring anyone together.
        let channel = one(
            self.sql,
            "INSERT INTO chat_channels(id,project_id,path,name,scope_key,orca_workspace_id,kind,\
             branch,repository) VALUES($1,$2,$3,$4,$5,$6,'virtual',$7,$8) ON CONFLICT(scope_key) DO \
             UPDATE SET updated_at=now() RETURNING *",
            &[
                new_id().into(),
                place.project.clone().into(),
                place.path.as_str().into(),
                place.name.as_str().into(),
                format!("session:{hashed}").into(),
                place.workspace.clone().into(),
                place.branch.clone().into(),
                place.repository.clone().into(),
            ],
        )?;
        let channel = channel.ok_or_else(|| refused(500, "error interno"))?;
        let id = match native {
            Some(_) => agent.session_id.clone(),
            None => new_id(),
        };
        let free = self.session(&id)?.is_none_or(|prior| {
            prior.text("agent_id") == Some(&agent.agent_id)
                && prior.text("channel_id") == channel.text("id")
        });
        let message = "La conversación nativa ya pertenece a otro canal y no puede migrarse; \
                       conservá la session_key de esa conversación.";
        check(free, message, 409)?;
        let session = one(
            self.sql,
            "INSERT INTO chat_sessions(id,agent_id,native_id,key_hash,label,cli_kind,channel_id,\
             event_at,lease_until,gateway_session_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON \
             CONFLICT(id) DO UPDATE SET channel_id=excluded.channel_id,key_hash=excluded.key_hash \
             RETURNING *",
            &[
                id.into(),
                agent.agent_id.as_str().into(),
                native.into(),
                hashed.into(),
                "Sin nick todavía".into(),
                agent.cli_kind.as_str().into(),
                channel.text("id").into(),
                "1970-01-01T00:00:00.000Z".into(),
                self.lease().into(),
                agent.session_id.as_str().into(),
            ],
        )?;
        let session = session.ok_or_else(|| refused(500, "error interno"))?;
        self.registration(session, &channel, Some(key), active)
    }

    /// `fresh` is the key of an agent that brought none and that its program never named.
    pub(super) fn join(
        &self,
        asker: Asker<'_>,
        fresh: &str,
        place: Option<&Place>,
    ) -> Result<Enrolled> {
        let enrolled = match (asker.key, self.native(asker)?) {
            (Some(key), _) => self.register(asker, key, None, place, true)?,
            (None, Some(native)) => {
                let channel = self.joinable(&text(&native, "channel_id"))?;
                self.registration(native, &channel, None, true)?
            }
            (None, None) => self.register(asker, fresh, None, place, true)?,
        };
        self.active(&id_of(&enrolled.session))?;
        Ok(enrolled)
    }

    /// The session that the program of the agent registered by itself.
    pub(super) fn native(&self, asker: Asker<'_>) -> Result<Option<Row>> {
        let query = "SELECT * FROM chat_sessions WHERE id=$1 AND agent_id=$2";
        let agent = asker.agent;
        let params = [
            agent.session_id.as_str().into(),
            agent.agent_id.as_str().into(),
        ];
        one(self.sql, query, &params)
    }

    pub(super) fn own_key(&self, asker: Asker<'_>, key: &str) -> Result<Option<Row>> {
        let query = "SELECT * FROM chat_sessions WHERE key_hash=$1 AND agent_id=$2";
        let hashed = sha256(key.as_bytes());
        let agent = asker.agent.agent_id.as_str();
        one(self.sql, query, &[hashed.into(), agent.into()])
    }

    /// What a program tells of its session. An event that comes late, or of a turn that already
    /// ended, changes nothing.
    pub fn lifecycle(
        &self,
        asker: Asker<'_>,
        event: &Event,
        place: Option<&Place>,
    ) -> Result<Enrolled> {
        self.not_removed(Asker {
            agent: asker.agent,
            key: Some(&event.key),
        })?;
        let (name, at) = (event.name.as_str(), event.at.as_str());
        let starts = name == "SessionStart";
        let known = self.own_key(asker, &event.key)?;
        if let Some(known) = &known {
            self.joinable(&text(known, "channel_id"))?;
            // Before this event opens it again or renews it: what it was lent ends with a silence.
            let since = self.now.saturating_sub(GRACE_MS);
            let silent = date(known, "lease_until").is_none_or(|until| until <= since);
            if !open(known) || silent {
                reading::sweep(self.sql, self.now)?;
            }
        }
        let registered = match &known {
            Some(known) if !starts => {
                let channel = self.channel(&text(known, "channel_id"))?;
                let mut told = Data::default();
                told.put("session".into(), super::presence::told(known, self.now));
                let channel = channel.as_ref().map_or(Ok(JsValue::Null), json)?;
                told.put("channel".into(), channel);
                told.set("session_key", event.key.as_str());
                (id_of(known), told)
            }
            _ => {
                let native = Some(event.native.as_str());
                let enrolled = self.register(asker, &event.key, native, place, false)?;
                (id_of(&enrolled.session), enrolled.told)
            }
        };
        let (id, mut told) = registered;
        let accepted = name != "PostModelSwitch" && self.accepts(known.as_ref(), &id, event)?;
        if accepted && ["UserPromptSubmit", "BeforeAgent"].contains(&name) {
            self.activate(&id)?;
        }
        let state = match name {
            "SessionStart" | "Stop" | "AfterAgent" => "idle",
            "Interrupt" | "StopFailure" => "blocked",
            "SessionEnd" => "offline",
            _ => "busy",
        };
        let sign = name == "Heartbeat" || name == "Watch";
        if accepted && !sign {
            self.move_to(&id, state, event)?;
            if name != "SessionEnd" {
                self.active(&id)?;
            }
            self.capture(&id, asker, event)?;
            if state == "offline" {
                reading::sweep(self.sql, self.now)?;
            }
        } else if name == "PostModelSwitch" {
            let there = known.as_ref().is_some_and(open);
            if let Some(model) = event
                .model
                .as_deref()
                .filter(|model| there && !model.is_empty())
            {
                self.sql.query(
                    "UPDATE chat_sessions SET model=$2,model_observed_at=$3 WHERE id=$1 AND \
                     native_id=$4 AND (model_observed_at IS NULL OR model_observed_at<=$3)",
                    &[
                        id.as_str().into(),
                        model.into(),
                        at.into(),
                        event.native.as_str().into(),
                    ],
                )?;
            }
        } else if sign {
            self.sql.query(
                "UPDATE chat_sessions SET last_seen_at=now(),lease_until=$2,capability=CASE WHEN \
                 capability='hub_fleet' THEN capability WHEN $3='Watch' AND $4 IS NOT NULL THEN $4 \
                 WHEN $3='Watch' AND cli_kind='claude_code' THEN 'claude_rewake' ELSE capability \
                 END WHERE id=$1 AND closed_at IS NULL",
                &[
                    id.as_str().into(),
                    self.lease().into(),
                    name.into(),
                    event.transport.clone().into(),
                ],
            )?;
        }
        if accepted {
            self.record_turn(&id, name, at, event.turn.as_deref())?;
        }
        if accepted && starts {
            self.try_again(&id)?;
        }
        let session = self.session(&id)?;
        let session = session.ok_or_else(|| refused(500, "error interno"))?;
        let team = self.team(&text(&session, "channel_id"), starts, Some(&id))?;
        let leader = crate::data::string(team.get("leader_id"));
        let shown = with_role(&session, leader.as_deref(), self.now);
        told.put("session".into(), shown);
        told.put("team".into(), team);
        told.put("pending".into(), self.pending(&id)?);
        Ok(Enrolled { session, told })
    }

    fn accepts(&self, known: Option<&Row>, id: &str, event: &Event) -> Result<bool> {
        let name = event.name.as_str();
        if let Some(known) = known {
            let closed = !open(known) && name != "SessionStart";
            let fleet = known.text("capability") == Some("hub_fleet");
            let late = known.text("event_at") > Some(event.at.as_str());
            if closed || fleet || late {
                return Ok(false);
            }
        }
        let Some(turn) = event.turn.as_deref().filter(|turn| !turn.is_empty()) else {
            return Ok(true);
        };
        if begins(name) {
            let query = "SELECT 1 FROM chat_turns WHERE session_id=$1 AND turn_id=$2 AND \
                         terminal_at IS NOT NULL";
            return Ok(!self.has(query, &[id.into(), turn.into()])?);
        }
        if ends(name) {
            let query = "SELECT turn_id FROM chat_turns WHERE session_id=$1 ORDER BY opened_at \
                         DESC LIMIT 1";
            let last = one(self.sql, query, &[id.into()])?;
            return Ok(last.is_some_and(|last| last.text("turn_id") == Some(turn)));
        }
        Ok(true)
    }

    fn move_to(&self, id: &str, state: &str, event: &Event) -> Result<()> {
        self.sql.query(
            "UPDATE chat_sessions SET state=$2,event_at=$3,last_seen_at=now(),lease_until=$4,\
             closed_at=CASE WHEN $2='offline' THEN $3 ELSE NULL \
             END,process_id=COALESCE($5,process_id),process_started=COALESCE($6,process_started),\
             capability=CASE WHEN $7 IS NOT NULL THEN $7 WHEN cli_kind='codex_cli' AND capability \
             NOT IN ('codex_appserver','tui_prompt') THEN 'codex_queue' ELSE capability END WHERE \
             id=$1 AND event_at<=$3",
            &[
                id.into(),
                state.into(),
                event.at.as_str().into(),
                self.lease().into(),
                event.process.map_or(Param::Null, Param::Number),
                event.process_started.clone().into(),
                event.transport.clone().into(),
            ],
        )?;
        Ok(())
    }

    /// What the program itself says of its session. What it does not say stays as it was, and
    /// nothing is guessed.
    fn capture(&self, id: &str, asker: Asker<'_>, event: &Event) -> Result<()> {
        self.sql.query(
            "UPDATE chat_sessions SET model=COALESCE($2,model),model_observed_at=CASE WHEN $2 IS \
             NOT NULL THEN $6 ELSE model_observed_at END,start_source=CASE WHEN $3 IS NOT NULL AND \
             ($4='SessionStart' OR start_source IS NULL) THEN $3 ELSE start_source \
             END,native_cwd=CASE WHEN $5 IS NOT NULL AND ($4='SessionStart' OR native_cwd IS NULL) \
             THEN $5 ELSE native_cwd END,surface=COALESCE(surface,'interactive'),\
             id_captured_by=COALESCE(id_captured_by,'hook'),id_captured_at=COALESCE(id_captured_at,\
             $6),resumable=1 WHERE id=$1 AND native_id IS NOT NULL AND native_id=$7 AND \
             (id_captured_at IS NULL OR $2 IS NOT NULL OR $3 IS NOT NULL OR $4='SessionStart')",
            &[
                id.into(),
                event.model.clone().into(),
                event.source.clone().into(),
                event.name.as_str().into(),
                asker.agent.cwd.clone().into(),
                event.at.as_str().into(),
                event.native.as_str().into(),
            ],
        )?;
        let session = self.session(id)?;
        let session = session.filter(|row| row.text("native_id") == Some(&event.native));
        if let Some(session) = session {
            let cli = text(&session, "cli_kind");
            // The count of what is used must not make the hook fail.
            let link = savepoint(self.sql, |sql| {
                super::consumption::link(sql, id, &cli, &event.native, "hook")
            });
            drop(link);
        }
        Ok(())
    }

    /// A program that starts again gets what could not reach it.
    fn try_again(&self, id: &str) -> Result<()> {
        for query in [
            "UPDATE chat_deliveries SET attempts=0,next_attempt_at=now(),error=NULL WHERE \
             recipient_id=$1 AND read_at IS NULL AND \
             COALESCE(error,'')<>'restored_delivery_uncertain'",
            "UPDATE chat_status_notices SET attempts=0,next_attempt_at=now(),error=NULL WHERE \
             recipient_id=$1 AND read_at IS NULL AND notified_at IS NULL AND cancelled_at IS NULL",
            "UPDATE chat_sessions SET bootstrap_attempts=0,bootstrap_sent_at=NULL WHERE id=$1 AND \
             team_seen=0",
        ] {
            self.sql.query(query, &[id.into()])?;
        }
        Ok(())
    }

    /// What a process of the hub itself tells of its session, which counts more than its hooks.
    /// `false` when it does not apply.
    pub fn managed(&self, id: &str, event: &str, at: &str, turn: Option<&str>) -> Result<bool> {
        let known = [
            "UserPromptSubmit",
            "Stop",
            "SessionEnd",
            "StopFailure",
            "RequestUserInput",
        ];
        let valid = known.contains(&event) && parse_date(at).is_some();
        check(valid, "Evento de flota inválido", 400)?;
        let turn = turn.filter(|turn| !turn.is_empty());
        let session = self.session(id)?;
        let session = session.filter(|row| open(row) && row.text("removed_at").is_none());
        let Some(session) = session else {
            return Ok(false);
        };
        let member = one(
            self.sql,
            "SELECT m.state,p.state AS plan_state,c.closed_at AS channel_closed_at FROM \
             chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id JOIN chat_channels c ON \
             c.id=m.channel_id WHERE m.session_id=$1 AND m.channel_id=$2",
            &[id.into(), session.text("channel_id").into()],
        )?;
        let Some(member) = member else {
            return Ok(false);
        };
        let plan = member.text("plan_state").unwrap_or_default();
        let active = member.text("channel_closed_at").is_none()
            && !["cancelled", "completed", "paused"].contains(&plan)
            && member.text("state") == Some("joined");
        let asks = event == "UserPromptSubmit" || event == "RequestUserInput";
        if asks && (!active || turn.is_none()) {
            return Ok(false);
        }
        // From here on only what the process tells moves the activity: a hook just proves that it
        // is connected.
        let fleet = session.text("capability") == Some("hub_fleet");
        if fleet && session.text("event_at") > Some(at) {
            return Ok(false);
        }
        if let Some(turn) = turn {
            let query = "SELECT turn_id,terminal_at FROM chat_turns WHERE session_id=$1 ORDER BY \
                         opened_at DESC LIMIT 1";
            let last = one(self.sql, query, &[id.into()])?;
            let other = last.is_some_and(|last| last.text("turn_id") != Some(turn));
            if event != "UserPromptSubmit" && other && fleet {
                return Ok(false);
            }
            let ended = self.turn(id, turn)?;
            let ended = ended.is_some_and(|turn| turn.text("terminal_at").is_some());
            if event == "UserPromptSubmit" && ended {
                return Ok(false);
            }
        }
        let state = match event {
            "UserPromptSubmit" => "busy",
            "Stop" => "idle",
            "SessionEnd" => "offline",
            _ => "blocked",
        };
        self.sql.query(
            "UPDATE chat_sessions SET \
             capability='hub_fleet',state=$2,event_at=$3,last_seen_at=now(),lease_until=$4,\
             closed_at=CASE WHEN $2='offline' THEN $3 ELSE NULL \
             END,process_id=NULL,process_started=NULL WHERE id=$1",
            &[id.into(), state.into(), at.into(), self.lease().into()],
        )?;
        if event != "SessionEnd" {
            self.active(id)?;
        }
        if active {
            self.record_turn(id, event, at, turn)?;
        }
        Ok(true)
    }

    pub(super) fn choose_nickname(&self, who: &Row, input: &Value) -> Result<JsValue> {
        let nickname = nickname(input["nickname"].as_str().unwrap_or_default())?;
        let id = id_of(who);
        let key = lower(&nickname).into_owned();
        let query = "SELECT id FROM chat_sessions WHERE nickname_key=$1 AND id<>$2";
        let taken = self.has(query, &[key.as_str().into(), id.as_str().into()])?;
        let message = "Ese nick ya pertenece a otra sesión. Elegí otro nick.";
        check(!taken, message, 409)?;
        let named = one(
            self.sql,
            "UPDATE chat_sessions SET nickname=$2,nickname_key=$3,label=$2 WHERE id=$1 RETURNING *",
            &[id.as_str().into(), nickname.into(), key.into()],
        )?;
        let named = named.ok_or_else(|| refused(500, "error interno"))?;
        self.active(&id)?;
        self.activate(&id)?;
        let team = self.team(&text(who, "channel_id"), false, Some(&id))?;
        let leader = crate::data::string(team.get("leader_id"));
        let session = with_role(&named, leader.as_deref(), self.now);
        Ok(object([("session", session), ("team", team)]))
    }
}

/// The name as it is kept: the same letters always written the same way, and single spaces.
fn nickname(asked: &str) -> Result<String> {
    let composed = icu_normalizer::ComposingNormalizerBorrowed::new_nfkc().normalize(asked);
    let mut name = String::with_capacity(composed.len());
    for letter in trimmed(&composed).chars() {
        if letter != ' ' || !name.ends_with(' ') {
            name.push(letter);
        }
    }
    let chosen: Value = parse(&CHOSEN, Some(&json!({ "nickname": name })))?;
    Ok(chosen["nickname"].as_str().unwrap_or_default().to_owned())
}
