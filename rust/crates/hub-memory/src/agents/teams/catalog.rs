//! What a coordinator needs to know before it proposes a team: whether it may, where, and with
//! which programs and models.

use std::sync::LazyLock;

use hub_contracts::schema::{Schema, string};
use hub_js::JsValue;
use hub_js::path::realpath_promises;
use hub_store::{Param, Row};
use serde_json::{Value, json};

use super::super::keyed;
use super::super::room::{date, field, open};
use super::Teams;
use super::rules::Coordinator;
use super::workspaces::Workspace;
use crate::data::{Data, js};
use crate::error::Result;
use crate::module::Reply;
use crate::sql::{one, text};

pub static CATALOG: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![(
        "repository_path",
        string().min(1).max(4000).optional(),
    )])
});

const DESIGNATE: &str =
    "The person can designate this session in Colaboración → Agentes → Designar coordinador.";

/// The programs and models that the machine has.
pub trait Catalog: Send + Sync {
    fn view(&self) -> Reply<'_, JsValue>;

    /// What was chosen with `capabilities`: its program and its model, as they are listed. Refuses
    /// a model that is not, or an effort that it does not take.
    fn validate<'a>(
        &'a self,
        cli: &'a str,
        model: &'a str,
        effort: Option<&'a str>,
    ) -> Reply<'a, JsValue>;
}

struct Blocker {
    code: &'static str,
    message: String,
    next: String,
}

impl Blocker {
    fn new(code: &'static str, message: impl Into<String>, next: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            next: next.into(),
        }
    }
}

fn reasons(blockers: &[Blocker]) -> Option<String> {
    let all: Vec<_> = blockers.iter().map(|it| it.message.as_str()).collect();
    (!all.is_empty()).then(|| all.join(" "))
}

