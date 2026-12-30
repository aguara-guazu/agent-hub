//! `interhub/services.ts`: what the tools and the routes ask of the channels between hubs. Every
//! decision of authority is taken with rows of the Hub, never from what was typed.

use std::collections::BTreeSet;

use hub_contracts::error::check;
use hub_contracts::interhub::{
    INTERHUB_CHANNEL_KIND, InterhubChatPayload, InterhubEscalation, InterhubEscalationResolution,
};
use hub_js::JsValue;

use super::chat::{self, Candidate, Round, identity_name};
use super::network;
use super::projects;
use super::replica::{ProjectImport, peer_text};
use super::transport::Interhub;
use crate::agents::access::channel_project;
use crate::agents::between_hubs::REMOTE;
use crate::agents::presence::presence;
use crate::data::{js, object as value, string as string_of};
use crate::error::{Error, Result};
use crate::presence::{ACTIVE_PLANS, session_project};
use crate::sharing::projects::Book;
use crate::sql::{exists, one, text};

const LEGACY_NOTICE: &str = "El canal se unió, pero el hub creador no confirmó la copia automática \
     del proyecto (versión anterior o sin respuesta). Si el canal pertenece a un proyecto \
     compartido, pide al creador que lo comparta con tu hub y asígnalo con \
     chat_interhub_assign_project.";
const UNAVAILABLE_NOTICE: &str = "El canal se unió, pero el hub creador no pudo compartir su \
     proyecto. Revisa en el hub creador los permisos, el conflicto o el estado del proyecto; no \
     hace falta generar otro código.";
const UNUSABLE: &str = "El proyecto indicado no es un proyecto compartido activo de este hub. \
     Compártelo y reintenta, o crea el canal sin proyecto.";
const LEFT_WITHOUT: &str = "El proyecto indicado no es un proyecto compartido activo de este hub; \
     el canal quedó sin proyecto hasta que se asigne uno compartido.";
const NO_CHANNEL: &str = "Canal entre hubs inexistente.";

/// The local session that asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub id: String,
    /// Its channel on this hub.
    pub channel_id: String,
    /// Its nickname, or else its label.
    pub name: String,
}

fn interhub_channel(book: &Book<'_, '_>, channel: &str) -> Result<Option<hub_store::Row>> {
    one(
        book.sql,
        "SELECT * FROM chat_channels WHERE id=$1 AND kind=$2 AND deleted_at IS NULL",
        &[channel.into(), INTERHUB_CHANNEL_KIND.into()],
    )
}

fn local_id(book: &Book<'_, '_>) -> Result<String> {
    Ok(book.identity()?.public().id.clone())
}

fn hubs_to_ask(book: &Book<'_, '_>, channel: &str, local: &str) -> Result<Vec<Candidate>> {
    Ok(network::list_hubs(book, channel, local)?
        .into_iter()
        .filter(|(id, _, is_local, _)| !is_local && id != local)
        .map(|(id, _, _, online)| Candidate { id, online })
        .collect())
}

fn project_of_channel(book: &Book<'_, '_>, channel: &str) -> Result<Option<String>> {
    let row = one(
        book.sql,
        "SELECT project_id FROM chat_channels WHERE id=$1",
        &[channel.into()],
    )?;
    Ok(row
        .and_then(|row| row.text("project_id").map(str::to_owned))
        .filter(|project| !project.is_empty()))
}

/// The project for the copy of a channel: the one named, which must be of this hub, or the single
/// one the local channels of the caller work on.
fn requested_project(
    book: &Book<'_, '_>,
    caller: &str,
    named: Option<&str>,
) -> Result<Option<String>> {
    if let Some(named) = named {
        let known = exists(
            book.sql,
            "SELECT 1 FROM entities WHERE id=$1 AND kind='project'",
            &[named.into()],
        )?;
        check(known, "Proyecto inexistente en este hub.", 404)?;
        return Ok(Some(named.to_owned()));
    }
    let led = book.sql.query(
        "SELECT id FROM chat_channels WHERE leader_id=$1 AND kind<>$2 AND closed_at IS NULL AND \
         deleted_at IS NULL",
        &[caller.into(), INTERHUB_CHANNEL_KIND.into()],
    )?;
    let mut found = BTreeSet::new();
    found.extend(session_project(book.sql, caller)?.filter(|project| !project.is_empty()));
    for row in &led {
        let project = channel_project(book.sql, &text(row, "id"))?;
        found.extend(project.filter(|project| !project.is_empty()));
    }
    Ok(match found.len() {
        1 => found.pop_first(),
        _ => None,
    })
}

