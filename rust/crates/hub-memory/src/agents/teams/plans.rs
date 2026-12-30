//! A plan from its proposal to its end: what the person approves is what starts, once.

use std::pin::Pin;
use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hub_contracts::ContractError;
use hub_contracts::core::sha256;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::order::priority_context;
use hub_contracts::schema::{Schema, array, object, one_of, string};
use hub_js::JsValue;
use hub_js::path::realpath_promises;
use hub_store::{Param, Row};
use regress::Regex;
use serde_json::{Value, json};

use super::super::access::iso;
use super::super::guidance::RESIDENT_APPROVAL;
use super::super::keyed;
use super::super::room::{Room, field, id_of, refused};
use super::launch::{Assignment, LOGIN_REQUIRED, Unstarted};
use super::rules::{Coordinator, Trail, is_at, left, own_plan};
use super::view::view;
use super::workspaces::{VIRTUAL, Workspace};
use super::{Teams, broken};
use crate::data::{Data, hash, head, js, new_id};
use crate::error::Result;
use crate::sql::{one, text};

/// How long an invitation waits for whoever has to use it.
const INVITATION_MS: i64 = 30 * 60_000;
/// On a member whose process may still be there after it was told to leave.
pub(super) const STOP_UNCONFIRMED: &str = "stop_unconfirmed";
const NAME: &str = r"^[a-z0-9][a-z0-9-]{0,79}$";
const EFFORT: &str = r"^[a-z][a-z0-9_-]{0,39}$";
const DIGEST: &str = "^[a-f0-9]+$";

fn is_revision(value: &Value) -> Result<bool, &'static str> {
    static REVISION: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags("^[a-f0-9]{40,64}$", "i").ok());
    let text = value.as_str().unwrap_or_default();
    let is_hash = REVISION.as_ref().is_some_and(|it| it.find(text).is_some());
    Ok(is_hash || text == VIRTUAL)
}

fn has_no_twins(value: &Value) -> Result<bool, &'static str> {
    let members = value["members"].as_array().into_iter().flatten();
    let mut names: Vec<_> = members.map(|it| it["worktree_name"].as_str()).collect();
    let all = names.len();
    names.sort_unstable();
    names.dedup();
    Ok(names.len() == all)
}

pub(super) fn role() -> Schema {
    string().trim().min(1).max(200)
}

pub(super) fn task() -> Schema {
    string().trim().min(1).max(2000)
}

pub(super) fn prompt() -> Schema {
    string().trim().min(1).max(16_000)
}

pub static PREPARE: LazyLock<Schema> = LazyLock::new(|| {
    let member = object(vec![
        ("worktree_name", string().regex(NAME)),
        ("cli", one_of(&["kiro", "claude_code", "codex_cli"])),
        ("model", string().trim().min(1).max(300)),
        ("effort", string().regex(EFFORT).optional()),
        ("rationale", string().trim().min(1).max(2000).optional()),
        ("role", role()),
        ("task", task()),
        ("prompt", prompt()),
    ]);
    let revision = string().refine_with(is_revision, "Invalid input");
    keyed(vec![
        ("objective", string().trim().min(1).max(2000)),
        ("task_key", string().trim().min(1).max(200).optional()),
        ("base_revision", revision.optional()),
        ("repository_path", string().min(1).max(4000).optional()),
        ("members", array(member.strict()).min(1).max(20)),
    ])
    .refine_with(
        has_no_twins,
        "Cada miembro necesita un nombre de worktree distinto",
    )
});
pub static LAUNCH: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("plan_id", id()),
        ("digest", string().min(64).max(64).regex(DIGEST)),
        ("human_instruction", string().trim().min(1).max(4000)),
    ])
});
pub static STATUS: LazyLock<Schema> = LazyLock::new(|| keyed(vec![("plan_id", id())]));
pub static CLOSE: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("plan_id", id()),
        ("digest", string().min(64).max(64).regex(DIGEST)),
        ("reason", string().trim().min(1).max(1000)),
    ])
});

/// What a new member presents to join, and what the hub keeps of it.
pub(super) struct Invitation {
    pub token: String,
    pub hash: String,
}

impl Invitation {
    pub fn new() -> Result<Self> {
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(|_| ContractError::internal())?;
        let token = URL_SAFE_NO_PAD.encode(random);
        let hash = sha256(token.as_bytes());
        Ok(Self { token, hash })
    }

    pub fn expires(now: i64) -> String {
        iso(now + INVITATION_MS)
    }
}

/// The generation of the process of a member, as it is kept.
pub(super) fn generation(member: &Row) -> Option<String> {
    let runtime = member.json("runtime").ok().flatten()?;
    crate::data::string(runtime.get("generation"))
}

pub(super) fn some(member: &Row, name: &str) -> Option<String> {
    let text = member.text(name).filter(|text| !text.is_empty());
    text.map(str::to_owned)
}

/// Its model and its program, in the shape in which they are looked at.
fn needs(members: &[Value]) -> impl Iterator<Item = (&str, &str, Option<&str>)> {
    members
        .iter()
        .map(|it| (field(it, "cli"), field(it, "model"), it["effort"].as_str()))
}