impl Teams {
    /// The one that the person prefers for a new team.
    pub async fn preferred(&self) -> Result<&'static str> {
        if (self.0.priority)() {
            return Ok("hub");
        }
        let read = self.read(|_, room| {
            let query = "SELECT value FROM settings WHERE key='team_backend'";
            let row = one(room.sql, query, &[])?;
            let value = row.as_ref().map(|row| row.json("value")).transpose()?;
            let value = crate::data::string(value.flatten());
            Ok(match value.as_deref() {
                Some("native") => "native",
                _ => "hub",
            })
        });
        read.await
    }

    pub async fn prefer(&self, backend: &str) -> Result<()> {
        let value = js(backend);
        let write = self.write(move |_, room| {
            let query = "INSERT INTO settings(key,value) VALUES('team_backend',$1) ON \
                         CONFLICT(key) DO UPDATE SET value=excluded.value";
            room.sql.query(query, &[Param::Json(value)])?;
            Ok(())
        });
        write.await
    }

    async fn place(&self, channel: Option<&Row>, chosen: Option<&str>) -> Result<Workspace> {
        let channel = channel.filter(|channel| open(channel));
        let closed = || super::super::room::refused(409, "El canal está cerrado.");
        let channel = channel.ok_or_else(closed)?;
        let own = text(channel, "path");
        let workspaces = &self.0.runtime.workspaces;
        let found = workspaces.find(chosen.unwrap_or(&own)).await?;
        if chosen.is_none() {
            let real = realpath_promises(own.as_ref())?;
            let message = "El backend devolvió otro espacio de trabajo.";
            let same = *found.path == *real.to_string_lossy();
            hub_contracts::error::check(same, message, 409)?;
        }
        Ok(found)
    }

    pub(super) async fn catalog(&self, who: &Coordinator, chosen: Option<&str>) -> Result<JsValue> {
        let catalog = self.0.catalog.view().await?;
        let id = who.channel.clone();
        let read = self.read(move |_, room| {
            let channel = room.channel(&id)?;
            let leader = channel.as_ref().and_then(|it| it.text("leader_id"));
            let leader = leader.map_or(Ok(None), |leader| room.session(leader))?;
            let offline = leader.is_some_and(|leader| {
                !open(&leader) || date(&leader, "lease_until") <= Some(room.now)
            });
            Ok((channel, offline))
        });
        let (channel, offline) = read.await?;
        let there = channel.as_ref();
        let is_open = there.is_some_and(open);
        let leader = there.and_then(|it| it.text("leader_id"));
        let dormant = there.is_some_and(super::super::room::dormant) && is_open;
        let mut blockers = Vec::new();
        if leader != Some(&who.id) && !dormant {
            let message = match offline {
                true => "El coordinador reconocido está desconectado; esta sesión es miembro.",
                false => "Esta sesión no es la coordinadora reconocida.",
            };
            let next = match (is_open, offline) {
                (true, _) => "New team: once the person authorizes it, create its channel with \
                     memory_chat_create_channel(task_key, name). Existing channel: the person can \
                     designate a coordinator in the UI."
                    .to_owned(),
                (false, true) => format!(
                    "{DESIGNATE} After more than 20 minutes without Hub-verified liveness of the \
                     leader, a same-project session outside Hub teams may use \
                     memory_chat_take_leadership."
                ),
                (false, false) => DESIGNATE.to_owned(),
            };
            blockers.push(Blocker::new("coordinator_required", message, next));
        }
        if dormant {
            let next = "Ask the person; if they authorize a channel, call \
                        memory_chat_create_channel(task_key, name).";
            let message = "La sesión no tiene un canal activo.";
            blockers.push(Blocker::new("channel_required", message, next));
        }
        let place = self.place(there, chosen).await;
        let workspace = match place {
            Ok(workspace) => Some(workspace),
            Err(error) => {
                let message = match error {
                    crate::Error::Refused(error) if error.status != 500 => error.message,
                    _ => "No se pudo consultar el espacio de trabajo.".to_owned(),
                };
                let next = "Check the path or pass repository_path; a non-Git local folder allows \
                            a virtual workspace.";
                blockers.push(Blocker::new("workspace_unavailable", message, next));
                None
            }
        };
        let available = workspace.is_some() && blockers.is_empty();
        let reason = reasons(&blockers);
        let mut told = match &catalog {
            JsValue::Object(_) => Some(Data::new(Some(&catalog))),
            _ => None,
        };
        if let Some(told) = &mut told {
            let programs = self
                .programs(told, available.then_some(()).ok_or(reason.as_deref()))
                .await;
            let launchable = programs.iter().any(|it| it.truthy("launchable"));
            if available && !launchable {
                let message = "Ninguna CLI confirmó los requisitos de lanzamiento.";
                let next = "Check each CLI launch_reason and installation.";
                blockers.push(Blocker::new("launcher_unavailable", message, next));
            }
            let programs = programs.into_iter().map(Data::into_value).collect();
            told.put("clis".into(), JsValue::Array(programs));
            let models = self.with_quota(told, who).await?;
            told.put("models".into(), models);
        }
        let ready = workspace.is_some() && blockers.is_empty();
        let preferred = self.preferred().await?;
        let mut readiness = json!({
            "ready": ready,
            "blockers": blockers.iter().map(|it| json!({
                "code": it.code, "message": it.message, "next_action": it.next,
            })).collect::<Vec<_>>(),
            "activation_required": dormant,
            "task_channel_available": is_open,
        });
        if is_open && !who.is_resident() {
            let next = "Ask the person before memory_chat_create_channel(session_key, task_key, \
                        name). The folder or worktree does not define the channel.";
            readiness["next_action"] = next.into();
        }
        readiness["coordinator_id"] = leader.into();
        readiness["coordinator_offline"] = offline.into();
        let mut context = json!({
            "provider": "hub", "orca_workspace_id": null,
            "workspace_id": workspace.as_ref().map(|it| &it.id), "workspace": workspace,
            "available": ready,
        });
        if let Some(reason) = reasons(&blockers) {
            context["reason"] = reason.into();
        }
        context["readiness"] = readiness;
        context["preferred_backend"] = preferred.into();
        Ok(match told {
            Some(mut told) => {
                told.set("launch_context", context);
                told.into_value()
            }
            None => crate::data::object([("catalog", catalog), ("launch_context", js(context))]),
        })
    }

    /// Each program with whether it can start now. `may` has why it cannot, whichever it is.
    async fn programs(&self, catalog: &Data, may: Result<(), Option<&str>>) -> Vec<Data> {
        let listed = |key: &str| match catalog.get(key) {
            Some(JsValue::Array(all)) => all.iter().map(|it| Data::new(Some(it))).collect(),
            _ => Vec::new(),
        };
        let models: Vec<Data> = listed("models");
        let mut programs: Vec<Data> = listed("clis");
        let refuse = |program: &mut Data, reason: Option<&str>| {
            program.set("launchable", false);
            match reason {
                Some(reason) => program.set("launch_reason", reason),
                None => drop(program.remove("launch_reason")),
            }
        };
        let mut asked = tokio::task::JoinSet::new();
        for (at, program) in programs.iter_mut().enumerate() {
            if !program.truthy("launchable") {
                continue;
            }
            if let Err(reason) = may {
                refuse(program, reason);
                continue;
            }
            let id = program.string("id");
            let model = models.iter().find(|it| it.string("cli") == id);
            let model = model.and_then(|it| it.string("id"));
            let known = id.filter(|id| ["kiro", "claude_code", "codex_cli"].contains(&&**id));
            let Some((id, model)) = known.zip(model) else {
                refuse(
                    program,
                    Some("No hay un modelo seleccionable para esta CLI."),
                );
                continue;
            };
            let teams = self.clone();
            asked.spawn(async move {
                let one = (&*id, &*model, None);
                (at, teams.0.runtime.preflight([one]).await)
            });
        }
        while let Some(told) = asked.join_next().await {
            let Ok((at, Err(error))) = told else {
                continue;
            };
            let message = match error.status {
                500 => {
                    "El adaptador no confirmó los requisitos de lanzamiento de esta CLI en la \
                     plataforma actual."
                }
                _ => &error.message,
            };
            if let Some(program) = programs.get_mut(at) {
                refuse(program, Some(message));
            }
        }
        programs
    }

    async fn with_quota(&self, catalog: &Data, who: &Coordinator) -> Result<JsValue> {
        let models = match catalog.get("models") {
            Some(JsValue::Array(models)) => models.clone(),
            _ => Vec::new(),
        };
        let who = who.clone();
        let read = self.read(move |own, room| {
            let mut told = Vec::with_capacity(models.len());
            for model in &models {
                let mut model = Data::new(Some(model));
                let whole = Value::Object(model.to_map());
                let quota = own.quota(room, &who, field(&whole, "cli"), field(&whole, "id"))?;
                let mut usage = Data::default();
                quota.add_to(&mut usage);
                model.put("usage".into(), usage.into_value());
                told.push(model.into_value());
            }
            Ok(JsValue::Array(told))
        });
        read.await
    }
}
