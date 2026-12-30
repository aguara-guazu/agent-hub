//! Who leads a channel: the first one that came, whom the person chose, or who took the place of a
//! leader that does not answer.

use std::sync::{Arc, LazyLock, Mutex};

use hub_contracts::ContractError;
use hub_contracts::core::sha256;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, object as fields, string};
use hub_js::JsValue;
use hub_store::{Param, Row};
use serde_json::Value;

use super::access::{
    Decision, Kind, LEADER_SILENCE_MS, LEADERSHIP_ATTEMPT_WINDOW_MS,
    LEADERSHIP_ATTEMPTS_PER_CHANNEL, LEADERSHIP_ATTEMPTS_PER_SESSION, LEADERSHIP_COOLDOWN_MS,
    Liveness, channel_project, has_lease, iso, last_liveness,
};
use super::archive::{By, Used, used};
use super::presence::{column, told};
use super::room::{Asker, Room, date, dormant, field, id_of, named, open, refused};
use crate::data::{Data, js, new_id, object};
use crate::error::Result;
use crate::presence::{ACTIVE_PLANS, session_project};
use crate::sql::{count, one, text, texts};

fn participant() -> Schema {
    string().min(8).max(200)
}

fn reason() -> Schema {
    string().trim().min(1).max(1000)
}

pub static TAKE: LazyLock<Schema> = LazyLock::new(|| {
    fields(vec![
        ("channel_id", id()),
        ("expected_leader_id", participant().nullable()),
        ("reason", reason()),
        ("session_key", super::key().optional()),
    ])
    .strict()
});
pub static KICK: LazyLock<Schema> = LazyLock::new(|| {
    fields(vec![
        ("channel_id", id()),
        ("participant_id", participant()),
        ("reason", reason()),
        ("session_key", super::key().optional()),
    ])
    .strict()
});
/// The one of the person.
pub static KICK_BY_PERSON: LazyLock<Schema> = LazyLock::new(|| {
    fields(vec![
        ("channel_id", id()),
        ("participant_id", participant()),
        ("reason", reason()),
        ("project_id", id().optional()),
    ])
    .strict()
});
pub static DESIGNATE: LazyLock<Schema> = LazyLock::new(|| {
    fields(vec![
        ("channel_id", id()),
        ("participant_id", participant()),
        ("expected_leader_id", string().nullable()),
    ])
    .strict()
});

