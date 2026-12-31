//! The teams that nobody coordinates from a terminal: those of the automation of a project and of
//! its assistant, and what the hub does in the place of a leader.

use hub_contracts::error::check;
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};

use super::super::room::{Room, id_of, refused};
use super::plans::{Invitation, STOP_UNCONFIRMED, generation};
use super::rules::{Coordinator, NOBODY, Trail};
use super::{Inner, Teams};
use crate::data::{Data, head, js, new_id, object};
use crate::error::Result;
use crate::module::Reply;
use crate::schedules::contract;
use crate::sql::{one, text};

const CONTINUED: &str = "--- Continuation after quota ---";
/// What earlier versions wrote, so that two of them are never left.
const CONTINUED_BEFORE: &str = "--- Continuación tras cuota ---";
const CONTINUATION: &str = "Previous conversation stopped on exhausted quota; the Hub could not resume that thread. New conversation, same worktree: check git status, git log, your inbox and last work_update, then continue exactly the task in progress.";
const LONGEST_PROMPT: usize = 16_000;

/// A plan that ended and one of whose processes may still be there.
fn holds_a_process() -> String {
    format!(
        "EXISTS(SELECT 1 FROM chat_team_members m WHERE m.team_id=chat_team_plans.id AND \
         m.launch_handle IS NOT NULL AND NOT EXISTS(SELECT 1 FROM process_incidents i WHERE \
         i.subject_kind='fleet_member' AND i.subject_id=m.id AND \
         i.generation=json_extract(m.runtime,'$.generation') AND i.action IN \
         ('terminated','already_exited')) AND (m.error='{STOP_UNCONFIRMED}' OR \
         COALESCE(json_extract(m.runtime,'$.state'),'unknown') NOT IN \
         ('stopped','exited','failed')))"
    )
}

/// Which plans that nobody coordinates from a terminal.
#[derive(Clone, Debug)]
pub enum Which {
    /// Of the automation of one project, or of all of them.
    Derived {
        project: Option<String>,
        reason: String,
    },
    /// Of the assistant of one project, or of all of them.
    Resident(Option<String>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Closed {
    pub closed: Vec<String>,
    /// Those of which something may be left.
    pub failed: Vec<String>,
}

/// How a member went on after its program ran out of quota.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Continued {
    Restarted,
    Refused,
    Failed,
}

/// What a project delegated: the name of its channel and the first of its repositories.
struct Delegated {
    channel: String,
    repository: Option<String>,
}

impl Delegated {
    fn of(row: &Row) -> Result<Option<Self>> {
        let document = match row.json("document")? {
            Some(document) => document.to_serde(),
            None => {
                let text = row.text("document").unwrap_or_default();
                serde_json::from_str(text).unwrap_or_default()
            }
        };
        let Some(name) = document["channel"]["name"].as_str() else {
            return Ok(None);
        };
        let repository = document["repositories"][0]["repo_path"].as_str();
        Ok(Some(Self {
            channel: head(name, 200).to_string_lossy(),
            repository: repository.map(str::to_owned),
        }))
    }
}

const NOT_DELEGATED: &str = "La delegación no autoriza un canal de automatización; sin él no hay coordinador ni planes \
     derivados.";

const NOT_ITS_LEADER: &str = "La sesión de automatización del proyecto no coincide con su canal.";

fn scope(project: &str) -> String {
    format!("automation:{project}")
}

/// Gives up the scope so that another channel can have it. No leadership moves between them.
fn retire(sql: &Transaction<'_>, project: &str, session: Option<&str>) -> Result<()> {
    let own = scope(project);
    let query = "SELECT id FROM chat_channels WHERE scope_key=$1";
    let close = "UPDATE chat_sessions SET state='offline',closed_at=COALESCE(closed_at,now()),\
                 lease_until=NULL WHERE capability='hub_system' AND";
    if let Some(channel) = one(sql, query, &[own.as_str().into()])? {
        let id = id_of(&channel);
        let query = "UPDATE chat_channels SET closed_at=COALESCE(closed_at,now()),\
                     leader_id=NULL,scope_key=$2,updated_at=now() WHERE id=$1";
        let closed = format!("{own}:closed:{id}");
        sql.query(query, &[id.as_str().into(), closed.into()])?;
        sql.query(&format!("{close} channel_id=$1"), &[id.into()])?;
    }
    if let Some(session) = session {
        sql.query(&format!("{close} id=$1"), &[session.into()])?;
    }
    Ok(())
}

/// The session of the hub that leads exactly the channel of the project, in its folder.
fn is_leader(
    room: &Room<'_, '_>,
    project: &str,
    session: &str,
    name: &str,
    path: &str,
) -> Result<bool> {
    let query = "SELECT s.id FROM chat_sessions s JOIN chat_channels c ON c.id=s.channel_id WHERE \
                 s.id=$1 AND s.agent_id='agenthub-system' AND s.cli_kind='hub' AND \
                 s.capability='hub_system' AND s.closed_at IS NULL AND s.removed_at IS NULL AND \
                 c.scope_key=$2 AND c.project_id=$3 AND c.leader_id=s.id AND c.closed_at IS NULL \
                 AND c.name=$4 AND c.path=$5";
    let scope = scope(project);
    let values = [session, &scope, project, name, path].map(Into::into);
    room.has(query, &values)
}

impl Inner {
    fn automation_path(&self, project: &str, delegated: &Delegated) -> String {
        delegated.repository.clone().unwrap_or_else(|| {
            let folder = self
                .runtime
                .workspaces
                .directory
                .join("automation-workspaces");
            folder.join(project).to_string_lossy().into_owned()
        })
    }