/// Adds or takes away an agent of this hub from a channel between hubs.
fn local_agent(
    book: &Book<'_, '_>,
    local: &str,
    caller: &str,
    channel: &str,
    session: &str,
    add: bool,
) -> Result<JsValue> {
    let sql = book.sql;
    let found = one(
        sql,
        "SELECT * FROM chat_channels WHERE id=$1 AND kind=$2 AND closed_at IS NULL AND deleted_at \
         IS NULL",
        &[channel.into(), INTERHUB_CHANNEL_KIND.into()],
    )?;
    check(found.is_some(), NO_CHANNEL, 404)?;
    let own = found.as_ref().and_then(|row| row.text("leader_id")) == Some(caller)
        && exists(
            sql,
            "SELECT 1 FROM interhub_members WHERE channel_id=$1 AND hub_id=$2 AND removed_at IS \
             NULL AND leader_session_id=$3",
            &[channel.into(), local.into(), caller.into()],
        )?;
    let denied = "Sólo el líder de tu hub en el canal puede sumar o quitar agentes locales.";
    check(own, denied, 403)?;
    check(
        session != caller,
        "Ya participás del canal como líder de tu hub.",
        400,
    )?;
    let answer = |associated: bool| {
        value([
            ("channel_id", js(channel)),
            ("session_id", js(session)),
            ("associated", JsValue::Bool(associated)),
        ])
    };
    if !add {
        let removed = sql.query(
            "UPDATE interhub_local_agents SET removed_at=now(),removed_by=$3 WHERE channel_id=$1 \
             AND session_id=$2 AND removed_at IS NULL RETURNING session_id",
            &[channel.into(), session.into(), caller.into()],
        )?;
        if !removed.is_empty() {
            sql.query(
                "UPDATE chat_deliveries SET cancelled_at=now(),error='Agente quitado del canal \
                 entre hubs' WHERE recipient_id=$1 AND handled_at IS NULL AND cancelled_at IS \
                 NULL\n            AND message_id IN (SELECT m.id FROM chat_messages m JOIN \
                 chat_threads t ON t.id=m.thread_id WHERE t.channel_id=$2)",
                &[session.into(), channel.into()],
            )?;
        }
        return Ok(answer(false));
    }
    let target = one(
        sql,
        "SELECT * FROM chat_sessions WHERE id=$1",
        &[session.into()],
    )?;
    let open = target.as_ref().is_some_and(|target| {
        let filled = |name: &str| target.text(name).is_some_and(|value| !value.is_empty());
        let kind = target.text("cli_kind");
        kind != Some(REMOTE)
            && kind != Some("hub")
            && filled("nickname")
            && !filled("closed_at")
            && !filled("removed_at")
    });
    check(
        open,
        "La sesión no es un agente abierto y con nick de este hub.",
        404,
    )?;
    // Same project as the channel or as its leader here, or a member of a team the leader runs.
    let project = session_project(sql, session)?.filter(|project| !project.is_empty());
    let channel_has = found
        .as_ref()
        .and_then(|row| row.text("project_id"))
        .map(str::to_owned);
    let same = match &project {
        Some(project) => {
            channel_has.as_deref() == Some(project.as_str())
                || session_project(sql, caller)?.as_ref() == Some(project)
        }
        None => false,
    };
    let teammate = !same
        && exists(
            sql,
            &format!(
                "SELECT 1 FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id\n          \
                 WHERE p.created_by=$1 AND m.session_id=$2 AND m.state='joined' AND p.state IN \
                 ({ACTIVE_PLANS}) LIMIT 1"
            ),
            &[caller.into(), session.into()],
        )?;
    check(
        same || teammate,
        "Sólo podés sumar agentes de tu mismo proyecto o miembros de un equipo activo que \
         coordinás.",
        403,
    )?;
    sql.query(
        "INSERT INTO interhub_local_agents(channel_id,session_id,added_by) VALUES($1,$2,$3)\n          \
         ON CONFLICT(channel_id,session_id) DO UPDATE SET \
         added_by=excluded.added_by,added_at=now(),removed_by=NULL,removed_at=NULL",
        &[channel.into(), session.into(), caller.into()],
    )?;
    Ok(answer(true))
}