/// Who asks for a change that the person can also make.
#[derive(Clone, Copy, Debug)]
pub enum Actor<'a> {
    Person(&'a str),
    Agent(Asker<'a>),
}

/// A refusal to take a channel, which is audited once its transaction is undone.
#[derive(Clone, Debug)]
pub struct Refusal {
    channel: String,
    project: Option<String>,
    session: String,
    leader: Option<String>,
    reason: String,
    evidence: JsValue,
}

pub type Refusals = Arc<Mutex<Option<Refusal>>>;

fn used_json(used: Used) -> JsValue {
    object([
        ("unarchived", js(used.unarchived)),
        ("proposal_cancelled", js(used.proposal_cancelled)),
    ])
}

fn strings(items: &[String]) -> JsValue {
    JsValue::Array(items.iter().map(|item| js(item.as_str())).collect())
}

fn optional(value: Option<&str>) -> JsValue {
    value.map_or(JsValue::Null, js)
}

fn evidence_of(liveness: &Liveness) -> Vec<(&'static str, JsValue)> {
    vec![
        ("last_liveness_at", js(liveness.at.as_str())),
        ("source", js(liveness.source)),
        ("silent_ms", js(liveness.silent_ms)),
        ("threshold_ms", js(LEADER_SILENCE_MS)),
    ]
}

fn built(entries: Vec<(&'static str, JsValue)>) -> JsValue {
    let mut built = Data::default();
    for (key, value) in entries {
        built.put(key.into(), value);
    }
    built.into_value()
}

/// Of one attempt to lead a channel.
struct Attempt<'a> {
    channel: &'a Row,
    who: &'a str,
    project: Option<String>,
    reason: &'a str,
    refusals: &'a Refusals,
}

impl Attempt<'_> {
    fn refuse(
        &self,
        status: u16,
        code: &str,
        message: impl Into<String>,
        evidence: Vec<(&'static str, JsValue)>,
    ) -> crate::Error {
        let mut all = vec![("code", js(code))];
        all.extend(evidence);
        if let Ok(mut slot) = self.refusals.lock() {
            *slot = Some(Refusal {
                channel: id_of(self.channel),
                project: self.project.clone(),
                session: self.who.to_owned(),
                leader: self.channel.text("leader_id").map(str::to_owned),
                reason: self.reason.to_owned(),
                evidence: built(all),
            });
        }
        ContractError::coded(status, message, code).into()
    }
}

impl Room<'_, '_> {
    /// A session has its own attempts, and a channel those of everybody. The refusals of who is not
    /// of the project do not count for the channel, and a leader that comes back only spends its
    /// own: nobody else may lock it out.
    fn may_try(&self, session: &str, channel: &str, reclaims: bool) -> Result<bool> {
        let since = self.now.saturating_sub(LEADERSHIP_ATTEMPT_WINDOW_MS);
        let tried = one(
            self.sql,
            "SELECT COALESCE(SUM(CASE WHEN actor_session_id=$2 THEN 1 ELSE 0 END),0) AS mine,\
             COALESCE(SUM(CASE WHEN kind='leadership_rejected' AND \
             json_extract(evidence,'$.code')='project_mismatch' THEN 0 ELSE 1 END),0) AS total FROM \
             chat_authority_events WHERE channel_id=$1 AND kind IN \
             ('leadership_takeover','leadership_reclaim','leadership_rejected') AND created_at>$3",
            &[channel.into(), session.into(), iso(since).into()],
        )?;
        let tried = |name| count(tried.as_ref(), name);
        let few = reclaims || tried("total") < LEADERSHIP_ATTEMPTS_PER_CHANNEL;
        Ok(tried("mine") < LEADERSHIP_ATTEMPTS_PER_SESSION && few)
    }

    pub(super) fn audit(&self, refusal: &Refusal) -> Result<()> {
        if !self.may_try(&refusal.session, &refusal.channel, false)? {
            return Ok(());
        }
        Decision {
            channel: Some(&refusal.channel),
            project: refusal.project.as_deref(),
            session: Some(&refusal.session),
            target: refusal.leader.as_deref(),
            evidence: refusal.evidence.clone(),
            ..Decision::new(Kind::Rejected, &refusal.reason)
        }
        .record(self.sql)?;
        Ok(())
    }

    /// Takes the place of a silent leader, or takes back the one that was lost. Everything it
    /// depends on is read again here, so of two that try at once one finds another leader.
    pub(super) fn take_leadership(
        &self,
        who: &Row,
        input: &Value,
        refusals: &Refusals,
    ) -> Result<JsValue> {
        let missing = "Canal inexistente.";
        let channel = self.channel(field(input, "channel_id"))?;
        let channel = channel.filter(|channel| channel.text("deleted_at").is_none());
        let channel = channel.ok_or_else(|| refused(404, missing))?;
        let (id, own) = (id_of(&channel), id_of(who));
        let project = channel_project(self.sql, &id)?;
        let reclaims = channel.text("displaced_leader_id") == Some(&own);
        let message = "Demasiados intentos de liderazgo sobre este canal. Esperá unos minutos o \
                       pedí a la persona que designe el coordinador desde la UI.";
        check(self.may_try(&own, &id, reclaims)?, message, 429)?;
        let leader = channel.text("leader_id").map(str::to_owned);
        let by = By {
            session: Some(&own),
            user: None,
        };
        if leader.as_ref() == Some(&own) {
            return Ok(object([
                ("channel_id", js(id.as_str())),
                ("leader_id", js(own.as_str())),
                ("mode", js("unchanged")),
                ("previous_leader_id", js(own.as_str())),
                ("affected_plans", strings(&[])),
                ("archive", used_json(used(self.sql, &id, "leadership", by)?)),
                ("team", self.team(&id, false, None)?),
            ]));
        }
        let attempt = Attempt {
            channel: &channel,
            who: &own,
            project: project.clone(),
            reason: field(input, "reason"),
            refusals,
        };
        let evidence = self.may_lead(&attempt, who, input, reclaims)?;
        let query = "UPDATE chat_channels SET \
                     leader_id=$2,displaced_leader_id=$3,displaced_at=CASE WHEN $3 IS NULL THEN \
                     NULL ELSE now() END,leader_changed_at=now(),updated_at=now() WHERE id=$1 AND \
                     leader_id IS $4 AND closed_at IS NULL RETURNING id";
        // Who is displaced may come back. Who loses to that one may not: they would take turns.
        let displaced = leader.clone().filter(|_| !reclaims);
        let params: [Param; 4] = [
            id.as_str().into(),
            own.as_str().into(),
            displaced.into(),
            leader.clone().into(),
        ];
        let message = "El líder del canal cambió durante la operación; volvé a consultar.";
        check(self.has(query, &params)?, message, 409)?;
        self.seen(&own)?;
        let mode = if reclaims { "reclaim" } else { "takeover" };
        let cause = match reclaims {
            true => "Liderazgo reclamado",
            false => "Liderazgo tomado por falta de liveness",
        };
        let what = object([
            ("previous_leader_id", optional(leader.as_deref())),
            ("leader_id", js(own.as_str())),
            ("mode", js(mode)),
        ]);
        let plans = self.pause_plans(&id, cause, &own, &what)?;
        let silent = evidence.get("silent_ms").cloned();
        let mut evidence = Data::new(Some(&evidence));
        evidence.put("affected_plans".into(), strings(&plans));
        let kind = if reclaims {
            Kind::Reclaim
        } else {
            Kind::Takeover
        };
        let event = Decision {
            channel: Some(&id),
            project: project.as_deref(),
            session: Some(&own),
            target: leader.as_deref(),
            evidence: evidence.into_value(),
            ..Decision::new(kind, field(input, "reason"))
        }
        .record(self.sql)?;
        if let Some(leader) = &leader {
            let (label, name) = (text(who, "label"), text(&channel, "name"));
            let minutes = match silent {
                Some(JsValue::Number(millis)) => format!("{}", (millis / 60_000.0).floor()),
                _ => "null".to_owned(),
            };
            let (cause, text) = match reclaims {
                true => (
                    "leadership_reclaimed",
                    format!(
                        "Agent Hub: {label}, displaced earlier from channel \"{name}\" ({id}), \
                         reclaimed its leadership. You no longer lead or write there; channels you \
                         lead elsewhere are unchanged. Audit event {event}."
                    ),
                ),
                false => (
                    "leadership_taken",
                    format!(
                        "Agent Hub: {label} took over leadership of channel \"{name}\" ({id}) \
                         after {minutes} min without Hub-verified liveness from you. You no longer \
                         lead or write there. This same session can reclaim it with \
                         memory_chat_take_leadership(channel_id, expected_leader_id={own}, \
                         reason). Audit event {event}."
                    ),
                ),
            };
            self.notify_leader(&id, leader, &event, cause, &text)?;
        }
        let archive = used(self.sql, &id, "leadership", by)?;
        self.cancel_stale_notices()?;
        Ok(object([
            ("channel_id", js(id.as_str())),
            ("leader_id", js(own.as_str())),
            ("mode", js(mode)),
            ("previous_leader_id", optional(leader.as_deref())),
            ("event_id", js(event)),
            ("affected_plans", strings(&plans)),
            ("archive", used_json(archive)),
            ("team", self.team(&id, false, None)?),
        ]))
    }

    /// Returns what justifies it.
    fn may_lead(
        &self,
        attempt: &Attempt<'_>,
        who: &Row,
        input: &Value,
        reclaims: bool,
    ) -> Result<JsValue> {
        let (channel, own) = (attempt.channel, attempt.who);
        let id = id_of(channel);
        // First, so that who is not of the project learns nothing else of the channel.
        let project = session_project(self.sql, own)?;
        if attempt.project.is_none() || project != attempt.project {
            let message = "Sólo un agente del mismo proyecto del canal, según el Hub, puede tomar \
                           su liderazgo.";
            let evidence = vec![("session_project_id", optional(project.as_deref()))];
            return Err(attempt.refuse(403, "project_mismatch", message, evidence));
        }
        if !open(channel) {
            let message = "El canal está cerrado.";
            return Err(attempt.refuse(409, "channel_closed", message, Vec::new()));
        }
        if dormant(channel) {
            let message = "El canal no está activo.";
            return Err(attempt.refuse(409, "channel_inactive", message, Vec::new()));
        }
        let query = "SELECT 1 FROM chat_team_members WHERE channel_id=$1 LIMIT 1";
        if self.has(query, &[id.as_str().into()])? {
            let message = "Es el canal de un worker de equipo; su coordinador lo reemplaza con \
                           memory_team_control.";
            return Err(attempt.refuse(409, "worker_channel", message, Vec::new()));
        }
        let leader = channel.text("leader_id");
        if leader != input["expected_leader_id"].as_str() {
            let message = "El líder del canal cambió. Volvé a consultar team.leader_id antes de \
                           reintentar.";
            let evidence = vec![("current_leader_id", optional(leader))];
            return Err(attempt.refuse(409, "leader_changed", message, evidence));
        }
        if reclaims {
            // The call of that same session is the proof that it is back.
            return Ok(object([
                ("previous_leader_id", optional(leader)),
                ("displaced_at", column(channel, "displaced_at")),
            ]));
        }
        let query = format!(
            "SELECT 1 FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id WHERE \
             m.session_id=$1 AND m.state='joined' AND p.state IN ({ACTIVE_PLANS}) LIMIT 1"
        );
        let fleet = who.text("capability") == Some("hub_fleet");
        if fleet || self.has(&query, &[own.into()])? {
            let message = "Los miembros de un equipo del Hub no toman canales; pedíselo a su \
                           coordinador.";
            return Err(attempt.refuse(403, "team_member", message, Vec::new()));
        }
        // Without a leader, only an archived channel is taken: to an active one the hub gives it.
        if leader.is_none() && channel.text("archived_at").is_none() {
            let message = "El canal no tiene líder: el Hub lo asigna a su próximo participante \
                           activo o la persona lo designa en la UI.";
            return Err(attempt.refuse(409, "no_leader", message, Vec::new()));
        }
        let lost = one(
            self.sql,
            "SELECT created_at FROM chat_authority_events WHERE channel_id=$1 AND \
             target_session_id=$2 AND kind IN ('leadership_takeover','leadership_reclaim') AND \
             created_at>$3 ORDER BY seq DESC LIMIT 1",
            &[
                id.as_str().into(),
                own.into(),
                iso(self.now.saturating_sub(LEADERSHIP_COOLDOWN_MS)).into(),
            ],
        )?;
        if let Some(lost) = lost {
            let message = format!(
                "Perdiste el liderazgo de este canal hace menos de {} minutos; esperá antes de \
                 volver a tomarlo.",
                LEADERSHIP_COOLDOWN_MS / 60_000
            );
            let evidence = vec![
                ("lost_at", column(&lost, "created_at")),
                ("cooldown_ms", js(LEADERSHIP_COOLDOWN_MS)),
            ];
            return Err(attempt.refuse(409, "cooldown", message, evidence));
        }
        let Some(leader) = leader else {
            return Ok(object([
                ("previous_leader_id", JsValue::Null),
                ("archived_at", column(channel, "archived_at")),
                ("archive_cause", column(channel, "archive_cause")),
            ]));
        };
        let missing = || refused(500, "error interno");
        let session = self.session(leader)?.ok_or_else(missing)?;
        let liveness = last_liveness(&session, self.now);
        if has_lease(&session, self.now) {
            let message = "El líder tiene liveness vigente según el Hub; coordiná con él por el \
                           canal.";
            return Err(attempt.refuse(409, "leader_live", message, evidence_of(&liveness)));
        }
        if liveness.silent_ms <= LEADER_SILENCE_MS {
            let message = format!(
                "El líder lleva {} min sin liveness verificado; la toma requiere más de {}.",
                liveness.silent_ms / 60_000,
                LEADER_SILENCE_MS / 60_000
            );
            return Err(attempt.refuse(409, "leader_recent", message, evidence_of(&liveness)));
        }
        let mut evidence = vec![("previous_leader_id", js(leader))];
        evidence.extend(evidence_of(&liveness));
        Ok(built(evidence))
    }

    /// The session that signs the notices of the hub in a channel.
    pub(super) fn hub_of(&self, channel: &str) -> Result<String> {
        let id = format!("hub-system:{channel}");
        self.sql.query(
            "INSERT OR IGNORE INTO chat_sessions(id,agent_id,key_hash,label,cli_kind,channel_id,\
             state,event_at,closed_at) VALUES($1,'agenthub-system',$2,'Agent \
             Hub','hub',$3,'offline',now(),now())",
            &[
                id.as_str().into(),
                sha256(new_id().as_bytes()).into(),
                channel.into(),
            ],
        )?;
        Ok(id)
    }

    fn notify_leader(
        &self,
        channel: &str,
        leader: &str,
        event: &str,
        cause: &str,
        text: &str,
    ) -> Result<()> {
        let from = self.hub_of(channel)?;
        self.sql.query(
            "UPDATE chat_status_notices SET cancelled_at=now(),error='Aviso de liderazgo superado' \
             WHERE session_id=$1 AND recipient_id=$2 AND handled_at IS NULL AND cancelled_at IS \
             NULL",
            &[from.as_str().into(), leader.into()],
        )?;
        self.sql.query(
            "INSERT INTO chat_status_notices(id,session_id,turn_id,cause,channel_id,recipient_id,\
             text) VALUES($1,$2,$3,$4,$5,$6,$7)",
            &[
                new_id().into(),
                from.into(),
                format!("leadership:{event}").into(),
                cause.into(),
                channel.into(),
                leader.into(),
                text.into(),
            ],
        )?;
        Ok(())
    }

    /// The plans of a channel whose leader changed wait until the new one prepares them again or
    /// the person resumes them.
    fn pause_plans(
        &self,
        channel: &str,
        cause: &str,
        session: &str,
        what: &JsValue,
    ) -> Result<Vec<String>> {
        let query = "SELECT id,root_thread_id FROM chat_team_plans WHERE master_channel_id=$1 AND \
                     state NOT IN ('cancelled','completed')";
        let plans = self.sql.query(query, &[channel.into()])?;
        for plan in &plans {
            let id = id_of(plan);
            self.sql.query(
                "UPDATE chat_team_plans SET state='paused',close_reason=$2,updated_at=now() WHERE \
                 id=$1",
                &[id.as_str().into(), cause.into()],
            )?;
            self.dismiss_team(plan, "Cambio de coordinador")?;
            self.sql.query(
                "INSERT INTO chat_team_events(id,team_id,type,actor_session_id,source_channel_id,\
                 target_thread_id,payload) VALUES($1,$2,'coordinator_changed',$3,$4,$5,$6)",
                &[
                    new_id().into(),
                    id.into(),
                    session.into(),
                    channel.into(),
                    plan.text("root_thread_id").into(),
                    Param::Json(what.clone()),
                ],
            )?;
        }
        Ok(texts(&plans, "id"))
    }

    /// Lets the members of a plan go, with what was on its way to them.
    pub(super) fn dismiss_team(&self, plan: &Row, cause: &str) -> Result<()> {
        self.sql.query(
            "UPDATE chat_team_members SET \
             state='closed',invitation_hash=NULL,invitation_expires_at=NULL WHERE team_id=$1",
            &[plan.text("id").into()],
        )?;
        self.sql.query(
            "UPDATE chat_deliveries SET cancelled_at=now(),error=$2 WHERE handled_at IS NULL AND \
             cancelled_at IS NULL AND message_id IN (SELECT m.id FROM chat_messages m JOIN \
             chat_threads t ON t.id=m.thread_id WHERE t.id=$1 OR t.team_root_thread_id=$1)",
            &[plan.text("root_thread_id").into(), cause.into()],
        )?;
        Ok(())
    }

    /// Only the person chooses a leader. It counts more than the right of one that was displaced.
    pub fn designate(&self, input: &Value, user: &str) -> Result<(JsValue, Vec<String>)> {
        let channel = self.channel(field(input, "channel_id"))?.filter(open);
        let channel = channel.ok_or_else(|| refused(409, "Canal no disponible."))?;
        let id = id_of(&channel);
        let leader = channel.text("leader_id");
        let message = "El coordinador cambió. Actualizá la vista antes de continuar.";
        let same = leader == input["expected_leader_id"].as_str();
        check(same, message, 409)?;
        let chosen = field(input, "participant_id");
        let target = self.session(chosen)?.filter(|target| {
            let there = target.text("channel_id") == Some(&id) && named(target) && open(target);
            let live = date(target, "lease_until").is_some_and(|until| until > self.now);
            there && target.text("removed_at").is_none() && live
        });
        let message = "La sesión elegida debe estar registrada y conectada.";
        check(target.is_some(), message, 409)?;
        let answer = |plans: &[String]| {
            object([
                ("channel_id", js(id.as_str())),
                ("leader_id", js(chosen)),
                ("affected_plans", strings(plans)),
            ])
        };
        if leader == Some(chosen) {
            return Ok((answer(&[]), Vec::new()));
        }
        let what = object([
            ("user_id", js(user)),
            ("previous_leader_id", optional(leader)),
            ("leader_id", js(chosen)),
        ]);
        let cause = format!("Coordinador designado por {user}");
        let plans = self.pause_plans(&id, &cause, chosen, &what)?;
        self.sql.query(
            "UPDATE chat_channels SET \
             leader_id=$2,displaced_leader_id=NULL,displaced_at=NULL,leader_changed_at=now(),\
             activated_at=COALESCE(activated_at,now()),updated_at=now() WHERE id=$1",
            &[id.as_str().into(), chosen.into()],
        )?;
        let project = channel_project(self.sql, &id)?;
        Decision {
            channel: Some(&id),
            project: project.as_deref(),
            user: Some(user),
            target: Some(chosen),
            evidence: object([
                ("previous_leader_id", optional(leader)),
                (
                    "displaced_leader_id",
                    column(&channel, "displaced_leader_id"),
                ),
                ("affected_plans", strings(&plans)),
            ]),
            ..Decision::new(Kind::Designated, "Coordinador designado desde la UI")
        }
        .record(self.sql)?;
        let by = By {
            session: None,
            user: Some(user),
        };
        used(self.sql, &id, "designation", by)?;
        self.cancel_stale_notices()?;
        Ok((answer(&plans), plans))
    }

    /// Puts a session out of a channel. Its history stays, and it cannot come back.
    pub fn kick(&self, input: &Value, actor: Actor<'_>) -> Result<JsValue> {
        let (wanted, target) = (field(input, "channel_id"), field(input, "participant_id"));
        let project = input["project_id"].as_str();
        let channel = self.channel(wanted)?;
        let channel = channel.filter(|channel| {
            project.is_none_or(|project| channel.text("project_id") == Some(project))
        });
        let message = "Canal inexistente en este proyecto";
        let channel = channel.ok_or_else(|| refused(404, message))?;
        let (id, reason) = (id_of(&channel), field(input, "reason"));
        let leader = channel.text("leader_id");
        let by = match actor {
            Actor::Person(user) => format!("user:{user}"),
            Actor::Agent(asker) => {
                self.not_removed(asker)?;
                let who = self.identity(Some(asker))?;
                let message = "Elegí tu propio nick con chat_set_nick antes de participar.";
                check(named(&who), message, 409)?;
                let leads = open(&who) && leader == who.text("id");
                let message = "Sólo el líder reconocido de este canal puede expulsar agentes";
                check(leads, message, 403)?;
                let message = "El líder no puede expulsarse a sí mismo; la persona puede hacerlo \
                               desde la UI";
                check(who.text("id") != Some(target), message, 400)?;
                format!("agent:{}", id_of(&who))
            }
        };
        let person = matches!(actor, Actor::Person(_));
        // The person may also put out a leader of another channel, which then only stops leading.
        let found = self.session(target)?.filter(|found| {
            let here = found.text("channel_id") == Some(&id);
            here || (person && leader == found.text("id"))
        });
        let found = found.filter(|found| found.text("cli_kind") != Some("hub"));
        let message = "El agente no pertenece a este canal";
        let found = found.ok_or_else(|| refused(404, message))?;
        if !person {
            let message = "Esa sesión puede reclamar este canal; sólo la persona puede expulsarla \
                           desde la UI.";
            let displaced = channel.text("displaced_leader_id") == Some(target);
            check(!displaced, message, 403)?;
            let query = "SELECT 1 FROM chat_channels WHERE leader_id=$1 AND id<>$2 AND closed_at \
                         IS NULL AND deleted_at IS NULL LIMIT 1";
            let leads = self.has(query, &[target.into(), id.as_str().into()])?;
            let message = "Esa sesión lidera otros canales; sólo la persona puede expulsarla desde \
                           la UI.";
            check(!leads, message, 403)?;
        }
        let project = channel_project(self.sql, &id)?;
        let (session, user) = match by.split_once(':') {
            Some(("agent", session)) => (Some(session), None),
            Some((_, user)) => (None, Some(user)),
            None => (None, None),
        };
        let decision = |kind, evidence| Decision {
            channel: Some(&id),
            project: project.as_deref(),
            session,
            user,
            target: Some(target),
            evidence,
            ..Decision::new(kind, reason)
        };
        if found.text("channel_id") != Some(&id) {
            self.sql.query(
                "UPDATE chat_channels SET leader_id=NULL,leader_changed_at=now(),updated_at=now() \
                 WHERE id=$1 AND leader_id=$2",
                &[id.as_str().into(), target.into()],
            )?;
            let evidence = object([
                ("scope", js("leadership_only")),
                ("home_channel_id", column(&found, "channel_id")),
            ]);
            decision(Kind::Kick, evidence).record(self.sql)?;
            self.cancel_stale_notices()?;
            return Ok(object([
                ("session", told(&found, self.now)),
                ("team", self.team(&id, false, None)?),
            ]));
        }
        if found.text("removed_at").is_none() {
            let evidence = self.put_out(target, &by, reason)?;
            decision(Kind::SessionKicked, evidence).record(self.sql)?;
            self.cancel_stale_notices()?;
        }
        let session = self.session(target)?;
        let session = session.map_or(JsValue::Null, |session| told(&session, self.now));
        Ok(object([
            ("session", session),
            ("team", self.team(&id, false, None)?),
        ]))
    }

    /// A session that is out never acts again: it lets go of all it led and could take back.
    fn put_out(&self, target: &str, by: &str, reason: &str) -> Result<JsValue> {
        let one = || -> [Param; 1] { [target.into()] };
        let query = "SELECT id FROM chat_channels WHERE leader_id=$1";
        let led = texts(&self.sql.query(query, &one())?, "id");
        let query = "SELECT id FROM chat_channels WHERE displaced_leader_id=$1";
        let lost = texts(&self.sql.query(query, &one())?, "id");
        self.sql.query(
            "UPDATE chat_sessions SET \
             removed_at=now(),removed_by=$2,removal_reason=$3,state='offline',closed_at=now(),\
             lease_until=NULL,wake_error=NULL WHERE id=$1",
            &[target.into(), by.into(), reason.into()],
        )?;
        for query in [
            "UPDATE chat_deliveries SET cancelled_at=now(),error='Destinatario expulsado del \
             canal' WHERE recipient_id=$1 AND handled_at IS NULL AND cancelled_at IS NULL",
            "UPDATE chat_channels SET leader_id=NULL,leader_changed_at=now(),updated_at=now() \
             WHERE leader_id=$1",
            "UPDATE chat_channels SET displaced_leader_id=NULL,displaced_at=NULL WHERE \
             displaced_leader_id=$1",
        ] {
            self.sql.query(query, &one())?;
        }
        Ok(object([
            ("released_leaderships", strings(&led)),
            ("released_reclaims", strings(&lost)),
        ]))
    }
}
