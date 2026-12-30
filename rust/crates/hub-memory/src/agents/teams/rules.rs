//! Who may do what with a team. Everything is asked again in each transaction that depends on it.

use std::sync::Arc;

use hub_contracts::error::check;
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use super::super::allowance::{Allowance, Availability};
use super::super::guidance::RESIDENT_APPROVAL;
use super::super::room::{RESIDENT, Room, id_of, open, refused};
use super::Inner;
use crate::data::{js, new_id};
use crate::error::Result;
use crate::sql::{one, text};

pub(super) const DISABLED: &str = "La colaboración está deshabilitada";
pub(super) const NOBODY: &str = "La sesión coordinadora no existe.";

pub(super) fn is_active(state: &str) -> bool {
    !["paused", "cancelled", "completed"].contains(&state)
}

/// A turn of the assistant of notifications, which coordinates the teams of its project.
#[derive(Clone)]
pub struct Errand {
    pub project: String,
    /// Where it works, already resolved.
    pub folder: String,
    pub is_current: Arc<dyn Fn() -> Result<()> + Send + Sync>,
}

/// The session that coordinates or that asks.
#[derive(Clone)]
pub struct Coordinator {
    pub id: String,
    pub channel: String,
    pub agent: String,
    capability: String,
    pub errand: Option<Errand>,
    /// What it asks for makes others work.
    pub delegates: bool,
}

impl Coordinator {
    pub fn of(session: &Row) -> Self {
        Self {
            id: id_of(session),
            channel: text(session, "channel_id"),
            agent: text(session, "agent_id"),
            capability: text(session, "capability"),
            errand: None,
            delegates: false,
        }
    }

    pub fn is_resident(&self) -> bool {
        self.agent == RESIDENT
    }
}

/// Where what happens to a plan is written down.
#[derive(Clone, Debug)]
pub(super) struct Trail {
    pub plan: String,
    pub actor: Option<String>,
    pub channel: Option<String>,
    pub thread: Option<String>,
}

impl Trail {
    pub fn of(plan: &Row, who: &Coordinator) -> Self {
        Self {
            plan: id_of(plan),
            actor: Some(who.id.clone()),
            channel: Some(who.channel.clone()),
            thread: plan.text("root_thread_id").map(str::to_owned),
        }
    }

    /// Of what the hub does by itself.
    pub fn unsigned(plan: &str, channel: Option<&str>) -> Self {
        Self {
            plan: plan.to_owned(),
            actor: None,
            channel: channel.map(str::to_owned),
            thread: None,
        }
    }

    pub fn note(
        &self,
        sql: &Transaction<'_>,
        member: Option<&str>,
        what: &str,
        detail: Value,
    ) -> Result<()> {
        sql.query(
            "INSERT INTO chat_team_events(id,team_id,member_id,type,actor_session_id,\
             source_channel_id,target_thread_id,payload) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
            &[
                new_id().into(),
                self.plan.as_str().into(),
                member.into(),
                what.into(),
                self.actor.as_deref().into(),
                self.channel.as_deref().into(),
                self.thread.as_deref().into(),
                Param::Json(js(detail)),
            ],
        )?;
        Ok(())
    }
}

impl Inner {
    pub(super) fn require_resident(
        &self,
        room: &Room<'_, '_>,
        project: Option<&str>,
        delegates: bool,
    ) -> Result<()> {
        let residents = self.runtime.residents.as_ref();
        let project = project.filter(|project| !project.is_empty());
        let both = residents.zip(project).filter(|_| self.runtime.is_enabled());
        let paused = "La autorización del residente está pausada.";
        let (residents, project) = both.ok_or_else(|| refused(409, paused))?;
        residents.check(room.sql, project, delegates)
    }