struct Agent {
    id: String,
    label: String,
    cli_kind: String,
    leader: bool,
    state: String,
}

/// The hubs of a channel with their agents. The role comes from the leader of each hub, so at most
/// one per hub is shown as such.
fn roster(book: &Book<'_, '_>, channel: &str) -> Result<JsValue> {
    let identity = book.identity()?;
    let local = identity.public().id.clone();
    let members = book.sql.query(
        "SELECT hub_id,peer_identity,leader_session_id,leader_label FROM interhub_members WHERE \
         channel_id=$1 AND removed_at IS NULL ORDER BY hub_id=$2 DESC,joined_at,hub_id",
        &[channel.into(), local.as_str().into()],
    )?;
    let mut hubs = Vec::new();
    let mut total = 0_usize;
    for member in &members {
        let hub = text(member, "hub_id");
        let own = hub == local;
        let leader = member
            .text("leader_session_id")
            .filter(|leader| !leader.is_empty())
            .map(str::to_owned);
        let mut agents: Vec<Agent> = if own {
            chat::local_agents(book.sql, channel, leader.as_deref())?
                .iter()
                .map(|row| Agent {
                    id: text(row, "id"),
                    label: row
                        .text("nickname")
                        .or_else(|| row.text("label"))
                        .unwrap_or_default()
                        .to_owned(),
                    cli_kind: text(row, "cli_kind"),
                    leader: leader.as_deref() == Some(text(row, "id").as_str()),
                    state: presence(row, book.now_ms).state,
                })
                .collect()
        } else {
            let rows = book.sql.query(
                "SELECT session_id,label,cli_kind,state FROM interhub_remote_sessions WHERE \
                 channel_id=$1 AND hub_id=$2 ORDER BY occurred_at,session_id",
                &[channel.into(), hub.as_str().into()],
            )?;
            let mut agents: Vec<Agent> = rows
                .iter()
                .map(|row| Agent {
                    id: text(row, "session_id"),
                    label: text(row, "label"),
                    cli_kind: text(row, "cli_kind"),
                    leader: leader.as_deref() == Some(text(row, "session_id").as_str()),
                    state: text(row, "state"),
                })
                .collect();
            if let Some(leader) = &leader
                && !agents.iter().any(|agent| agent.id == *leader)
            {
                agents.push(Agent {
                    id: leader.clone(),
                    label: text(member, "leader_label"),
                    cli_kind: "unknown".to_owned(),
                    leader: true,
                    state: "unknown".to_owned(),
                });
            }
            agents
        };
        agents.sort_by_key(|agent| !agent.leader);
        total += agents.len();
        let name = match own {
            true => identity.public().name.clone(),
            false => identity_name(member).unwrap_or_else(|| text(member, "leader_label")),
        };
        let leads = agents.iter().find(|agent| agent.leader);
        let leads = leads.map_or(JsValue::Null, |agent| js(agent.id.as_str()));
        let count = agents.len();
        let agents = agents
            .into_iter()
            .map(|agent| {
                let role = if agent.leader { "leader" } else { "member" };
                value([
                    ("id", js(agent.id)),
                    ("label", js(agent.label)),
                    ("cli_kind", js(agent.cli_kind)),
                    ("role", js(role)),
                    ("state", js(agent.state)),
                ])
            })
            .collect();
        #[allow(clippy::cast_precision_loss)]
        hubs.push(value([
            ("id", js(hub)),
            ("name", js(name)),
            ("is_local", JsValue::Bool(own)),
            ("agent_count", JsValue::Number(count as f64)),
            ("leader_id", leads),
            ("agents", JsValue::Array(agents)),
        ]));
    }
    #[allow(clippy::cast_precision_loss)]
    Ok(value([
        ("hub_count", JsValue::Number(hubs.len() as f64)),
        ("agent_count", JsValue::Number(total as f64)),
        ("hubs", JsValue::Array(hubs)),
    ]))
}

fn joined_answer(
    channel: &str,
    hub: &str,
    project: Option<&str>,
    notice: Option<&str>,
    pending: Option<&str>,
) -> JsValue {
    let mut entries = vec![
        ("channel_id".into(), js(channel)),
        ("hub_id".into(), js(hub)),
        ("project_id".into(), project.map_or(JsValue::Null, js)),
    ];
    if let Some(notice) = notice {
        entries.push(("project_notice".into(), js(notice)));
    }
    if let Some(pending) = pending {
        entries.push(("pending_project_id".into(), js(pending)));
    }
    JsValue::Object(entries)
}

