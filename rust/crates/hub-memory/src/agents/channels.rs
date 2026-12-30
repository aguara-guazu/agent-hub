//! The channels: the ones in sight, and how each one begins, closes, goes to the trash and comes
//! back.

use std::sync::LazyLock;

use hub_contracts::collaboration::CHAT_CHANNEL_DESCRIPTION_MAX;
use hub_contracts::core::sha256;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, boolean, object as fields, string};
use hub_js::{JsValue, stringify};
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use super::archive::{LISTED, last_use};
use super::folders::Declared;
use super::leadership::Actor;
use super::presence::{column, told};
use super::reading::Readable;
use super::room::{MASTER, Room, between_hubs, dormant, field, id_of, open, refused};
use super::sessions::Enrolled;
use super::{NOT_AGENTS, keyed, paged, scoped};
use crate::data::{Data, js, list, new_id, object};
use crate::error::Result;
use crate::sql::{json, one, text, texts};

fn title() -> Schema {
    string().trim().min(1).max(200)
}

pub static CREATE: LazyLock<Schema> = LazyLock::new(|| {
    let description = string().trim().min(1);
    let most = u32::try_from(CHAT_CHANNEL_DESCRIPTION_MAX).unwrap_or(u32::MAX);
    keyed(vec![
        ("name", title().optional()),
        ("task_key", title().optional()),
        ("description", description.max(most).optional()),
    ])
});
pub static CLOSE: LazyLock<Schema> = LazyLock::new(|| keyed(vec![("channel_id", id().optional())]));
pub static DELETE: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("channel_id", id()),
        ("reason", string().trim().min(1).max(1000)),
    ])
});
/// The one of the person.
pub static DELETE_BY_PERSON: LazyLock<Schema> = LazyLock::new(|| {
    fields(vec![
        ("channel_id", id()),
        ("reason", string().trim().min(1).max(1000)),
    ])
    .strict()
});
pub static CHANNELS: LazyLock<Schema> = LazyLock::new(|| {
    let mut all = scoped();
    all.extend([
        ("deleted", boolean().default(false)),
        ("include_workers", boolean().default(false)),
        ("include_interhub", boolean().default(true)),
        ("archived", boolean().default(false)),
        ("include_archived", boolean().default(false)),
    ]);
    keyed(paged(all))
});
pub static AGENTS: LazyLock<Schema> = LazyLock::new(|| {
    let mut all = scoped();
    let options = [
        "active_only",
        "include_removed",
        "include_closed",
        "include_team_history",
        "include_pending",
        "include_dismissed",
    ];
    all.extend(options.map(|option| (option, boolean().default(false))));
    keyed(paged(all))
});

fn is(input: &Value, key: &str) -> bool {
    input[key].as_bool().unwrap_or_default()
}

pub(super) fn number(value: bool) -> Param {
    i32::from(value).into()
}

pub(super) fn optional(input: &Value, key: &str) -> Param {
    input[key].as_str().map(str::to_owned).into()
}

/// The projects and channels that the agent may read, or null for the person.
pub(super) fn limits(readable: Option<&Readable>) -> [Param; 2] {
    readable.map_or([Param::Null, Param::Null], |readable| {
        [list(&readable.projects), list(&readable.channels)]
    })
}

/// A folder may be given to a project after its channels exist. A channel between hubs has no
/// folder: its project is the one that was chosen for it.
pub(super) fn misplaced(
    sql: &Transaction<'_>,
    declared: &Declared,
) -> Result<Vec<(String, Option<String>)>> {
    let channels = sql.query(
        "SELECT id,path,repository,project_id FROM chat_channels WHERE kind<>'inter-hub' AND NOT \
         EXISTS(SELECT 1 FROM chat_team_members m WHERE m.channel_id=chat_channels.id)",
        &[],
    )?;
    let mut moved = Vec::new();
    for channel in &channels {
        let path = channel.text("path").unwrap_or_default();
        let repository = channel.text("repository").unwrap_or(path);
        let project = declared.project(sql, &[path, repository])?;
        if project.as_deref() != channel.text("project_id") {
            moved.push((id_of(channel), project));
        }
    }
    Ok(moved)
}