    /// The channel that `who` leads, from where it may have teams.
    pub(super) fn master(&self, room: &Room<'_, '_>, who: &Coordinator) -> Result<Row> {
        let query = "SELECT c.* FROM chat_channels c JOIN chat_sessions s ON s.id=$1 AND \
                     s.channel_id=c.id WHERE c.id=$2 AND s.closed_at IS NULL AND s.removed_at IS \
                     NULL";
        let ids = [who.id.as_str().into(), who.channel.as_str().into()];
        let channel = one(room.sql, query, &ids)?;
        check(self.runtime.is_enabled(), DISABLED, 403)?;
        let leads = |channel: &Row| {
            open(channel)
                && !text(channel, "path").is_empty()
                && channel.text("leader_id") == Some(&who.id)
        };
        let message = "Sólo el líder activo del canal master puede controlar equipos";
        let channel = channel.filter(leads).ok_or_else(|| refused(403, message))?;
        if who.is_resident() {
            let project = channel.text("project_id").unwrap_or_default();
            let own = self.runtime.residents.is_some()
                && who.capability == "resident_assistant"
                && !project.is_empty()
                && text(&channel, "scope_key") == format!("assistant:notifications:{project}");
            let message = "La autorización del asistente no corresponde a este proyecto.";
            check(own, message, 403)?;
            let errand = who.errand.as_ref();
            let there = errand.is_none_or(|it| channel.text("path") == Some(&it.folder));
            let message = "La carpeta de este turno del asistente cambió.";
            check(there, message, 409)?;
            self.require_resident(room, Some(project), who.delegates)?;
            if let Some(errand) = errand {
                (errand.is_current)()?;
            }
        }
        // Whoever approved that plan decided who takes part in it.
        let query = "SELECT 1 FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id \
                     WHERE m.session_id=$1 AND m.state<>'closed' AND (p.delegation_project_id IS \
                     NOT NULL OR p.approval_source=$2) LIMIT 1";
        let nested = room.has(query, &[who.id.as_str().into(), RESIDENT_APPROVAL.into()])?;
        let message = "Los miembros de un plan derivado o del asistente residente no administran \
                       equipos.";
        check(!nested, message, 403)?;
        Ok(channel)
    }

    /// A plan that goes on, of the one that leads it now.
    pub(super) fn authority(
        &self,
        room: &Room<'_, '_>,
        plan: &str,
        who: &Coordinator,
    ) -> Result<Row> {
        let channel = self.master(room, who)?;
        let message = "El plan no pertenece al líder vigente";
        let plan = own_plan(room, plan, who)?.ok_or_else(|| refused(403, message))?;
        if who.delegates {
            let message = "La carpeta del proyecto cambió. Prepará otro plan.";
            check(is_at(&plan, &channel)?, message, 409)?;
        }
        let state = text(&plan, "state");
        let goes_on = is_active(&state) && !["prepared", "launching"].contains(&&*state);
        let approved = !text(&plan, "human_instruction").is_empty()
            || (plan.text("approval_source") == Some(RESIDENT_APPROVAL) && who.is_resident());
        let message = "El plan no está aprobado y activo";
        check(goes_on && approved, message, 409)?;
        Ok(plan)
    }

    pub(super) fn quota(
        &self,
        room: &Room<'_, '_>,
        who: &Coordinator,
        cli: &str,
        model: &str,
    ) -> Result<Availability> {
        if !who.is_resident() && !(room.quotas)(&who.agent) {
            return Ok(Availability::unknown("disabled", Vec::new()));
        }
        let (sql, now) = (room.sql, room.now);
        Allowance { sql, now }.of_program(cli, Some(model))
    }

    pub(super) fn has_quota(
        &self,
        room: &Room<'_, '_>,
        who: &Coordinator,
        cli: &str,
        model: &str,
    ) -> Result<()> {
        let quota = self.quota(room, who, cli, model)?;
        let message = format!(
            "La cuota observada de {cli} / {model} impide lanzar ahora. Consultá usage_status \
             para revisar ventana y reinicio; el plan conserva sus worktrees y recibos."
        );
        Ok(check(!quota.status.stops(), &message, 409)?)
    }
}

/// A plan of `who`, from the channel in which it is.
pub(super) fn own_plan(room: &Room<'_, '_>, plan: &str, who: &Coordinator) -> Result<Option<Row>> {
    let query = "SELECT * FROM chat_team_plans WHERE id=$1 AND created_by=$2 AND \
                 master_channel_id=$3";
    let ids = [plan, &who.id, &who.channel].map(Into::into);
    one(room.sql, query, &ids)
}

/// Whether the channel is still in the folder for which the plan was made.
pub(super) fn is_at(plan: &Row, channel: &Row) -> Result<bool> {
    let path = plan.json("parent")?.and_then(|parent| parent.get("path"));
    let path = crate::data::string(path);
    Ok(path.is_some() && path.as_deref() == channel.text("path"))
}

/// Whether somebody saw the end of a process that this hub no longer has.
pub(super) fn left(room: &Room<'_, '_>, member: &str, generation: Option<&str>) -> Result<bool> {
    let query = "SELECT 1 FROM process_incidents WHERE subject_kind='fleet_member' AND \
                 subject_id=$1 AND generation=$2 AND action IN ('terminated','already_exited') \
                 LIMIT 1";
    match generation {
        Some(generation) => room.has(query, &[member.into(), generation.into()]),
        None => Ok(false),
    }
}