impl Interhub {
    async fn leads(&self, channel: &str, caller: &str) -> Result<bool> {
        let local = self.replica.local().await?;
        let (channel, caller) = (channel.to_owned(), caller.to_owned());
        self.replica
            .write(move |book| projects::leads(book.sql, &channel, &local, &caller))
            .await
    }

    async fn channel_exists(&self, channel: &str) -> Result<()> {
        let id = channel.to_owned();
        let found = self
            .replica
            .write(move |book| Ok(interhub_channel(book, &id)?.is_some()))
            .await?;
        Ok(check(found, NO_CHANNEL, 404)?)
    }

    async fn set_pending(&self, channel: &str, pending: Option<(String, String)>) -> Result<()> {
        let channel = channel.to_owned();
        self.replica
            .write(move |book| {
                let pending = pending
                    .as_ref()
                    .map(|(project, reason)| (project.as_str(), reason.as_str()));
                network::set_pending(book, &channel, pending)
            })
            .await
    }

    /// Creates a channel this hub is the creator of, and the code others join it with.
    pub async fn create_channel(
        &self,
        caller: &Caller,
        name: &str,
        project: Option<&str>,
        role: Option<&str>,
    ) -> Result<JsValue> {
        let named = project.filter(|named| !named.is_empty());
        let (who, asked) = (caller.id.clone(), named.map(str::to_owned));
        let requested = self
            .replica
            .write(move |book| requested_project(book, &who, asked.as_deref()))
            .await?;
        let local = self.replica.local().await?;
        let usable = match &requested {
            Some(requested) => self.replica.usable(requested.clone(), vec![local]).await?,
            None => false,
        };
        check(named.is_none() || usable, UNUSABLE, 422)?;
        let project = requested.clone().filter(|_| usable);
        let role = role.unwrap_or("owner").to_owned();
        let (who, name, chosen, part) = (
            caller.id.clone(),
            name.to_owned(),
            project.clone(),
            role.clone(),
        );
        let (channel, code) = self
            .replica
            .write(move |book| network::create_channel(book, &who, &name, chosen.as_deref(), &part))
            .await?;
        let (id, stored) = (channel.clone(), code.expose().to_owned());
        self.replica
            .write(move |book| network::save_code(book, &id, &stored))
            .await?;
        self.topics_changed();
        let mut entries = vec![
            ("channel_id".into(), js(channel)),
            ("code".into(), js(code.expose())),
            ("role".into(), js(role)),
            (
                "project_id".into(),
                project.as_deref().map_or(JsValue::Null, js),
            ),
        ];
        if requested.is_some() && project.is_none() {
            entries.push(("project_notice".into(), js(LEFT_WITHOUT)));
        }
        Ok(JsValue::Object(entries))
    }