/// Tells the team in its threads what was proposed.
fn seed(
    room: &Room<'_, '_>,
    who: &str,
    root: &str,
    document: &Value,
    members: &[Value],
) -> Result<()> {
    let add = |thread: &str, kind: &str, text: String| {
        let request = format!("team-seed:{thread}");
        room.sql.query(
            "INSERT INTO chat_messages(id,thread_id,author_id,text,request_id,request_hash,kind) \
             VALUES($1,$2,$3,$4,$5,$5,$6)",
            &[
                new_id().into(),
                thread.into(),
                who.into(),
                text.into(),
                request.into(),
                kind.into(),
            ],
        )
    };
    let base = field(document, "base_revision");
    let base = match base {
        VIRTUAL => "carpeta virtual".to_owned(),
        base => format!("commit {}", head(base, 8).to_string_lossy()),
    };
    let objective = head(field(document, "objective"), 2000).to_string_lossy();
    let mut lines = vec![
        "Equipo propuesto.".to_owned(),
        format!("Objetivo: {objective}"),
        format!("Base: {base}"),
        format!("Permisos: {}", field(document, "permissions")),
        "Miembros:".to_owned(),
    ];
    lines.extend(members.iter().map(|it| {
        let effort = it["effort"].as_str().filter(|effort| !effort.is_empty());
        let effort = effort.map(|effort| format!(" · esfuerzo {effort}"));
        format!(
            "- {}: {} · {}{} ({})",
            field(it, "role"),
            field(it, "cli"),
            field(it, "model"),
            effort.unwrap_or_default(),
            field(it, "worktree_name")
        )
    }));
    add(root, "proposal", lines.join("\n"))?;
    for it in members {
        let (role, name) = (field(it, "role"), field(it, "worktree_name"));
        let text = format!("{role} ({name}): {}", field(it, "task"));
        add(field(it, "id"), "fact", text)?;
    }
    Ok(())
}

/// Who approved a launch and with what words.
pub(super) enum Approval {
    /// The leader quotes the person.
    Declared(String),
    /// The project authorizes its assistant.
    Resident,
}

/// The effect of a launch about which nothing is known.
#[derive(Clone, Copy)]
enum Phase {
    Workspace,
    Launch,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Launch => "launch",
        }
    }

    fn told(self) -> &'static str {
        match self {
            Self::Workspace => {
                "No se confirmó la creación del worktree. El resultado es incierto; inspeccioná \
                 el worktree antes de continuar."
            }
            Self::Launch => {
                "No se confirmó el lanzamiento del agente. El resultado es incierto; reconciliá \
                 el recibo antes de continuar."
            }
        }
    }
}

impl Teams {
    /// What a worker is asked first. A session of Kiro gets the order of the hub from no hook.
    pub(super) fn first_prompt(&self, token: &str, again: bool, cli: Option<&str>) -> String {
        let order = match cli {
            Some("kiro") => priority_context((self.0.priority)(), true),
            _ => String::new(),
        };
        let again = match again {
            true => {
                " This relaunches an existing member: memory_team_join also returns resume \
                 (previous work and pending messages); continue from it instead of starting the \
                 task over."
            }
            false => "",
        };
        format!(
            "{order}Agent Hub: pick a nickname; register with memory_chat_join and \
             memory_chat_set_nick, keeping your received identity/session_key. Then \
             memory_team_join with invitation={token} returns your task and team context. \
             Single-use; expires.{again}"
        )
    }

    pub(super) async fn master(&self, who: &Coordinator) -> Result<Row> {
        let who = who.clone();
        self.read(move |own, room| own.master(room, &who)).await
    }

    /// The models of the members, as their programs know them now.
    pub(super) async fn validate(
        &self,
        members: &[Value],
        who: &Coordinator,
    ) -> Result<Vec<JsValue>> {
        let mut known = Vec::with_capacity(members.len());
        for (cli, model, effort) in needs(members) {
            self.master(who).await?;
            known.push(self.0.catalog.validate(cli, model, effort).await?);
        }
        Ok(known)
    }

    pub(super) async fn preflight(&self, members: &[Value], who: &Coordinator) -> Result<()> {
        self.master(who).await?;
        self.0.runtime.preflight(needs(members)).await?;
        self.master(who).await?;
        Ok(())
    }

    pub(super) async fn have_quota(&self, members: &[Value], who: &Coordinator) -> Result<()> {
        let (members, who) = (members.to_vec(), who.clone());
        let read = self.read(move |own, room| {
            for (cli, model, _) in needs(&members) {
                own.has_quota(room, &who, cli, model)?;
            }
            Ok(())
        });
        read.await
    }

    /// The folder of a channel, or another one that was chosen.
    pub(super) async fn parent(&self, channel: &Row, chosen: Option<&str>) -> Result<Workspace> {
        let own = text(channel, "path");
        let workspaces = &self.0.runtime.workspaces;
        let found = workspaces.find(chosen.unwrap_or(&own)).await?;
        if chosen.is_none() {
            let real = realpath_promises(own.as_ref()).map_err(broken)?;
            let message = "El espacio o su revisión no coinciden con la propuesta; consultá \
                           team_catalog.";
            check(*found.path == *real.to_string_lossy(), message, 409)?;
        }
        Ok(found)
    }