pub(super) fn relocate(sql: &Transaction<'_>, moved: Vec<(String, Option<String>)>) -> Result<()> {
    for (channel, project) in moved {
        let query = "UPDATE chat_channels SET project_id=$2 WHERE id=$1";
        sql.query(query, &[channel.into(), project.into()])?;
    }
    Ok(())
}

impl Room<'_, '_> {
    pub(super) fn channels(&self, input: &Value, readable: Option<&Readable>) -> Result<JsValue> {
        // One that is asked for by its id, or from the trash, comes also when it is archived.
        let direct = input["channel_id"].is_string() || is(input, "deleted");
        let archived = match (direct, is(input, "archived"), is(input, "include_archived")) {
            (true, _, _) | (false, false, true) => "all",
            (false, true, _) => "only",
            (false, false, false) => "exclude",
        };
        let query = format!(
            "SELECT c.*,(SELECT p.id FROM chat_team_plans p WHERE p.master_channel_id=c.id ORDER \
             BY p.created_at DESC,p.id DESC LIMIT 1) AS team_plan_id,{MASTER} AS \
             parent_channel_id,(SELECT label FROM chat_sessions WHERE id=c.leader_id) AS \
             leader_label,(SELECT count(*) FROM chat_threads t WHERE t.channel_id=c.id AND \
             t.archived_notice=0) AS threads,i.project_unlink_reason,{} AS last_activity_at FROM \
             chat_channels c LEFT JOIN interhub_channels i ON i.channel_id=c.id WHERE \
             (c.kind<>'virtual' OR c.activated_at IS NOT NULL) AND ($1 IS NULL OR c.project_id=$1) \
             AND ($2 IS NULL OR c.id=$2) AND ($3=0 OR c.project_id IS NULL) AND (($4=1 AND \
             c.deleted_at IS NOT NULL) OR ($4=0 AND c.deleted_at IS NULL)) AND ($5=1 OR $2 IS NOT \
             NULL OR NOT EXISTS(SELECT 1 FROM chat_team_members m WHERE m.channel_id=c.id)) AND \
             ($6 IS NULL OR c.id IN (SELECT value FROM json_each($7)) OR COALESCE((SELECT \
             master.project_id FROM chat_channels master WHERE master.id={MASTER}),c.project_id) \
             IN (SELECT value FROM json_each($6))) AND ($8='all' OR ($8='only' AND c.archived_at \
             IS NOT NULL) OR ($8='exclude' AND c.archived_at IS NULL)) AND ($9=1 OR \
             c.kind<>'inter-hub' OR (c.project_id IS NOT NULL AND $1 IS NOT NULL AND \
             c.project_id=$1)) AND ($10=1 OR c.kind<>'inter-hub') AND ($11=1 OR \
             c.kind<>'inter-hub')",
            last_use("NULL")
        );
        let [projects, channels] = limits(readable);
        let params = vec![
            optional(input, "project_id"),
            optional(input, "channel_id"),
            number(is(input, "unassigned")),
            number(is(input, "deleted")),
            number(is(input, "include_workers")),
            projects,
            channels,
            archived.into(),
            number(readable.is_some()),
            number(is(input, "include_interhub")),
            self.flags(),
        ];
        let order = match archived {
            "only" => "archived_at DESC,id",
            _ => "updated_at DESC,id",
        };
        let page = self.page(&query, params, order, input)?;
        let shared = page.rows.iter().any(between_hubs);
        // A broken identity of this hub hides which hubs take part, not the channels.
        let local = if shared { self.local_hub().ok() } else { None };
        let mut items = Vec::with_capacity(page.rows.len());
        for channel in &page.rows {
            items.push(self.told_channel(channel, local.as_ref().map(|hub| hub.id.as_str()))?);
        }
        Ok(page.answer(items))
    }