    /// Joins the channel of another hub as this hub, with its local leader.
    pub async fn join_channel(
        &self,
        caller: &Caller,
        code: &str,
        project: Option<&str>,
    ) -> Result<JsValue> {
        let (own, who) = (caller.channel_id.clone(), caller.id.clone());
        let leads = self
            .replica
            .write(move |book| {
                exists(
                    book.sql,
                    "SELECT 1 FROM chat_channels WHERE id=$1 AND leader_id=$2 AND kind<>$3",
                    &[own.into(), who.into(), INTERHUB_CHANNEL_KIND.into()],
                )
            })
            .await?;
        check(
            leads,
            "Sólo el líder de tu canal local puede unir tu hub a un canal entre hubs.",
            403,
        )?;
        check(
            self.has_network(),
            "La red P2P entre hubs no está disponible en este servicio.",
            503,
        )?;
        // Looked up before the wait so that an unknown project fails at once.
        let explicit = match project.filter(|named| !named.is_empty()) {
            Some(named) => {
                let (who, named) = (caller.id.clone(), named.to_owned());
                self.replica
                    .write(move |book| requested_project(book, &who, Some(&named)))
                    .await?
            }
            None => None,
        };
        let completed = self
            .join((caller.id.clone(), caller.name.clone()), code)
            .await?;
        let channel = completed.joined.channel_id.clone();
        let hub = completed.joined.hub_id.clone();
        let status = completed
            .transfer
            .as_ref()
            .and_then(|transfer| string_of(transfer.get("status")));
        if status
            .as_deref()
            .is_some_and(|status| status != "invitation")
        {
            let _ = self.set_pending(&channel, None).await;
        }
        // The channel is joined whatever happens to the project; the package stays in this scope.
        let packet = completed
            .transfer
            .as_ref()
            .filter(|_| status.as_deref() == Some("invitation"))
            .and_then(|transfer| transfer.get("packet").cloned());
        let imported = match packet {
            Some(packet) => Some(
                self.replica
                    .import_project(&channel, &caller.id, packet, explicit.is_none())
                    .await?,
            ),
            None => None,
        };
        let (mut notice, mut pending) = (None, None);
        match &imported {
            Some(
                ProjectImport::Pending(project, message) | ProjectImport::Failed(project, message),
            ) => (notice, pending) = (Some(message.clone()), Some(project.clone())),
            Some(ProjectImport::Superseded(_)) => {
                let id = channel.clone();
                let current = self
                    .replica
                    .write(move |book| network::pending_project(book, &id))
                    .await?;
                if let Some((project, reason)) = current {
                    (notice, pending) = (Some(reason), project);
                }
            }
            _ if status.as_deref() == Some("unavailable") => {
                notice = Some(UNAVAILABLE_NOTICE.to_owned());
            }
            _ => {}
        }
        if let Some(explicit) = explicit {
            return self
                .join_into(caller, &channel, &hub, explicit, notice, pending)
                .await;
        }
        let resolved = match &imported {
            Some(ProjectImport::Accepted(project)) => Some(project.clone()),
            _ => {
                let resolved = self.replica.backfill(Some(channel.clone())).await?;
                resolved.into_iter().next().map(|(_, project)| project)
            }
        };
        if resolved.is_none() && notice.is_none() && completed.legacy {
            notice = Some(LEGACY_NOTICE.to_owned());
        }
        let id = channel.clone();
        let actual = self
            .replica
            .write(move |book| project_of_channel(book, &id))
            .await?;
        let project = resolved.or(actual).or(completed.joined.project_id);
        Ok(joined_answer(
            &channel,
            &hub,
            project.as_deref(),
            notice.as_deref(),
            pending.as_deref(),
        ))
    }

    /// The end of a join that named its project, which must be shared with every hub of the
    /// channel.
    async fn join_into(
        &self,
        caller: &Caller,
        channel: &str,
        hub: &str,
        explicit: String,
        notice: Option<String>,
        pending: Option<String>,
    ) -> Result<JsValue> {
        let local = self.replica.local().await?;
        let (who, id, chosen) = (caller.id.clone(), channel.to_owned(), explicit.clone());
        let assigned = self
            .replica
            .write(move |book| projects::assign(book.sql, &local, &who, &id, &chosen, book.now_ms))
            .await;
        let Err(error) = assigned else {
            let _ = self.set_pending(channel, None).await;
            self.replica.chat.changed();
            return Ok(joined_answer(channel, hub, Some(&explicit), None, None));
        };
        let id = channel.to_owned();
        let actual = self
            .replica
            .write(move |book| project_of_channel(book, &id))
            .await?;
        if actual.as_deref() == Some(explicit.as_str()) {
            let _ = self.set_pending(channel, None).await;
            self.replica.chat.changed();
            return Ok(joined_answer(channel, hub, Some(&explicit), None, None));
        }
        // The join stays: the actual association is reported and another one never replaced.
        let detail = match &error {
            Error::Refused(error) => peer_text(&error.message),
            Error::Store(_) => "error desconocido.".to_owned(),
        };
        let failed = format!(
            "El canal se unió, pero no se pudo asociar al proyecto indicado: {detail} Asígnalo \
             después con chat_interhub_assign_project."
        );
        drop((notice, pending));
        if actual.is_none() {
            let _ = self
                .set_pending(channel, Some((explicit.clone(), failed.clone())))
                .await;
        }
        let waiting = actual.is_none().then_some(explicit.as_str());
        Ok(joined_answer(
            channel,
            hub,
            actual.as_deref(),
            Some(&failed),
            waiting,
        ))
    }

    /// Channels between hubs without a project, with the ones each could take.
    pub async fn list_orphans(&self) -> Result<Vec<JsValue>> {
        self.replica.ready().await;
        self.replica
            .write(|book| projects::orphans(book.sql, || local_id(book), book.now_ms))
            .await
    }