    fn lead(&self, room: &Room<'_, '_>, project: &str) -> Result<String> {
        let query = "SELECT a.enabled,a.channel_id,a.coordinator_session_id,d.document,\
                     d.revoked_at FROM project_automation a JOIN project_delegations d ON \
                     d.project_id=a.project_id AND d.version=a.delegation_version WHERE \
                     a.project_id=$1";
        let row = one(room.sql, query, &[project.into()])?;
        let current =
            |row: &Row| crate::sql::flag(row, "enabled") && row.text("revoked_at").is_none();
        let message = "El proyecto no tiene una delegación vigente.";
        let row = row.filter(current).ok_or_else(|| refused(409, message))?;
        let delegated = Delegated::of(&row)?.ok_or_else(|| refused(409, NOT_DELEGATED))?;
        let query = "SELECT 1 FROM chat_channels WHERE id=$1 AND closed_at IS NULL AND \
                     kind<>'inter-hub' AND project_id=$2";
        let source = room.has(query, &[row.text("channel_id").into(), project.into()])?;
        let message = "El canal autorizado del proyecto no está disponible.";
        check(source, message, 409)?;
        let own = scope(project);
        let query = "SELECT id,closed_at FROM chat_channels WHERE scope_key=$1";
        let existing = one(room.sql, query, &[own.as_str().into()])?;
        let session = row.text("coordinator_session_id");
        let leader = session.map_or(Ok(None), |session| room.session(session))?;
        let gone = |row: Option<&Row>| {
            row.is_none_or(|row| {
                row.text("closed_at").is_some() || row.text("removed_at").is_some()
            })
        };
        let retired = existing
            .as_ref()
            .is_none_or(|it| it.text("closed_at").is_some())
            || (session.is_some() && gone(leader.as_ref()));
        let path = self.automation_path(project, &delegated);
        if !retired {
            let message = "El canal de automatización del proyecto ya existe sin una sesión \
                           vinculada.";
            let session = session.ok_or_else(|| refused(409, message))?;
            let own = is_leader(room, project, session, &delegated.channel, &path)?;
            check(own, NOT_ITS_LEADER, 409)?;
            return Ok(session.to_owned());
        }
        retire(room.sql, project, session)?;
        let (channel, session) = (new_id(), format!("system:{}", new_id()));
        room.sql.query(
            "INSERT INTO chat_channels(id,project_id,path,name,scope_key,kind,activated_at) \
             VALUES($1,$2,$3,$4,$5,'virtual',now())",
            &[
                channel.as_str().into(),
                project.into(),
                path.into(),
                delegated.channel.into(),
                own.into(),
            ],
        )?;
        // Its key is kept nowhere: nobody can present itself as it.
        room.sql.query(
            "INSERT INTO chat_sessions(id,agent_id,key_hash,label,cli_kind,channel_id,state,\
             capability,event_at) VALUES($1,'agenthub-system',$2,'Agent \
             Hub','hub',$3,'offline','hub_system',now())",
            &[
                session.as_str().into(),
                Invitation::new()?.hash.into(),
                channel.as_str().into(),
            ],
        )?;
        let query = "UPDATE chat_channels SET leader_id=$2,updated_at=now() WHERE id=$1";
        room.sql
            .query(query, &[channel.into(), session.as_str().into()])?;
        let query = "UPDATE project_automation SET coordinator_session_id=$2,updated_at=now() \
                     WHERE project_id=$1";
        room.sql
            .query(query, &[project.into(), session.as_str().into()])?;
        Ok(session)
    }
}

impl Teams {
    /// The session that leads the automation of a project, which is made the first time and when
    /// the previous one ended.
    pub async fn lead(&self, project: &str) -> Result<String> {
        let id = project.to_owned();
        let read = self.read(move |own, room| {
            let query = "SELECT d.document FROM project_automation a JOIN project_delegations d \
                         ON d.project_id=a.project_id AND d.version=a.delegation_version WHERE \
                         a.project_id=$1 AND a.enabled=1 AND d.revoked_at IS NULL";
            let row = one(room.sql, query, &[id.as_str().into()])?;
            let delegated = row.as_ref().map_or(Ok(None), Delegated::of)?;
            let delegated = delegated.filter(|it| it.repository.is_none());
            Ok(delegated.map(|it| own.automation_path(&id, &it)))
        });
        if let Some(folder) = read.await? {
            tokio::fs::create_dir_all(folder).await?;
        }
        let id = project.to_owned();
        self.write(move |own, room| own.lead(room, &id)).await
    }

