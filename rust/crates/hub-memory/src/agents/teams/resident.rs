//! The teams of the assistant of a project, which has no terminal: it may ask for something only
//! during one of its turns, and the project decides instead of the person.

use std::path::Path;
use std::sync::LazyLock;

use hub_contracts::error::{check, parse};
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, object};
use hub_js::JsValue;
use hub_js::path::{is_absolute, realpath_promises};
use hub_store::Param;
use serde_json::Value;

use super::super::access::iso;
use super::super::messages::SEND;
use super::super::room::{RESIDENT, Room, field, id_of, refused};
use super::super::threads::READ;
use super::members::{ANSWER, CONTROL};
use super::plans::{Approval, CLOSE, Invitation, LAUNCH, PREPARE, STATUS};
use super::rules::{Coordinator, Errand};
use super::{Inner, Teams};
use crate::data::{js, new_id, object as value};
use crate::error::Result;
use crate::presence::project_for_path;
use crate::sql::{jsons, one};

const NAME: &str = "Asistente de notificaciones";
/// What the hub already knows and that the assistant cannot say.
const KNOWN: [&str; 3] = ["session_key", "repository_path", "human_instruction"];
const PAUSED: &str = "Los equipos del asistente están pausados.";

static NOTHING: LazyLock<Schema> = LazyLock::new(|| object(Vec::new()).strict());
static CHOSEN: LazyLock<Schema> = LazyLock::new(|| LAUNCH.pick(&["plan_id", "digest"]));
static THREAD: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("plan_id", id()), ("thread_id", id())]));
static PAGE: LazyLock<Schema> = LazyLock::new(|| READ.pick(&["limit", "offset"]));
static MESSAGE: LazyLock<Schema> = LazyLock::new(|| {
    SEND.pick(&[
        "text",
        "mentions",
        "kind",
        "reply_to",
        "directive",
        "response_required",
        "request_id",
    ])
});

impl Inner {
    /// Its session, which is made the first time. The key of that session is kept nowhere.
    fn resident(&self, room: &Room<'_, '_>, errand: &Errand) -> Result<Coordinator> {
        let residents = self.runtime.residents.as_ref();
        let residents = residents.ok_or_else(|| refused(409, PAUSED))?;
        let (project, folder) = (errand.project.as_str(), errand.folder.as_str());
        residents.check(room.sql, project, false)?;
        let mapped = project_for_path(room.sql, Some(folder))?;
        let own = mapped.is_none_or(|mapped| mapped.id == project);
        check(own, "La carpeta pertenece a otro proyecto.", 403)?;
        let scope = format!("assistant:notifications:{project}");
        let query = "SELECT * FROM chat_channels WHERE scope_key=$1";
        let mut channel = one(room.sql, query, &[scope.as_str().into()])?;
        // A restored copy brings its sessions closed: its plans stay as history.
        let history =
            |it: &hub_store::Row| it.text("closed_at").is_some() && it.text("deleted_at").is_none();
        if let Some(closed) = channel.take_if(|it| history(it)) {
            let id = id_of(&closed);
            let query = "UPDATE chat_channels SET scope_key=$2 WHERE id=$1";
            let aside = format!("{scope}:closed:{id}");
            room.sql.query(query, &[id.into(), aside.into()])?;
        }
        (errand.is_current)()?;
        if channel.is_none() {
            let (id, session) = (new_id(), format!("resident:{}", new_id()));
            room.sql.query(
                "INSERT INTO chat_channels(id,project_id,path,name,scope_key,kind,activated_at) \
                 VALUES($1,$2,$3,$4,$5,'virtual',now())",
                &[
                    id.as_str().into(),
                    project.into(),
                    folder.into(),
                    NAME.into(),
                    scope.into(),
                ],
            )?;
            room.sql.query(
                "INSERT INTO chat_sessions(id,agent_id,key_hash,label,nickname,cli_kind,\
                 channel_id,state,capability,event_at) VALUES($1,$2,$3,$4,$4,'assistant',$5,\
                 'idle','resident_assistant',now())",
                &[
                    session.as_str().into(),
                    RESIDENT.into(),
                    Invitation::new()?.hash.into(),
                    NAME.into(),
                    id.as_str().into(),
                ],
            )?;
            let query = "UPDATE chat_channels SET leader_id=$2 WHERE id=$1 RETURNING *";
            channel = one(room.sql, query, &[id.into(), session.into()])?;
        }
        let valid = channel.filter(|channel| {
            channel.text("closed_at").is_none()
                && channel.text("deleted_at").is_none()
                && channel.text("project_id") == Some(project)
        });
        let message = "El canal del asistente ya no está vigente para este proyecto.";
        let channel = valid.ok_or_else(|| refused(403, message))?;
        let query = "SELECT * FROM chat_sessions WHERE id=$1 AND channel_id=$2 AND agent_id=$3 AND \
                     capability='resident_assistant' AND closed_at IS NULL AND removed_at IS NULL";
        let ids = [
            channel.text("leader_id").into(),
            channel.text("id").into(),
            RESIDENT.into(),
        ];
        let message = "El asistente ya no coordina el canal de este proyecto.";
        let session = one(room.sql, query, &ids)?.ok_or_else(|| refused(403, message))?;
        if channel.text("path") != Some(folder) {
            let query = "UPDATE chat_channels SET path=$2,updated_at=now() WHERE id=$1";
            room.sql
                .query(query, &[channel.text("id").into(), folder.into()])?;
        }
        let query = "UPDATE chat_sessions SET last_seen_at=now(),activity_at=now(),lease_until=$2 \
                     WHERE id=$1";
        let lease = iso(room.now + super::super::access::SESSION_LEASE_MS);
        room.sql
            .query(query, &[session.text("id").into(), lease.into()])?;
        (errand.is_current)()?;
        let mut who = Coordinator::of(&session);
        who.errand = Some(errand.clone());
        Ok(who)
    }
}