    pub async fn assign_project(
        &self,
        caller: &Caller,
        channel: &str,
        project: &str,
    ) -> Result<JsValue> {
        self.replica.ready().await;
        let local = self.replica.local().await?;
        let (who, id, chosen) = (caller.id.clone(), channel.to_owned(), project.to_owned());
        self.replica
            .write(move |book| projects::assign(book.sql, &local, &who, &id, &chosen, book.now_ms))
            .await?;
        self.replica.chat.changed();
        Ok(value([
            ("channel_id", js(channel)),
            ("project_id", js(project)),
        ]))
    }

    pub async fn local_agent(
        &self,
        caller: &Caller,
        channel: &str,
        session: &str,
        add: bool,
    ) -> Result<JsValue> {
        let local = self.replica.local().await?;
        let (who, channel, session) = (caller.id.clone(), channel.to_owned(), session.to_owned());
        let answer = self
            .replica
            .write(move |book| local_agent(book, &local, &who, &channel, &session, add))
            .await?;
        self.replica.chat.changed();
        Ok(answer)
    }

    /// A new code with the role `role`, or the revocation of the one there is.
    pub async fn rotate_code(
        &self,
        caller: &Caller,
        channel: &str,
        regenerate: bool,
        role: Option<&str>,
    ) -> Result<JsValue> {
        let role = role.unwrap_or("owner").to_owned();
        let (who, id, part) = (
            caller.id.clone(),
            channel.to_owned(),
            regenerate.then(|| role.clone()),
        );
        let rotated = self
            .replica
            .write(move |book| network::rotate_code(book, &who, &id, part.as_deref()))
            .await?;
        let action = if regenerate { "regenerated" } else { "revoked" };
        self.code_changed(channel, action, rotated.generation)
            .await?;
        Ok(match rotated.code {
            Some(code) => value([("code", js(code.expose())), ("role", js(role))]),
            None => value([("revoked", JsValue::Bool(true))]),
        })
    }

    /// `None` for a channel there is not, or that is not of the project asked for.
    pub async fn roster(
        &self,
        channel: &str,
        project: Option<Option<String>>,
    ) -> Result<Option<JsValue>> {
        let channel = channel.to_owned();
        self.replica
            .write(move |book| {
                if interhub_channel(book, &channel)?.is_none() {
                    return Ok(None);
                }
                if let Some(project) = project
                    && channel_project(book.sql, &channel)? != project
                {
                    return Ok(None);
                }
                roster(book, &channel).map(Some)
            })
            .await
    }

    /// The escalations waiting for the leader of this hub in a channel.
    pub async fn pending_escalations(&self, channel: &str) -> Result<JsValue> {
        let local = self.replica.local().await?;
        let channel = channel.to_owned();
        self.replica
            .write(move |book| {
                let rows = book.sql.query(
                    "SELECT id,thread_id,question_message_id,escalated_at FROM \
                     interhub_escalations WHERE channel_id=$1 AND next_hub_id=$2 AND answered_at \
                     IS NULL ORDER BY escalated_at",
                    &[channel.into(), local.into()],
                )?;
                let fields = ["id", "thread_id", "question_message_id", "escalated_at"];
                Ok(JsValue::Array(
                    rows.iter()
                        .map(|row| value(fields.map(|name| (name, js(text(row, name))))))
                        .collect(),
                ))
            })
            .await
    }

    /// Publishes a committed round, or undoes it so that it is tried again.
    async fn publish_round(&self, round: Round) -> Result<()> {
        let payload = InterhubChatPayload::Escalation {
            escalation: InterhubEscalation {
                id: round.id.clone(),
                thread_id: round.thread_id.clone(),
                question_message_id: round.question_message_id.clone(),
                from_hub_id: round.from.clone(),
                to_hub_id: round.target.clone(),
                created_at: round.at.clone(),
            },
        };
        let published = self.publish(&round.channel_id, &payload).await;
        if published.is_err() {
            self.replica
                .write(move |book| chat::undo_round(book.sql, &round))
                .await?;
        }
        published
    }