    fn told_channel(&self, channel: &Row, local: Option<&str>) -> Result<JsValue> {
        let id = id_of(channel);
        if !between_hubs(channel) {
            let mut told = Data::new(Some(&json(channel)?));
            told.set("read_only", self.is_read_only(channel));
            return Ok(told.into_value());
        }
        let hubs = JsValue::Number(self.hub_count(&id)?);
        if channel.text("project_id").is_some() {
            let mut told = Data::new(Some(&json(channel)?));
            told.set("read_only", self.is_read_only(channel));
            told.put("hub_count".into(), hubs);
            return Ok(told.into_value());
        }
        // Until it has a project, only what is needed to give it one.
        let of = |name| column(channel, name);
        let members = match local {
            Some(local) => self.hubs_of(&id, local)?,
            None => JsValue::Array(Vec::new()),
        };
        Ok(object([
            ("id", js(id.as_str())),
            ("channel_id", js(id.as_str())),
            ("name", of("name")),
            ("kind", of("kind")),
            ("project_id", JsValue::Null),
            ("hub_count", hubs),
            ("hubs", members),
            ("archived_at", of("archived_at")),
            ("closed_at", of("closed_at")),
            ("project_unlink_reason", of("project_unlink_reason")),
            ("read_only", js(true)),
        ]))
    }

    fn is_read_only(&self, channel: &Row) -> bool {
        channel.text("deleted_at").is_some() || !open(channel) || dormant(channel)
    }

    pub(super) fn agents(&self, input: &Value, readable: Option<&Readable>) -> Result<JsValue> {
        let query = format!(
            "SELECT s.*,CASE WHEN c.leader_id=s.id THEN 'leader' ELSE 'member' END AS \
             role,m.team_id,m.role AS team_role,m.work_thread_id,p.master_channel_id,p.state AS \
             team_state,m.state AS member_state FROM chat_sessions s JOIN chat_channels c ON \
             c.id=s.channel_id LEFT JOIN chat_team_members m ON m.session_id=s.id AND \
             m.channel_id=c.id AND (m.state='joined' OR ($8=1 AND m.state='closed')) LEFT JOIN \
             chat_team_plans p ON p.id=m.team_id LEFT JOIN chat_channels master ON \
             master.id=p.master_channel_id WHERE (c.kind<>'virtual' OR c.activated_at IS NOT NULL) \
             AND ($1 IS NULL OR COALESCE(master.project_id,c.project_id)=$1) AND ($2 IS NULL OR \
             c.id=$2 OR p.master_channel_id=$2) AND c.deleted_at IS NULL AND master.deleted_at IS \
             NULL AND s.cli_kind NOT IN ({NOT_AGENTS}) AND ($3=0 OR (c.closed_at IS NULL AND \
             s.closed_at IS NULL AND s.lease_until>now())) AND ($4=1 OR s.removed_at IS NULL) AND \
             ($5=0 OR COALESCE(master.project_id,c.project_id) IS NULL) AND ($6=1 OR ($8=1 AND \
             m.team_id IS NOT NULL) OR (s.closed_at IS NULL AND c.closed_at IS NULL)) AND ($7=1 OR \
             (s.nickname IS NOT NULL AND trim(s.nickname)<>'')) AND ($9 IS NULL OR c.id IN (SELECT \
             value FROM json_each($10)) OR p.master_channel_id IN (SELECT value FROM \
             json_each($10)) OR COALESCE(master.project_id,c.project_id) IN (SELECT value FROM \
             json_each($9))) AND ($11=1 OR {LISTED}) AND ($12=1 OR c.kind<>'inter-hub')"
        );
        let [projects, channels] = limits(readable);
        let removed = is(input, "include_removed");
        let params = vec![
            optional(input, "project_id"),
            optional(input, "channel_id"),
            number(is(input, "active_only")),
            number(removed),
            number(is(input, "unassigned")),
            number(removed || is(input, "include_closed")),
            number(is(input, "include_pending")),
            number(is(input, "include_team_history")),
            projects,
            channels,
            number(is(input, "include_dismissed")),
            self.flags(),
        ];
        let page = self.page(&query, params, "created_at ASC,id", input)?;
        let told = |session: &Row| {
            let mut shown = Data::new(Some(&told(session, self.now)));
            let role = match session.text("team_id") {
                Some(_) => js("team_member"),
                None => column(session, "role"),
            };
            shown.put("role".into(), role);
            for name in [
                "team_id",
                "team_role",
                "team_state",
                "member_state",
                "work_thread_id",
                "master_channel_id",
            ] {
                shown.put(name.into(), column(session, name));
            }
            shown.into_value()
        };
        Ok(page.answer(page.rows.iter().map(told).collect()))
    }