    pub async fn stop_leading(&self, project: &str) -> Result<()> {
        let id = project.to_owned();
        let write = self.write(move |_, room| {
            let query = "SELECT coordinator_session_id FROM project_automation WHERE project_id=$1";
            let row = one(room.sql, query, &[id.as_str().into()])?;
            let session = row
                .as_ref()
                .and_then(|it| it.text("coordinator_session_id"));
            retire(room.sql, &id, session)?;
            let query = "UPDATE project_automation SET \
                         coordinator_session_id=NULL,updated_at=now() WHERE project_id=$1";
            room.sql.query(query, &[id.into()])?;
            Ok(())
        });
        write.await
    }

    /// Ends the teams of whoever no longer may have them. It does not depend on the session that
    /// led them nor on the switch of the collaboration.
    pub async fn close_all(&self, which: Which) -> Result<Closed> {
        let (project, own, reason) = match which {
            Which::Derived { project, reason } => (project, "delegation_project_id", reason),
            Which::Resident(project) => (
                project,
                "json_extract(plan,'$.resident_project_id')",
                "Se desactivó el asistente o la colaboración de este proyecto.".to_owned(),
            ),
        };
        let read = self.read(move |_, room| {
            let query = format!(
                "SELECT * FROM chat_team_plans WHERE {own} IS NOT NULL AND ($1 IS NULL OR \
                 {own}=$1) AND (state NOT IN ('paused','cancelled','completed') OR {})",
                holds_a_process()
            );
            Ok(room.sql.query(&query, &[Param::from(project.as_deref())])?)
        });
        let mut told = Closed::default();
        for plan in read.await? {
            let id = id_of(&plan);
            let failure = match self.close_one(&plan, &reason).await {
                Ok(uncertain) if uncertain.is_empty() => {
                    told.closed.push(id);
                    continue;
                }
                Ok(uncertain) => json!({
                    "reason": reason, "uncertain_members": uncertain, "profiles_revoked": true,
                }),
                Err(crate::Error::Refused(error)) => {
                    json!({ "reason": reason, "error": error.message })
                }
                Err(_) => json!({ "reason": reason, "error": "close_failed" }),
            };
            let trail = Trail {
                plan: id.clone(),
                actor: plan.text("created_by").map(str::to_owned),
                channel: plan.text("master_channel_id").map(str::to_owned),
                thread: plan.text("root_thread_id").map(str::to_owned),
            };
            let write =
                self.write(move |_, room| trail.note(room.sql, None, "close_failed", failure));
            let _ = write.await;
            told.failed.push(id);
        }
        Ok(told)
    }

    async fn close_one(&self, plan: &Row, reason: &str) -> Result<Vec<String>> {
        let leader = text(plan, "created_by");
        let leader = self.read(move |_, room| room.session(&leader)).await?;
        let leader = leader.ok_or_else(|| refused(409, NOBODY))?;
        self.cancel(plan, reason, &Coordinator::of(&leader)).await
    }