    /// Asks the next hub about a question of the caller that got no answer in time.
    pub async fn escalate(
        &self,
        caller: &Caller,
        channel: &str,
        thread: &str,
        message: &str,
    ) -> Result<JsValue> {
        self.channel_exists(channel).await?;
        let leads = self.leads(channel, &caller.id).await?;
        check(
            leads,
            "Sólo el líder de tu hub en el canal puede escalar.",
            403,
        )?;
        let local = self.replica.local().await?;
        let (who, id, thread, message) = (
            caller.id.clone(),
            channel.to_owned(),
            thread.to_owned(),
            message.to_owned(),
        );
        let round = self
            .replica
            .write(move |book| {
                let hubs = hubs_to_ask(book, &id, &local)?;
                chat::escalate(book, &who, &id, &thread, &message, &local, hubs)
            })
            .await?;
        let Some(round) = round else {
            return Ok(value([("no_other_hub", JsValue::Bool(true))]));
        };
        let answer = value([
            ("delegated_to_hub_id", js(round.target.as_str())),
            ("escalation_id", js(round.id.as_str())),
        ]);
        self.publish_round(round).await?;
        self.replica.chat.changed();
        Ok(answer)
    }

    /// Marks an escalation answered for every hub.
    pub async fn resolve_escalation(
        &self,
        caller: &Caller,
        channel: &str,
        thread: &str,
        escalation: &str,
    ) -> Result<JsValue> {
        self.channel_exists(channel).await?;
        let leads = self.leads(channel, &caller.id).await?;
        check(
            leads,
            "Sólo el líder de un hub miembro puede resolver una escalada.",
            403,
        )?;
        let local = self.replica.local().await?;
        let (id, thread, asked) = (channel.to_owned(), thread.to_owned(), escalation.to_owned());
        let resolved_at = self
            .replica
            .write(move |book| chat::resolve(book, &id, &thread, &asked))
            .await?;
        let done = value([("resolved", JsValue::Bool(true))]);
        let Some(resolved_at) = resolved_at else {
            return Ok(done);
        };
        let payload = InterhubChatPayload::EscalationResolved {
            resolution: InterhubEscalationResolution {
                escalation_id: escalation.to_owned(),
                hub_id: local,
                resolved_at: resolved_at.clone(),
            },
        };
        if let Err(error) = self.publish(channel, &payload).await {
            let asked = escalation.to_owned();
            self.replica
                .write(move |book| {
                    book.sql.query(
                        "UPDATE interhub_escalations SET answered_at=NULL,updated_at=now() WHERE \
                         id=$1 AND answered_at=$2",
                        &[asked.into(), resolved_at.into()],
                    )?;
                    Ok(())
                })
                .await?;
            return Err(error);
        }
        self.replica.chat.changed();
        Ok(done)
    }

    /// Moves to the next hub every unanswered escalation of this hub whose round is over. Nothing
    /// while sharing is off. Returns the rounds told and the ones that failed.
    pub async fn sweep_escalations(&self) -> Result<(usize, usize)> {
        if !self.replica.enabled() {
            return Ok((0, 0));
        }
        let (cutoff, due) = self
            .replica
            .write(|book| chat::due_rounds(book.sql, book.now_ms))
            .await?;
        if due.is_empty() {
            return Ok((0, 0));
        }
        let local = self.replica.local().await?;
        let (mut rounds, mut failed) = (0, 0);
        for escalation in due {
            let (cutoff, local) = (cutoff.clone(), local.clone());
            let round = self
                .replica
                .write(move |book| {
                    chat::sweep_round(book, &escalation, &cutoff, &local, |channel| {
                        hubs_to_ask(book, channel, &local)
                    })
                })
                .await;
            let told = match round {
                Ok(Some(round)) => self.publish_round(round).await.map(|()| true),
                Ok(None) => Ok(false),
                Err(error) => Err(error),
            };
            match told {
                Ok(told) => rounds += usize::from(told),
                Err(_) => failed += 1,
            }
        }
        if rounds > 0 {
            self.replica.chat.changed();
        }
        Ok((rounds, failed))
    }

    /// Releases and assigns projects by the current policies; also what each start runs once.
    pub async fn ready(&self) {
        self.replica.ready().await;
    }

    /// For the deletion of a project, within its transaction.
    pub fn release_project(&self, sql: &hub_store::Transaction<'_>, project: &str) -> Result<()> {
        let now = self.replica.store.context.clock.now_ms();
        for channel in projects::release_deleted(sql, project, now)? {
            let line = format!("interhub: project of channel {channel} unlinked (project deleted)");
            self.replica.store.context.signals.log(&line);
        }
        Ok(())
    }
}