    /// A channel for a task keeps the identity of the session that asks for it, and moves only
    /// that session.
    pub(super) fn create_channel(&self, who: &Row, input: &Value) -> Result<Enrolled> {
        let of = |key: &str| input[key].as_str();
        let task = of("task_key").or(of("name")).unwrap_or("default");
        let (name, description) = (of("name").unwrap_or(task), of("description"));
        let own = id_of(who);
        let home = text(who, "channel_id");
        let message = "El canal está cerrado.";
        let current = self.channel(&home)?.filter(open);
        let current = current.ok_or_else(|| refused(409, message))?;
        let key = JsValue::Array(vec![js(own.as_str()), js(task)]);
        let scope = format!("task:{}", sha256(stringify(&key).as_bytes()));
        let query = "SELECT * FROM chat_channels WHERE scope_key=$1";
        let prior = one(self.sql, query, &[scope.as_str().into()])?;
        let (session, channel) = match prior {
            Some(prior) if id_of(&prior) == home => {
                let other = description.filter(|told| current.text("description") != Some(told));
                let channel = match other {
                    None => current,
                    Some(told) => {
                        let query = "UPDATE chat_channels SET description=$2,updated_at=now() \
                                     WHERE id=$1 RETURNING *";
                        let params = [home.as_str().into(), told.into()];
                        one(self.sql, query, &params)?.unwrap_or(current)
                    }
                };
                (who.clone(), channel)
            }
            Some(_) => {
                let message = "Esta tarea ya tiene un canal anterior; no se puede cambiar de \
                               alcance con un reintento viejo.";
                return Err(refused(409, message));
            }
            None => self.begin(who, &current, &scope, name, description)?,
        };
        self.registration(session, &channel, of("session_key"), false)
    }

    fn begin(
        &self,
        who: &Row,
        current: &Row,
        scope: &str,
        name: &str,
        description: Option<&str>,
    ) -> Result<(Row, Row)> {
        let own = id_of(who);
        let one_of = || -> [Param; 1] { [own.as_str().into()] };
        let teamed = self.has(
            "SELECT 1 FROM chat_team_plans p WHERE p.state NOT IN ('cancelled','completed') AND \
             (p.created_by=$1 OR EXISTS(SELECT 1 FROM chat_team_members m WHERE m.team_id=p.id AND \
             m.session_id=$1 AND m.state<>'closed')) LIMIT 1",
            &one_of(),
        )?;
        let message = "La sesión ya participa en un equipo. Cerrá ese equipo antes de iniciar otra \
                       tarea.";
        check(!teamed, message, 409)?;
        let query = "SELECT 1 FROM chat_work_state WHERE session_id=$1 AND status<>'completed' \
                     LIMIT 1";
        let message = "La sesión tiene trabajo pendiente; finalizalo antes de iniciar otra tarea.";
        check(!self.has(query, &one_of())?, message, 409)?;
        let failed = || refused(500, "error interno");
        let channel = one(
            self.sql,
            "INSERT INTO chat_channels(id,project_id,path,name,branch,repository,scope_key,kind,\
             leader_id,activated_at,orca_workspace_id,description) \
             VALUES($1,$2,$3,$4,$8,$9,$5,'virtual',$6,now(),$7,$10) RETURNING *",
            &[
                new_id().into(),
                current.text("project_id").into(),
                current.text("path").into(),
                name.into(),
                scope.into(),
                own.as_str().into(),
                current.text("orca_workspace_id").into(),
                current.text("branch").into(),
                current.text("repository").into(),
                description.into(),
            ],
        )?;
        let channel = channel.ok_or_else(failed)?;
        // The previous channel keeps this session as its leader.
        let query = "UPDATE chat_sessions SET channel_id=$2,team_seen=1 WHERE id=$1 RETURNING *";
        let params = [own.as_str().into(), channel.text("id").into()];
        let moved = one(self.sql, query, &params)?.ok_or_else(failed)?;
        // A turn that already began is now of this task.
        let query = "UPDATE chat_turns SET channel_id=$2,team_id=NULL,report_recipient_id=NULL \
                     WHERE session_id=$1 AND terminal_at IS NULL";
        self.sql.query(query, &params)?;
        for query in [
            "UPDATE chat_deliveries SET cancelled_at=now(),error='La sesión inició otra tarea' \
             WHERE recipient_id=$1 AND handled_at IS NULL AND cancelled_at IS NULL",
            "UPDATE chat_status_notices SET cancelled_at=now(),error='La sesión inició otra tarea' \
             WHERE (session_id=$1 OR recipient_id=$1) AND handled_at IS NULL AND cancelled_at IS \
             NULL",
        ] {
            self.sql.query(query, &one_of())?;
        }
        Ok((moved, channel))
    }