    /// Writes a plan that nobody can change later. Nothing starts.
    pub(super) async fn prepare(&self, input: Value, who: Coordinator) -> Result<JsValue> {
        let channel = self.master(&who).await?;
        let chosen = input["repository_path"].as_str();
        let parent = self.parent(&channel, chosen).await?;
        self.master(&who).await?;
        let base = input["base_revision"].as_str().unwrap_or(&parent.head);
        let base = self.0.runtime.workspaces.base(&parent, base).await?;
        if parent.is_virtual() {
            let id = id_of(&channel);
            let query = "UPDATE chat_channels SET kind='virtual',\
                         activated_at=COALESCE(activated_at,now()) WHERE id=$1";
            let write = self.write(move |_, room| Ok(room.sql.query(query, &[id.into()])?));
            write.await?;
        }
        self.master(&who).await?;
        let catalog = self.0.catalog.view().await?;
        let members = input["members"].as_array().cloned().unwrap_or_default();
        let known = self.validate(&members, &who).await?;
        self.preflight(&members, &who).await?;
        let write = self.write(move |own, room| {
            own.master(room, &who)?;
            let plan = new_id();
            let mut usage = Vec::with_capacity(members.len());
            let mut written = Vec::with_capacity(members.len());
            for (at, (member, known)) in members.iter().zip(&known).enumerate() {
                let (cli, model) = (field(member, "cli"), field(member, "model"));
                let mut used = Data::default();
                used.set("worktree_name", field(member, "worktree_name"));
                used.set("cli", cli);
                used.set("model", model);
                own.quota(room, &who, cli, model)?.add_to(&mut used);
                usage.push(used.into_value());
                let mut told = Data::default();
                told.set("id", new_id());
                told.set("ordinal", at);
                told.assign(&js(member.clone()));
                told.put("capabilities".into(), known.clone());
                written.push(told.into_value());
            }
            let parent = js(serde_json::to_value(&parent).unwrap_or_default());
            let mut document = Data::default();
            document.set("schema_version", 1);
            document.set("id", plan.as_str());
            document.set("objective", input["objective"].clone());
            if let Some(key) = input["task_key"].as_str() {
                document.set("task_key", key);
            }
            document.set("master_channel_id", id_of(&channel));
            document.set("created_by", who.id.as_str());
            document.put("parent".into(), parent.clone());
            document.set("base_revision", base.as_str());
            document.put("catalog".into(), catalog);
            document.put("members".into(), JsValue::Array(written.clone()));
            document.put("usage".into(), JsValue::Array(usage));
            document.set("permissions", "full_access");
            if who.is_resident() {
                document.set("resident_project_id", channel.text("project_id"));
            }
            let guidance = match who.is_resident() {
                true => {
                    "Launch under the assistant’s standing authorization for this project, with \
                     the exact plan digest."
                }
                false => {
                    "Propose a CLI mix when fresh quota and fitting models exist. Explain each \
                     model choice, show the editable plan, await human choice and confirmation. \
                     Unknown does not confirm availability."
                }
            };
            document.set("planning_guidance", guidance);
            let guidance = "Observed quota: no reservation or completion guarantee. Unknown or \
                            stale: plan for uncertainty; agents share the balance.";
            document.set("usage_guidance", guidance);
            let digest = hash(document.value());
            let of_task = text(&channel, "scope_key").starts_with("task:");
            let subject = match (of_task, input["task_key"].as_str()) {
                (true, _) => text(&channel, "name"),
                (false, Some(key)) => key.to_owned(),
                (false, None) => head(field(&input, "objective"), 80).to_string_lossy(),
            };
            let root = new_id();
            let thread = "INSERT INTO chat_threads(id,channel_id,title,created_by,\
                          team_root_thread_id) VALUES($1,$2,$3,$4,$5)";
            let title = format!("Equipo: {subject}");
            let channel = id_of(&channel);
            room.sql.query(
                thread,
                &[
                    root.as_str().into(),
                    channel.as_str().into(),
                    title.into(),
                    who.id.as_str().into(),
                    Param::Null,
                ],
            )?;
            room.sql.query(
                "INSERT INTO chat_team_plans(id,master_channel_id,root_thread_id,created_by,\
                 objective,parent,base_revision,plan,digest,state) VALUES($1,$2,$3,$4,$5,$6,$7,$8,\
                 $9,'prepared')",
                &[
                    plan.as_str().into(),
                    channel.as_str().into(),
                    root.as_str().into(),
                    who.id.as_str().into(),
                    field(&input, "objective").into(),
                    Param::Json(parent),
                    base.as_str().into(),
                    Param::Json(document.value().clone()),
                    digest.as_str().into(),
                ],
            )?;
            let mut members = Vec::with_capacity(written.len());
            for (at, member) in written.iter().enumerate() {
                let capabilities = member.get("capabilities").cloned();
                let member = member.to_serde();
                let of = |key: &str| Param::from(member[key].as_str());
                room.sql.query(
                    thread,
                    &[
                        of("id"),
                        channel.as_str().into(),
                        of("worktree_name"),
                        who.id.as_str().into(),
                        root.as_str().into(),
                    ],
                )?;
                room.sql.query(
                    "INSERT INTO chat_team_members(id,team_id,ordinal,worktree_name,cli,model,\
                     effort,role,task,prompt,capabilities,state,work_thread_id) VALUES($1,$2,$3,$4,\
                     $5,$6,$7,$8,$9,$10,$11,'prepared',$1)",
                    &[
                        of("id"),
                        plan.as_str().into(),
                        i32::try_from(at).unwrap_or(i32::MAX).into(),
                        of("worktree_name"),
                        of("cli"),
                        of("model"),
                        of("effort"),
                        of("role"),
                        of("task"),
                        of("prompt"),
                        Param::Json(capabilities.unwrap_or(JsValue::Null)),
                    ],
                )?;
                members.push(member);
            }
            let summary = document.value().to_serde();
            seed(room, &who.id, &root, &summary, &members)?;
            let trail = Trail {
                plan: plan.clone(),
                actor: Some(who.id.clone()),
                channel: Some(channel),
                thread: Some(root),
            };
            trail.note(room.sql, None, "prepared", json!({ "digest": digest }))?;
            view(room, &plan, &who).map(Data::into_value)
        });
        write.await
    }