impl Teams {
    /// `errand` is of a turn that the hub already knows to be of the assistant.
    pub async fn for_resident(
        &self,
        mut errand: Errand,
        operation: &str,
        raw: Value,
    ) -> Result<JsValue> {
        (errand.is_current)()?;
        let runtime = &self.0.runtime;
        let may = runtime.residents.is_some() && runtime.is_enabled();
        check(may, PAUSED, 409)?;
        let known = KNOWN.iter().any(|key| raw.get(key).is_some());
        let message = "La identidad, la carpeta y la autorización las resuelve el Hub.";
        check(!known, message, 422)?;
        let is_whole = is_absolute(&errand.folder);
        let message = "El asistente necesita una carpeta local de proyecto.";
        check(is_whole, message, 409)?;
        let real = realpath_promises(Path::new(&errand.folder));
        let message = "La carpeta del asistente no está disponible.";
        let real = real.map_err(|_| refused(409, message))?;
        errand.folder = real.to_string_lossy().into_owned();
        let teams = self.clone();
        let operation = operation.to_owned();
        // Whoever asked may leave: what began is finished anyway.
        let done = tokio::spawn(async move { teams.resident(errand, &operation, raw).await });
        done.await.map_err(super::broken)?
    }

    async fn resident(&self, errand: Errand, operation: &str, raw: Value) -> Result<JsValue> {
        let project = errand.project.clone();
        let write = self.write(move |own, room| own.resident(room, &errand));
        let mut who = write.await?;
        let action = raw["action"].as_str().unwrap_or_default();
        who.delegates = match operation {
            "launch" | "answer" | "message" => true,
            "control" => ["start", "clear", "send"].contains(&action),
            _ => false,
        };
        self.master(&who).await?;
        let raw = Some(&raw);
        match operation {
            "list" => {
                let _: Value = parse(&NOTHING, raw)?;
                self.plans_of(&who).await
            }
            "catalog" => {
                let _: Value = parse(&NOTHING, raw)?;
                self.catalog(&who, None).await
            }
            "prepare" => self.prepare(parse(&PREPARE, raw)?, who).await,
            "launch" => {
                let input: Value = parse(&CHOSEN, raw)?;
                let (plan, digest) = (field(&input, "plan_id"), field(&input, "digest"));
                self.launch(plan, digest, Approval::Resident, who).await
            }
            "status" => {
                let input: Value = parse(&STATUS, raw)?;
                self.status(field(&input, "plan_id"), &who).await
            }
            "read" | "message" => {
                let thread: Value = parse(&THREAD, raw)?;
                self.in_thread(&who, &project, operation == "read", thread, raw)
                    .await
            }
            "control" => self.control(parse(&CONTROL, raw)?, who).await,
            "answer" => self.answer(parse(&ANSWER, raw)?, who).await,
            _ => {
                let input: Value = parse(&CLOSE, raw)?;
                let of = |key: &str| field(&input, key);
                self.close(of("plan_id"), of("digest"), of("reason"), who)
                    .await
            }
        }
    }

    async fn plans_of(&self, who: &Coordinator) -> Result<JsValue> {
        let ids = [&who.id, &who.channel].map(|id| Param::from(id.as_str()));
        let read = self.read(move |_, room| {
            let query = "SELECT id,digest,objective,state,created_at FROM chat_team_plans WHERE \
                         created_by=$1 AND master_channel_id=$2 ORDER BY state IN \
                         ('paused','cancelled','completed'),created_at DESC LIMIT 100";
            Ok(value([("items", jsons(&room.sql.query(query, &ids)?)?)]))
        });
        read.await
    }

    /// Reads or writes in a thread of one of its teams.
    async fn in_thread(
        &self,
        who: &Coordinator,
        project: &str,
        reads: bool,
        asked: Value,
        raw: Option<&Value>,
    ) -> Result<JsValue> {
        let (plan, thread) = (field(&asked, "plan_id"), field(&asked, "thread_id"));
        let ids = [plan, &who.id, &who.channel, thread].map(Param::from);
        let read = self.read(move |_, room| {
            let query = "SELECT 1 FROM chat_team_plans p JOIN chat_threads t ON \
                         t.channel_id=p.master_channel_id WHERE p.id=$1 AND p.created_by=$2 AND \
                         p.master_channel_id=$3 AND t.id=$4 AND \
                         coalesce(t.team_root_thread_id,t.id)=p.root_thread_id";
            let message = "El hilo no pertenece a un equipo del asistente en este proyecto.";
            Ok(check(room.has(query, &ids)?, message, 403)?)
        });
        read.await?;
        let mut body = raw.cloned().unwrap_or_default();
        if let Some(body) = body.as_object_mut() {
            body.remove("plan_id");
            body.remove("thread_id");
        }
        let schema = match reads {
            true => &PAGE,
            false => &MESSAGE,
        };
        let mut body: Value = parse(schema, Some(&body))?;
        body["thread_id"] = thread.into();
        if reads {
            body["project_id"] = project.into();
            return self.0.chat.call("chat_read", Some(&js(body)), None).await;
        }
        let (plan, own) = (plan.to_owned(), who.clone());
        let write = self.write(move |teams, room| {
            teams.authority(room, &plan, &own)?;
            let session = room.session(&own.id)?;
            let message = "El asistente ya no coordina el canal de este proyecto.";
            let session = session.ok_or_else(|| refused(403, message))?;
            room.send(&session, &body, None)
        });
        let sent = write.await?;
        self.0.chat.changed();
        Ok(sent)
    }
}