    /// Everyone in the channel stops being connected.
    fn send_home(&self, channel: &str) -> Result<()> {
        self.sql.query(
            "UPDATE chat_sessions SET \
             state='offline',closed_at=COALESCE(closed_at,now()),lease_until=NULL,wake_error=NULL \
             WHERE channel_id=$1",
            &[channel.into()],
        )?;
        Ok(())
    }

    pub(super) fn close_channel(&self, who: &Row, input: &Value) -> Result<JsValue> {
        let id = input["channel_id"].as_str().or(who.text("channel_id"));
        let message = "Esta sesión no pertenece a un canal activo.";
        let channel = self.channel(id.unwrap_or_default())?;
        let channel = channel.filter(|channel| !dormant(channel) && open(channel));
        let channel = channel.ok_or_else(|| refused(409, message))?;
        let leads = channel.text("leader_id") == who.text("id");
        let message = "Sólo el líder reconocido puede cerrar este canal virtual.";
        check(leads, message, 403)?;
        let id = id_of(&channel);
        let query = "UPDATE chat_channels SET closed_at=now(),virtual_path=NULL,updated_at=now() \
                     WHERE id=$1 AND closed_at IS NULL RETURNING *";
        let closed = one(self.sql, query, &[id.as_str().into()])?;
        self.send_home(&id)?;
        self.sql.query(
            "UPDATE chat_deliveries SET cancelled_at=now(),error='Canal virtual cerrado' WHERE \
             handled_at IS NULL AND cancelled_at IS NULL AND recipient_id IN (SELECT id FROM \
             chat_sessions WHERE channel_id=$1)",
            &[id.as_str().into()],
        )?;
        Ok(object([
            ("channel", closed.as_ref().map_or(Ok(JsValue::Null), json)?),
            ("team", self.team(&id, false, None)?),
        ]))
    }