    /// Starts what was prepared. Asked again for the same plan, it tells how it is.
    pub(super) async fn launch(
        &self,
        plan: &str,
        digest: &str,
        approval: Approval,
        who: Coordinator,
    ) -> Result<JsValue> {
        let (id, digest, own) = (plan.to_owned(), digest.to_owned(), who.clone());
        let read = self.read(move |teams, room| {
            let channel = teams.master(room, &own)?;
            let message = "El plan no pertenece a este líder";
            let plan = own_plan(room, &id, &own)?.ok_or_else(|| refused(403, message))?;
            let message = "El digest no coincide con el plan inmutable elegido";
            check(plan.text("digest") == Some(&digest), message, 409)?;
            if own.is_resident() {
                let message = "La carpeta del proyecto cambió. Prepará otro plan.";
                check(is_at(&plan, &channel)?, message, 409)?;
            }
            Ok(plan)
        });
        let plan = read.await?;
        if plan.text("state") != Some("prepared") {
            return self.shown(&id_of(&plan), &who).await;
        }
        let document = plan.json("plan")?.map(JsValue::to_serde);
        let members = document.as_ref().and_then(|it| it["members"].as_array());
        let members = members.cloned().unwrap_or_default();
        let parent = plan.json("parent")?.map(JsValue::to_serde);
        let parent: Workspace = serde_json::from_value(parent.unwrap_or_default())
            .map_err(|_| ContractError::internal())?;
        self.validate(&members, &who).await?;
        self.preflight(&members, &who).await?;
        self.have_quota(&members, &who).await?;
        self.master(&who).await?;
        let workspaces = &self.0.runtime.workspaces;
        let current = workspaces.find(&parent.id).await?;
        self.master(&who).await?;
        let same = current.is_same_place(&parent) && current.head == parent.head;
        let message = "El worktree master cambió desde la propuesta; prepará y elegí un plan nuevo";
        check(same, message, 409)?;
        workspaces
            .base(&current, &text(&plan, "base_revision"))
            .await?;
        let (instruction, source) = match approval {
            Approval::Declared(words) => (Some(words), "coordinator_declaration"),
            Approval::Resident => (None, RESIDENT_APPROVAL),
        };
        let trail = Trail::of(&plan, &who);
        let own = who.id.clone();
        let project = document.map(|it| it["resident_project_id"].clone());
        let claim = self.write(move |_, room| {
            let claimed = room.sql.query(
                "UPDATE chat_team_plans SET state='launching',human_instruction=$3,launched_by=$2,\
                 launch_started_at=now(),updated_at=now(),approval_source=$4,\
                 approved_by_user_id=NULL WHERE id=$1 AND state='prepared' RETURNING id",
                &[
                    trail.plan.as_str().into(),
                    own.into(),
                    instruction.into(),
                    source.into(),
                ],
            )?;
            if claimed.is_empty() {
                return Ok(None);
            }
            let mut detail = json!({ "digest": digest_of(room, &trail.plan)? });
            if source == RESIDENT_APPROVAL {
                detail["source"] = source.into();
                detail["project_id"] = project.unwrap_or_default();
            }
            trail.note(room.sql, None, "launching", detail)?;
            let query = "SELECT * FROM chat_team_members WHERE team_id=$1 ORDER BY ordinal,id";
            let members = room.sql.query(query, &[trail.plan.as_str().into()])?;
            Ok(Some(members))
        });
        let Some(members) = claim.await? else {
            return self.shown(&id_of(&plan), &who).await;
        };
        for member in &members {
            match self.launch_member(&plan, member, &parent, &who).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => return Err(self.give_up(&plan, &who, error).await),
            }
        }
        self.settle(&id_of(&plan)).await?;
        self.shown(&id_of(&plan), &who).await
    }

    /// Whoever already started cannot join a paused plan, nor can it be controlled.
    async fn give_up(&self, plan: &Row, who: &Coordinator, error: crate::Error) -> crate::Error {
        let uncertain = self.stop_members(plan, who).await;
        let uncertain = uncertain.map_or(0, |stopped| stopped.len());
        let id = id_of(plan);
        let write = self.write(move |_, room| {
            for query in [
                "UPDATE chat_team_plans SET state='paused',updated_at=now() WHERE id=$1 AND \
                 state='launching'",
                "UPDATE chat_team_members SET invitation_hash=NULL,invitation_expires_at=NULL \
                 WHERE team_id=$1",
            ] {
                room.sql.query(query, &[id.as_str().into()])?;
            }
            Ok(())
        });
        if let Err(error) = write.await {
            return error;
        }
        match error {
            crate::Error::Refused(mut error) if uncertain > 0 => {
                error.message.push_str(&format!(
                    " No se pudo confirmar la detención de {uncertain} miembro(s) ya lanzados; \
                     revisá team_status y relanzá la detención con team_close."
                ));
                error.into()
            }
            error => error,
        }
    }

    async fn is_launching(&self, plan: &str, who: &Coordinator) -> Result<bool> {
        let (plan, who) = (plan.to_owned(), who.clone());
        let read = self.read(move |own, room| {
            own.master(room, &who)?;
            let query = "SELECT id FROM chat_team_plans WHERE id=$1 AND state='launching' AND \
                         created_by=$2";
            room.has(query, &[plan.into(), who.id.into()])
        });
        read.await
    }

    /// `false` when the plan no longer goes on. What fails with this member alone is kept in it.
    async fn launch_member(
        &self,
        plan: &Row,
        member: &Row,
        parent: &Workspace,
        who: &Coordinator,
    ) -> Result<bool> {
        let team = id_of(plan);
        if !self.is_launching(&team, who).await? {
            return Ok(false);
        }
        let needed = [needed(member)];
        self.have_quota(&needed, who).await?;
        // Nobody can give those members an identity that is only for what the project delegated.
        let own = plan.text("delegation_project_id").is_none();
        let message = "action_profile_unavailable: los planes derivados no pueden lanzarse sin el \
                       perfil de ejecución action.";
        check(own, message, 409)?;
        let invitation = Invitation::new()?;
        let id = id_of(member);
        let trail = Trail::of(plan, who);
        let name = text(member, "worktree_name");
        let (own, hash, to) = (id.clone(), invitation.hash.clone(), trail.clone());
        let detail = json!({ "worktree_name": name });
        let intent = self.write(move |_, room| {
            let expires = Invitation::expires(room.now);
            let taken = room.sql.query(
                "UPDATE chat_team_members SET state='workspace_intent',invitation_hash=$2,\
                 invitation_expires_at=$3,updated_at=now() WHERE id=$1 AND state='prepared' AND \
                 EXISTS(SELECT 1 FROM chat_team_plans t WHERE t.id=team_id AND \
                 t.state='launching') RETURNING id",
                &[own.as_str().into(), hash.into(), expires.into()],
            )?;
            if !taken.is_empty() {
                to.note(room.sql, Some(&own), "workspace_intent", detail)?;
            }
            Ok(!taken.is_empty())
        });
        if !intent.await? || !self.is_launching(&team, who).await? {
            return Ok(false);
        }
        let base = text(plan, "base_revision");
        let workspaces = &self.0.runtime.workspaces;
        let made = workspaces.create(parent, &name, &base).await;
        let made = made.and_then(|made| {
            let own = made.repo_id == parent.repo_id && made.head == base && made.id != parent.id;
            let message = "El backend devolvió un worktree hijo distinto del plan";
            check(own, message, 502).map(|()| made)
        });
        let workspace = match made {
            Ok(workspace) => workspace,
            Err(error) => {
                self.unknown(&trail, &id, Phase::Workspace, &error.into())
                    .await?;
                return Ok(true);
            }
        };
        let (own, made, to) = (id.clone(), workspace.clone(), trail.clone());
        let created = self.write(move |_, room| {
            room.sql.query(
                "UPDATE chat_team_members SET state=CASE WHEN state='closed' THEN state ELSE \
                 'workspace_created' END,workspace_id=$2,workspace_path=$3,workspace_repo_id=$4,\
                 workspace_head=$5,updated_at=now() WHERE id=$1",
                &[
                    own.as_str().into(),
                    made.id.as_str().into(),
                    made.path.into(),
                    made.repo_id.into(),
                    made.head.as_str().into(),
                ],
            )?;
            let detail = json!({ "workspace_id": made.id, "head": made.head });
            to.note(room.sql, Some(&own), "workspace_created", detail)
        });
        created.await?;
        if !self.is_launching(&team, who).await? {
            return Ok(false);
        }
        self.have_quota(&needed, who).await?;
        let own = id.clone();
        let taken = self.write(move |_, room| {
            let taken = room.sql.query(
                "UPDATE chat_team_members SET state='launch_intent',updated_at=now() WHERE id=$1 \
                 AND state='workspace_created' AND EXISTS(SELECT 1 FROM chat_team_plans t WHERE \
                 t.id=team_id AND t.state='launching') RETURNING id",
                &[own.into()],
            )?;
            Ok(!taken.is_empty())
        });
        if !taken.await? || !self.is_launching(&team, who).await? {
            return Ok(false);
        }
        let cli = text(member, "cli");
        let assignment = Assignment {
            prompt: self.first_prompt(&invitation.token, false, Some(&cli)),
            member: id.clone(),
            model: text(member, "model"),
            effort: some(member, "effort"),
            cli,
            returns: false,
        };
        let authorize = {
            let (teams, who, team, id) = (self.clone(), who.clone(), team.clone(), id.clone());
            let (hash, before) = (invitation.hash, generation(member));
            async move || {
                teams.have_quota(&needed, &who).await?;
                let goes_on = teams.is_launching(&team, &who).await?;
                check(goes_on, "El equipo ya no admite este lanzamiento", 409)?;
                let read = teams.read(move |_, room| {
                    let query = "SELECT * FROM chat_team_members WHERE id=$1 AND team_id=$2";
                    let now = one(room.sql, query, &[id.into(), team.into()])?;
                    let same = now.is_some_and(|now| {
                        now.text("state") == Some("launch_intent")
                            && now.text("invitation_hash") == Some(&hash)
                            && generation(&now) == before
                    });
                    Ok(check(same, "El miembro cambió antes del lanzamiento", 409)?)
                });
                read.await
            }
        };
        let launched = self.0.runtime.launch(&workspace, assignment, authorize);
        if let Err(failure) = launched.await {
            self.unknown(&trail, &id, Phase::Launch, &failure).await?;
            return Ok(true);
        }
        self.accept(&id, true).await?;
        // The process is there: from here on whoever lost its authority leaves none behind.
        if !self.is_launching(&team, who).await.unwrap_or(false) {
            if !self.stopped(&id).await {
                self.mark_unconfirmed(&trail, &id, generation(member))
                    .await?;
            }
            return Ok(false);
        }
        let own = id.clone();
        let receipt = self.write(move |_, room| {
            let detail = json!({
                "kind": "hub_process", "prompt_outcome": "input-accepted", "operation_id": null,
            });
            trail.note(room.sql, Some(&own), "launch_receipt", detail)
        });
        receipt.await?;
        self.retry_unjoined(&id);
        Ok(true)
    }

    /// The process of a member took its first message. It may have joined already.
    pub(super) async fn accept(&self, member: &str, is_first: bool) -> Result<()> {
        let id = member.to_owned();
        let write = self.write(move |_, room| {
            room.sql.query(
                "UPDATE chat_team_members SET state=CASE WHEN state='joined' OR ($2=1 AND \
                 state='closed') THEN state ELSE 'accepted' END,launch_handle=$1,\
                 launch_kind='hub_process',operation_id=NULL,prompt_outcome='input-accepted',\
                 error=CASE WHEN $2=1 THEN NULL ELSE error END,updated_at=now() WHERE id=$1",
                &[id.into(), is_first.into()],
            )?;
            Ok(())
        });
        write.await
    }

    /// Only a process that is known to have left counts.
    pub(super) async fn stopped(&self, member: &str) -> bool {
        let stopped = self.0.runtime.stop(member).await;
        stopped.is_ok_and(|status| status.state.ended())
    }

    pub(super) async fn mark_unconfirmed(
        &self,
        trail: &Trail,
        member: &str,
        generation: Option<String>,
    ) -> Result<()> {
        let (trail, member) = (trail.clone(), member.to_owned());
        let write = self.write(move |_, room| {
            let query = "UPDATE chat_team_members SET error=$2,updated_at=now() WHERE id=$1";
            let member = member.as_str();
            room.sql
                .query(query, &[member.into(), STOP_UNCONFIRMED.into()])?;
            let detail = json!({ "generation": generation });
            trail.note(room.sql, Some(member), STOP_UNCONFIRMED, detail)
        });
        write.await
    }

    async fn unknown(
        &self,
        trail: &Trail,
        member: &str,
        phase: Phase,
        failure: &Unstarted,
    ) -> Result<()> {
        self.forget_unjoined(member);
        let told = match failure.needs_login {
            true => LOGIN_REQUIRED,
            false => phase.told(),
        };
        let (trail, member) = (trail.clone(), member.to_owned());
        let handle = failure.tried.then(|| member.clone());
        let write = self.write(move |_, room| {
            room.sql.query(
                "UPDATE chat_team_members SET state=CASE WHEN state IN ('joined','closed') THEN \
                 state ELSE 'unknown' END,error=$2,launch_handle=COALESCE($3,launch_handle),\
                 updated_at=now() WHERE id=$1",
                &[
                    member.as_str().into(),
                    told.into(),
                    handle.as_deref().into(),
                ],
            )?;
            let mut detail = json!({ "phase": phase.as_str() });
            if let Some(handle) = handle {
                detail["launch_handle"] = handle.into();
            }
            trail.note(room.sql, Some(&member), "unknown", detail)
        });
        write.await
    }

    pub(super) async fn not_launched(
        &self,
        trail: &Trail,
        member: &str,
        failure: &Unstarted,
    ) -> Result<()> {
        self.unknown(trail, member, Phase::Launch, failure).await
    }

    /// Once nobody else of the plan has to start.
    async fn settle(&self, plan: &str) -> Result<()> {
        let plan = plan.to_owned();
        let write = self.write(move |_, room| {
            let query = "SELECT count(*) AS total,count(CASE WHEN state IN ('accepted','joined') \
                         THEN 1 END) AS accepted,count(CASE WHEN state='unknown' THEN 1 END) AS \
                         unknown FROM chat_team_members WHERE team_id=$1";
            let row = one(room.sql, query, &[plan.as_str().into()])?;
            let count = |name: &str| crate::sql::count(row.as_ref(), name);
            let state = match (count("accepted"), count("unknown")) {
                (accepted, _) if accepted == count("total") => "launched",
                (accepted, _) if accepted > 0.0 => "partial",
                (_, unknown) if unknown > 0.0 => "uncertain",
                _ => "launching",
            };
            let query = "UPDATE chat_team_plans SET state=$2,launched_at=now(),updated_at=now() \
                         WHERE id=$1 AND state='launching'";
            room.sql.query(query, &[plan.into(), state.into()])?;
            Ok(())
        });
        write.await
    }

    pub(super) async fn close(
        &self,
        plan: &str,
        digest: &str,
        reason: &str,
        who: Coordinator,
    ) -> Result<JsValue> {
        let (id, digest, own) = (plan.to_owned(), digest.to_owned(), who.clone());
        let read = self.read(move |teams, room| {
            teams.master(room, &own)?;
            let message = "El plan no pertenece a este líder";
            let plan = own_plan(room, &id, &own)?.ok_or_else(|| refused(403, message))?;
            let message = "El digest no coincide con el plan inmutable";
            check(plan.text("digest") == Some(&digest), message, 409)?;
            Ok(plan)
        });
        let plan = read.await?;
        self.cancel(&plan, reason, &who).await?;
        self.shown(&id_of(&plan), &who).await
    }

    /// Ends the plan and then its processes. Gives the members whose end nobody confirmed: the
    /// plan stays closed anyway and they stay marked.
    pub(super) async fn cancel(
        &self,
        plan: &Row,
        reason: &str,
        who: &Coordinator,
    ) -> Result<Vec<String>> {
        let (id, root) = (id_of(plan), text(plan, "root_thread_id"));
        let (trail, own, reason) = (Trail::of(plan, who), who.id.clone(), reason.to_owned());
        let write = self.write(move |_, room| {
            let closed = room.sql.query(
                "UPDATE chat_team_plans SET state='cancelled',close_reason=$3,closed_at=now(),\
                 updated_at=now() WHERE id=$1 AND created_by=$2 AND state NOT IN \
                 ('cancelled','completed') RETURNING id",
                &[id.as_str().into(), own.into(), reason.as_str().into()],
            )?;
            if closed.is_empty() {
                return Ok(());
            }
            for query in [
                "UPDATE chat_team_members SET state=CASE WHEN state='joined' THEN state ELSE \
                 'closed' END,invitation_hash=NULL,invitation_expires_at=NULL,updated_at=now() \
                 WHERE team_id=$1",
                "UPDATE chat_channels SET closed_at=COALESCE(closed_at,now()),\
                 archived_at=COALESCE(archived_at,now()),updated_at=now() WHERE kind='virtual' AND \
                 id IN (SELECT channel_id FROM chat_team_members WHERE team_id=$1 AND channel_id \
                 IS NOT NULL)",
            ] {
                room.sql.query(query, &[id.as_str().into()])?;
            }
            room.sql.query(
                "UPDATE chat_deliveries SET cancelled_at=now(),error='Equipo cerrado por su \
                 líder' WHERE handled_at IS NULL AND cancelled_at IS NULL AND message_id IN \
                 (SELECT m.id FROM chat_messages m JOIN chat_threads h ON h.id=m.thread_id WHERE \
                 h.id=$1 OR h.team_root_thread_id=$1)",
                &[root.into()],
            )?;
            room.cancel_stale_notices()?;
            trail.note(room.sql, None, "cancelled", json!({ "reason": reason }))
        });
        write.await?;
        self.stop_members(plan, who).await
    }

    /// The members whose end nobody confirmed.
    pub(super) async fn stop_members(&self, plan: &Row, who: &Coordinator) -> Result<Vec<String>> {
        let id = id_of(plan);
        let read = self.read(move |_, room| {
            let query = "SELECT id,launch_handle,error,runtime FROM chat_team_members WHERE \
                         team_id=$1 AND launch_handle<>''";
            Ok(room.sql.query(query, &[id.into()])?)
        });
        let trail = Trail {
            channel: plan.text("master_channel_id").map(str::to_owned),
            ..Trail::of(plan, who)
        };
        let mut uncertain = Vec::new();
        for member in read.await? {
            let id = id_of(&member);
            let _turn = self.0.serial.turn(&id).await;
            let stopped = self.0.runtime.stop(&id).await;
            let generation = generation(&member);
            let left = match &stopped {
                Ok(status) => status.state.ended(),
                Err(_) => self.has_left(&id, generation.clone()).await?,
            };
            if !left {
                self.mark_unconfirmed(&trail, &id, generation).await?;
                uncertain.push(id);
                continue;
            }
            let _ = self.retire(&trail.plan, &id).await;
            if member.text("error") == Some(STOP_UNCONFIRMED) {
                let trail = trail.clone();
                let write = self.write(move |_, room| {
                    let query = "UPDATE chat_team_members SET error=NULL,updated_at=now() WHERE \
                                 id=$1";
                    room.sql.query(query, &[id.as_str().into()])?;
                    let detail = json!({ "generation": generation });
                    trail.note(room.sql, Some(&id), "stop_confirmed", detail)
                });
                write.await?;
            }
        }
        Ok(uncertain)
    }

    /// After the hub began again it has no process to stop: what was seen of it counts instead.
    pub(super) async fn has_left(&self, member: &str, generation: Option<String>) -> Result<bool> {
        let member = member.to_owned();
        let read = self.read(move |_, room| left(room, &member, generation.as_deref()));
        read.await
    }

    /// Takes away the folder of a member of a closed plan when it holds nothing of anybody.
    async fn retire(&self, plan: &str, member: &str) -> Result<()> {
        let (team, id) = (plan.to_owned(), member.to_owned());
        let read = self.read(move |_, room| {
            let query = "SELECT * FROM chat_team_members WHERE team_id=$1 AND id=$2 AND \
                         launch_handle=$2";
            one(room.sql, query, &[team.into(), id.into()])
        });
        let member = read.await?.filter(|member| {
            !text(member, "workspace_path").is_empty()
                && member.text("workspace_head") != Some(VIRTUAL)
        });
        let Some(member) = member else {
            return Ok(());
        };
        let workspace = placed(&member);
        let (team, id, path) = (plan.to_owned(), id_of(&member), workspace.path.clone());
        let (teams, member_id) = (self.clone(), id.clone());
        let closed = move || -> Pin<Box<dyn Future<Output = bool> + Send>> {
            let ids = [&team, &member_id, &path].map(|it| Param::from(it.as_str()));
            let read = teams.read(move |_, room| {
                let query = "SELECT 1 FROM chat_team_members m JOIN chat_team_plans p ON \
                             p.id=m.team_id WHERE p.id=$1 AND m.id=$2 AND m.launch_handle=$2 AND \
                             m.workspace_path=$3 AND p.state IN ('completed','cancelled') AND \
                             p.closed_at IS NOT NULL AND NOT EXISTS (SELECT 1 FROM chat_sessions s \
                             WHERE (s.id=m.session_id OR s.channel_id=m.channel_id OR \
                             s.native_cwd=m.workspace_path) AND s.closed_at IS NULL AND \
                             s.removed_at IS NULL)";
                room.has(query, &ids)
            });
            Box::pin(async move { read.await.unwrap_or(false) })
        };
        let workspaces = &self.0.runtime.workspaces;
        let reason = workspaces.retire(&workspace, &closed).await;
        let reason = reason.unwrap_or("unverified");
        let trail = Trail::unsigned(plan, member.text("channel_id"));
        let write = self.write(move |_, room| {
            let what = match reason {
                "removed" => "workspace_removed",
                _ => "workspace_preserved",
            };
            trail.note(room.sql, Some(&id), what, json!({ "reason": reason }))
        });
        write.await
    }

    /// Once, before anybody can ask for anything: what was halfway when the hub ended is not
    /// known, and nothing of it is started again by itself.
    pub async fn initialize(&self) -> Result<()> {
        let begin = async || {
            let write = self.write(|_, room| {
                for query in [
                    "UPDATE chat_team_members SET runtime=json_patch(runtime,'{\"state\":\
                     \"unknown\"}') WHERE runtime IS NOT NULL",
                    "UPDATE chat_team_members SET state='unknown',error='El Hub se reinició con un \
                     efecto pendiente; reconciliá el backend antes de continuar.',updated_at=now() \
                     WHERE state IN ('workspace_intent','workspace_created','launch_intent')",
                    "UPDATE chat_deliveries SET cancelled_at=now(),error='Equipo pausado tras \
                     reinicio' WHERE handled_at IS NULL AND cancelled_at IS NULL AND message_id IN \
                     (SELECT m.id FROM chat_messages m JOIN chat_threads h ON h.id=m.thread_id \
                     JOIN chat_team_plans t ON \
                     t.root_thread_id=COALESCE(h.team_root_thread_id,h.id) WHERE \
                     t.state='launching')",
                    "UPDATE chat_team_members SET invitation_hash=NULL,invitation_expires_at=NULL \
                     WHERE team_id IN (SELECT id FROM chat_team_plans WHERE state='launching')",
                    "UPDATE chat_team_plans SET state='paused',updated_at=now() WHERE \
                     state='launching'",
                ] {
                    room.sql.query(query, &[])?;
                }
                Ok(())
            });
            write.await
        };
        self.0.begun.get_or_try_init(begin).await.copied()
    }

    /// Ends the processes of plans that no longer have a leader.
    pub async fn stop_plans(&self, plans: &[String]) -> Result<Vec<String>> {
        let mut uncertain = Vec::new();
        for plan in plans {
            let id = plan.clone();
            let read = self.read(move |_, room| {
                let query = "SELECT id FROM chat_team_members WHERE team_id=$1 AND \
                             launch_handle<>''";
                Ok(room.sql.query(query, &[id.into()])?)
            });
            for member in read.await? {
                let id = id_of(&member);
                let _turn = self.0.serial.turn(&id).await;
                match self.stopped(&id).await {
                    true => drop(self.retire(plan, &id).await),
                    false => uncertain.push(id),
                }
            }
        }
        Ok(uncertain)
    }
}

fn digest_of(room: &Room<'_, '_>, plan: &str) -> Result<Value> {
    let query = "SELECT digest FROM chat_team_plans WHERE id=$1";
    let row = one(room.sql, query, &[plan.into()])?;
    Ok(row.map(|row| text(&row, "digest")).into())
}

/// What a member that is already written needs.
pub(super) fn needed(member: &Row) -> Value {
    json!({
        "cli": member.text("cli"), "model": member.text("model"), "effort": some(member, "effort"),
    })
}

/// Where a member works, as it was written.
pub(super) fn placed(member: &Row) -> Workspace {
    Workspace {
        id: text(member, "workspace_id"),
        path: text(member, "workspace_path"),
        repo_id: text(member, "workspace_repo_id"),
        head: text(member, "workspace_head"),
        kind: None,
        source_path: None,
    }
}