    /// What the leader would do by hand when the program of a member cannot go on with its
    /// conversation: another one in the same folder, with a note. Only of the process that failed.
    pub async fn start_over(&self, member: &str, failed: &str) -> Continued {
        let id = member.to_owned();
        let read = self.read(move |_, room| {
            let query = "SELECT m.id,m.team_id,m.prompt,m.runtime,p.created_by,\
                         p.delegation_project_id FROM chat_team_members m JOIN chat_team_plans p \
                         ON p.id=m.team_id WHERE m.id=$1";
            let Some(member) = one(room.sql, query, &[id.into()])? else {
                return Ok(None);
            };
            let leader = room.session(member.text("created_by").unwrap_or_default())?;
            Ok(leader.map(|leader| (member, leader)))
        });
        let found = match read.await {
            Ok(found) => found,
            Err(_) => return Continued::Failed,
        };
        let found = found.filter(|(member, leader)| {
            let kept = Data::new(member.json("runtime").ok().flatten());
            leader.text("closed_at").is_none()
                && leader.text("removed_at").is_none()
                && member.text("delegation_project_id").is_none()
                && generation(member).as_deref() == Some(failed)
                && kept.string("state").as_deref() == Some("failed")
        });
        let Some((member, leader)) = found else {
            return Continued::Refused;
        };
        let mut who = Coordinator::of(&leader);
        who.delegates = who.is_resident();
        let asked = |action: &str| -> Value {
            json!({
                "plan_id": member.text("team_id"), "member_id": member.text("id"),
                "expected_generation": failed, "action": action,
            })
        };
        let note = format!("{CONTINUED}\n{CONTINUATION}");
        let prompt = text(&member, "prompt");
        let prompt = [CONTINUED, CONTINUED_BEFORE]
            .iter()
            .fold(&*prompt, |it, mark| {
                it.split_once(mark).map_or(it, |(before, _)| before)
            });
        let left = LONGEST_PROMPT.saturating_sub(hub_js::utf16_len(&note) + 2);
        let prompt = head(prompt.trim_end(), left).to_string_lossy();
        let mut edit = asked("edit");
        edit["prompt"] = format!("{prompt}\n\n{note}").into();
        let done = match self.control(edit, who.clone()).await {
            Ok(_) => self.control(asked("clear"), who).await,
            Err(error) => Err(error),
        };
        match done {
            Ok(_) => Continued::Restarted,
            Err(crate::Error::Refused(error)) if [403, 409].contains(&error.status) => {
                Continued::Refused
            }
            Err(_) => Continued::Failed,
        }
    }

    /// A plan for the person that looks, whoever leads it.
    pub async fn plan_for_person(&self, plan: &str) -> Result<JsValue> {
        let plan = plan.to_owned();
        let read = self.read(move |_, room| {
            let query = "SELECT created_by FROM chat_team_plans WHERE id=$1";
            let row = one(room.sql, query, &[plan.as_str().into()])?;
            let row = row.ok_or_else(|| refused(404, "Plan inexistente."))?;
            let leader = room.session(row.text("created_by").unwrap_or_default())?;
            let leader = leader.ok_or_else(|| refused(409, NOBODY))?;
            super::view::view(room, &plan, &Coordinator::of(&leader)).map(Data::into_value)
        });
        read.await
    }
}

/// What the automation of the projects asks of the teams.
impl contract::Teams for Teams {
    fn lead<'a>(&'a self, project: &'a str) -> Reply<'a, ()> {
        Box::pin(async move {
            Self::lead(self, project).await?;
            Ok(())
        })
    }

    fn stop_leading<'a>(&'a self, project: &'a str) -> Reply<'a, ()> {
        Box::pin(async move { Ok(Self::stop_leading(self, project).await?) })
    }

    fn close_derived<'a>(
        &'a self,
        project: Option<&'a str>,
        reason: &'a str,
    ) -> Reply<'a, JsValue> {
        let which = Which::Derived {
            project: project.map(str::to_owned),
            reason: reason.to_owned(),
        };
        Box::pin(async move {
            let told = self.close_all(which).await?;
            let ids = |ids: Vec<String>| JsValue::Array(ids.into_iter().map(js).collect());
            Ok(object([
                ("closed", ids(told.closed)),
                ("failed", ids(told.failed)),
            ]))
        })
    }
}