    /// Sends a channel to the trash. Also returns the plans whose workers have to stop.
    pub fn delete_channel(
        &self,
        input: &Value,
        actor: Actor<'_>,
    ) -> Result<(JsValue, Vec<String>)> {
        let channel = self.channel(field(input, "channel_id"))?;
        let channel = channel.ok_or_else(|| refused(404, "Canal inexistente."))?;
        let id = id_of(&channel);
        let gone = channel.text("deleted_at").is_some();
        let by = match actor {
            Actor::Person(user) => format!("user:{user}"),
            Actor::Agent(asker) => {
                let who = self.registered(asker)?;
                let leads = channel.text("leader_id") == who.text("id") && (open(&who) || gone);
                let message = "Sólo el líder puede eliminar su propio canal; la persona puede \
                               eliminar otros desde la UI.";
                check(leads, message, 403)?;
                format!("agent:{}", id_of(&who))
            }
        };
        let running = self.sql.query(
            "SELECT DISTINCT p.id FROM chat_team_plans p JOIN chat_team_members m ON m.team_id=p.id \
             WHERE p.master_channel_id=$1 AND m.launch_handle IS NOT NULL AND \
             COALESCE(json_extract(m.runtime,'$.state'),'unknown') NOT IN \
             ('stopped','failed','exited')",
            &[id.as_str().into()],
        )?;
        let answer = |deleted: &Row, plans: Vec<String>| {
            let listed = plans.iter().map(|plan| js(plan.as_str())).collect();
            let answer = object([
                ("channel_id", js(id.as_str())),
                ("deleted_at", column(deleted, "deleted_at")),
                ("affected_plans", JsValue::Array(listed)),
            ]);
            (answer, plans)
        };
        if gone {
            return Ok(answer(&channel, texts(&running, "id")));
        }
        let working = self.has(
            "SELECT 1 FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id WHERE \
             m.channel_id=$1 AND p.master_channel_id<>$1 AND p.state NOT IN \
             ('cancelled','completed') LIMIT 1",
            &[id.as_str().into()],
        )?;
        let message = "Este canal pertenece a un worker de un equipo vigente. Cerrá primero el \
                       equipo desde su coordinador.";
        check(!working, message, 409)?;
        let query = "SELECT id,root_thread_id FROM chat_team_plans WHERE master_channel_id=$1 AND \
                     state NOT IN ('cancelled','completed')";
        let plans = self.sql.query(query, &[id.as_str().into()])?;
        let reason = field(input, "reason");
        for plan in &plans {
            self.sql.query(
                "UPDATE chat_team_plans SET \
                 state='cancelled',closed_at=now(),close_reason=$2,updated_at=now() WHERE id=$1",
                &[plan.text("id").into(), reason.into()],
            )?;
            self.dismiss_team(plan, "Canal eliminado")?;
        }
        let deleted = one(
            self.sql,
            "UPDATE chat_channels SET \
             deleted_at=now(),deleted_by=$2,deletion_reason=$3,closed_at=COALESCE(closed_at,now()),\
             scope_key='deleted:'||id,orca_workspace_id=NULL,virtual_path=NULL,updated_at=now() \
             WHERE id=$1 RETURNING deleted_at",
            &[id.as_str().into(), by.into(), reason.into()],
        )?;
        let deleted = deleted.ok_or_else(|| refused(500, "error interno"))?;
        self.send_home(&id)?;
        self.sql.query(
            "UPDATE chat_deliveries SET cancelled_at=now(),error='Canal eliminado' WHERE \
             handled_at IS NULL AND cancelled_at IS NULL AND (recipient_id IN (SELECT id FROM \
             chat_sessions WHERE channel_id=$1) OR message_id IN (SELECT m.id FROM chat_messages m \
             JOIN chat_threads t ON t.id=m.thread_id WHERE t.channel_id=$1))",
            &[id.as_str().into()],
        )?;
        self.cancel_stale_notices()?;
        let mut affected = texts(&plans, "id");
        for plan in texts(&running, "id") {
            if !affected.contains(&plan) {
                affected.push(plan);
            }
        }
        Ok(answer(&deleted, affected))
    }

    /// Brings its history back into sight, but nobody to it.
    pub fn restore_channel(&self, id: &str) -> Result<JsValue> {
        let query = "UPDATE chat_channels SET deleted_at=NULL,updated_at=now() WHERE id=$1 AND \
                     deleted_at IS NOT NULL RETURNING *";
        let restored = one(self.sql, query, &[id.into()])?;
        let missing = "Canal no encontrado en la papelera.";
        let restored = restored.ok_or_else(|| refused(404, missing))?;
        Ok(object([("channel", json(&restored)?)]))
    }
}
