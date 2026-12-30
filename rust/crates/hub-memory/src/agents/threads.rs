//! The threads of the channels: where each message is, and who may read it.

use std::sync::LazyLock;

use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, boolean, one_of, string};
use hub_js::JsValue;
use hub_store::Row;
use serde_json::Value;

use super::access::may_write;
use super::channels::{limits, number, optional};
use super::guidance;
use super::reading::{DENIED, Readable};
use super::room::{Asker, MASTER, NO_SHARING, ROOT, Room, between_hubs, field, id_of, refused};
use super::{keyed, paged, scoped};
use crate::data::{Data, js, list, object};
use crate::error::Result;
use crate::presence::ACTIVE_PLANS;
use crate::sql::{exists, json, jsons, one, text};

pub static THREADS: LazyLock<Schema> = LazyLock::new(|| {
    let mut all = scoped();
    all.extend([
        ("query", string().max(500).default("")),
        ("author_id", string().max(200).optional()),
        ("state", one_of(&["open", "resolved"]).optional()),
    ]);
    keyed(paged(all))
});
pub static TARGET: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("channel_id", id().optional()),
        ("thread_id", id().optional()),
    ])
});
pub static READ: LazyLock<Schema> = LazyLock::new(|| {
    keyed(paged(vec![
        ("project_id", id().optional()),
        ("channel_id", id().optional()),
        ("unassigned", boolean().optional()),
        ("thread_id", id()),
        ("unread_only", boolean().optional()),
    ]))
});
pub static RESOLVE: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("thread_id", id()),
        ("state", one_of(&["open", "resolved"])),
    ])
});

/// Of the author `s` of a message.
pub(super) const AUTHOR_SOURCE: &str =
    "CASE WHEN s.agent_id='agenthub-system' AND s.cli_kind='hub' THEN 'hub' ELSE 'agent' END";
/// The plan of a thread `t`.
const PLAN: &str = "SELECT id FROM chat_team_plans p WHERE \
                    p.root_thread_id=COALESCE(t.team_root_thread_id,t.id)";
const PLAN_STATE: &str = "SELECT state FROM chat_team_plans p WHERE \
                          p.root_thread_id=COALESCE(t.team_root_thread_id,t.id)";
const AWAITED: &str = "m.thread_id=t.id AND d.response_required=1 AND d.response_message_id IS NULL \
                       AND d.cancelled_at IS NULL";

impl Room<'_, '_> {
    pub(super) fn threads(&self, input: &Value, readable: Option<&Readable>) -> Result<JsValue> {
        let query = format!(
            "SELECT t.*,c.name AS channel_name,c.archived_at AS channel_archived_at,s.label AS \
             author_label,(SELECT count(DISTINCT m.author_id) FROM chat_messages m JOIN \
             chat_sessions a ON a.id=m.author_id WHERE m.thread_id=t.id AND a.cli_kind<>'hub') AS \
             agent_count,({PLAN}) AS team_plan_id,({PLAN_STATE}) AS team_plan_state,(SELECT \
             group_concat(label, ' · ') FROM (SELECT DISTINCT a.label FROM chat_messages m JOIN \
             chat_sessions a ON a.id=m.author_id WHERE m.thread_id=t.id)) AS participants,(SELECT \
             count(*) FROM chat_messages m WHERE m.thread_id=t.id) AS messages,(SELECT count(*) \
             FROM chat_deliveries d JOIN chat_messages m ON m.id=d.message_id WHERE {AWAITED}) AS \
             pending_responses,(SELECT group_concat(label, ' · ') FROM (SELECT DISTINCT r.label \
             FROM chat_deliveries d JOIN chat_messages m ON m.id=d.message_id JOIN chat_sessions r \
             ON r.id=d.recipient_id WHERE {AWAITED})) AS awaiting_labels,(SELECT text FROM \
             chat_messages m WHERE m.thread_id=t.id ORDER BY seq DESC LIMIT 1) AS preview FROM \
             chat_threads t JOIN chat_channels c ON c.id=t.channel_id JOIN chat_sessions s ON \
             s.id=t.created_by LEFT JOIN chat_channels parent ON parent.id={MASTER} WHERE \
             c.deleted_at IS NULL AND parent.deleted_at IS NULL AND t.archived_notice=0 AND ($1 IS \
             NULL OR COALESCE(parent.project_id,c.project_id)=$1) AND ($2 IS NULL OR (c.id=$2 OR \
             parent.id=$2)) AND ($3 IS NULL OR t.state=$3) AND ($4='' OR \
             instr(lower(t.title),lower($4))>0 OR EXISTS(SELECT 1 FROM chat_messages m WHERE \
             m.thread_id=t.id AND instr(lower(m.text),lower($4))>0)) AND ($5 IS NULL OR \
             EXISTS(SELECT 1 FROM chat_messages m WHERE m.thread_id=t.id AND m.author_id=$5)) AND \
             ($6=0 OR COALESCE(parent.project_id,c.project_id) IS NULL) AND ($7 IS NULL OR c.id IN \
             (SELECT value FROM json_each($8)) OR COALESCE(parent.project_id,c.project_id) IN \
             (SELECT value FROM json_each($7))) AND (c.kind<>'inter-hub' OR \
             COALESCE(parent.project_id,c.project_id) IS NOT NULL) AND ($9=1 OR \
             c.kind<>'inter-hub' OR ($1 IS NOT NULL AND \
             COALESCE(parent.project_id,c.project_id)=$1)) AND ($10=1 OR c.kind<>'inter-hub')"
        );
        let [projects, channels] = limits(readable);
        let params = vec![
            optional(input, "project_id"),
            optional(input, "channel_id"),
            optional(input, "state"),
            field(input, "query").into(),
            optional(input, "author_id"),
            number(input["unassigned"].as_bool().unwrap_or_default()),
            projects,
            channels,
            number(readable.is_some()),
            self.flags(),
        ];
        let page = self.page(&query, params, "updated_at DESC,id", input)?;
        let mut items = Vec::with_capacity(page.rows.len());
        for thread in &page.rows {
            items.push(Data::new(Some(&json(thread)?)));
        }
        self.count_hubs(&mut items)?;
        Ok(page.answer(items.into_iter().map(Data::into_value).collect()))
    }

    /// Where a link of the collaboration leads: the channel of the coordinator, when it is of one
    /// of its workers. Null when there is no such place in sight.
    pub(super) fn target(&self, input: &Value, readable: Option<&Readable>) -> Result<JsValue> {
        let (channel, thread) = (input["channel_id"].as_str(), input["thread_id"].as_str());
        let any = channel.is_some() || thread.is_some();
        check(any, "Falta el canal o el hilo", 400)?;
        let (from, at) = match thread {
            Some(_) => (
                "chat_threads t JOIN chat_channels c ON c.id=t.channel_id",
                "t.id",
            ),
            None => ("chat_channels c", "c.id"),
        };
        let query = format!(
            "SELECT c.id AS source,c.kind,c.project_id,c.deleted_at,parent.id AS \
             parent,parent.kind AS parent_kind,parent.project_id AS \
             parent_project_id,parent.deleted_at AS parent_deleted_at FROM {from} LEFT JOIN \
             chat_channels parent ON parent.id={MASTER} WHERE {at}=$1"
        );
        let found = one(self.sql, &query, &[thread.or(channel).into()])?;
        let gone =
            |row: &Row| row.text("deleted_at").is_some() || row.text("parent_deleted_at").is_some();
        let Some(row) = found.filter(|row| !gone(row)) else {
            return Ok(JsValue::Null);
        };
        let source = text(&row, "source");
        // The project of a worker says nothing of a coordinator that has none.
        let (target, kind, project) = match row.text("parent") {
            Some(parent) => (parent, "parent_kind", "parent_project_id"),
            None => (source.as_str(), "kind", "project_id"),
        };
        let (kind, project) = (row.text(kind), row.text(project));
        let same = channel.is_none_or(|channel| channel == source || channel == target);
        let Some(project) = project.filter(|project| same && !project.is_empty()) else {
            return Ok(JsValue::Null);
        };
        let shared = [row.text("kind"), kind].contains(&Some("inter-hub"));
        if shared && !self.sharing {
            return Ok(JsValue::Null);
        }
        if let Some(readable) = readable {
            for channel in [source.as_str(), target] {
                check(readable.has(self.sql, channel)?, DENIED, 403)?;
            }
        }
        Ok(object([
            ("channel_id", js(target)),
            ("project_id", js(project)),
            ("kind", kind.map_or(JsValue::Null, js)),
        ]))
    }

    /// Also tells whether anything changed: with a key, what is returned is read from now on.
    pub(super) fn read(
        &self,
        input: &Value,
        asker: Option<Asker<'_>>,
        readable: Option<&Readable>,
    ) -> Result<(JsValue, bool)> {
        let keyed = input["session_key"].is_string();
        let unread = input["unread_only"].as_bool().unwrap_or(keyed);
        let message = "unread_only=true requiere session_key; sin identidad chat_read sólo permite \
                       historial read-only.";
        check(!unread || keyed, message, 400)?;
        // Without a key, who reads leaves no mark.
        let who = match keyed {
            true => Some(self.identity(asker)?),
            false => None,
        };
        let query = format!(
            "SELECT t.*,({PLAN}) AS team_plan_id,({PLAN_STATE}) AS team_plan_state FROM \
             chat_threads t WHERE t.id=$1"
        );
        let thread = one(self.sql, &query, &[field(input, "thread_id").into()])?;
        let thread = thread.ok_or_else(|| refused(404, "Hilo inexistente"))?;
        let channel = self.readable_channel(&thread, input, readable)?;
        let shared = between_hubs(&channel);
        let own = who.as_ref().map(id_of);
        let columns = format!(
            "SELECT m.*,s.label AS author_label,s.cli_kind,{AUTHOR_SOURCE} AS author_source FROM \
             chat_messages m JOIN chat_sessions s ON s.id=m.author_id WHERE m.thread_id=$1"
        );
        let id = id_of(&thread);
        let (query, params) = match unread {
            true => (
                format!(
                    "{columns} AND m.author_id<>$2 AND NOT EXISTS(SELECT 1 FROM chat_read_receipts \
                     r WHERE r.session_id=$2 AND r.message_id=m.id)"
                ),
                vec![id.as_str().into(), own.clone().into()],
            ),
            false => (columns, vec![id.as_str().into()]),
        };
        // `seq` is the order in which they came here, which is not that of another hub.
        let order = if shared { "created_at,id" } else { "seq" };
        let page = self.page(&query, params, order, input)?;
        let mut changed = false;
        if let Some(own) = &own {
            for message in &page.rows {
                changed |= self.mark_read(own, &id_of(message))?;
            }
        }
        let shown = f64::from(u32::try_from(page.rows.len()).unwrap_or(u32::MAX));
        // The pages of what is not read begin again at zero: the last ones are read now.
        let before = if unread { 0.0 } else { page.offset };
        let remaining = page.total - before - shown;
        let next = match (remaining > 0.0, unread) {
            (false, _) => JsValue::Null,
            (true, true) => JsValue::Number(0.0),
            (true, false) => JsValue::Number(before + shown),
        };
        let mut items = Vec::with_capacity(page.rows.len());
        for message in &page.rows {
            let mut told = Data::new(Some(&json(message)?));
            let deliveries = self.sql.query(
                "SELECT d.*,s.label FROM chat_deliveries d JOIN chat_sessions s ON \
                 s.id=d.recipient_id WHERE d.message_id=$1 ORDER BY s.label",
                &[message.text("id").into()],
            )?;
            told.put("mentions".into(), jsons(&deliveries)?);
            items.push(told);
        }
        self.tell_origins(&channel, &mut items)?;
        self.tell_authority(&mut items, own.as_deref())?;
        let home = thread.text("channel_id").unwrap_or_default();
        let member = who.filter(|who| who.text("channel_id") == Some(home));
        let member = member.as_ref().and_then(|who| who.text("id"));
        let mut answer = Data::new(Some(
            &page.answer(items.into_iter().map(Data::into_value).collect()),
        ));
        answer.put("thread".into(), json(&thread)?);
        answer.put("team".into(), self.team(home, false, member)?);
        let read = object([
            ("unread_only", js(unread)),
            ("remaining", JsValue::Number(remaining.max(0.0))),
            ("next_offset", next),
        ]);
        answer.put("read".into(), read);
        Ok((answer.into_value(), changed))
    }

    /// The channel of the thread, once whoever asks may read it.
    fn readable_channel(
        &self,
        thread: &Row,
        input: &Value,
        readable: Option<&Readable>,
    ) -> Result<Row> {
        let query = format!(
            "SELECT c.*,COALESCE(parent.project_id,c.project_id) AS scope_project_id,parent.id AS \
             parent_channel_id,parent.deleted_at AS parent_deleted_at FROM chat_channels c LEFT \
             JOIN chat_channels parent ON parent.id={MASTER} WHERE c.id=$1"
        );
        let own = thread.text("channel_id").unwrap_or_default();
        let channel = one(self.sql, &query, &[own.into()])?;
        let channel = channel.ok_or_else(|| refused(404, "Canal inexistente"))?;
        let of = |name| channel.text(name);
        let there = of("deleted_at").is_none() && of("parent_deleted_at").is_none();
        check(there, "El canal está en la papelera.", 404)?;
        if let Some(asked) = input["channel_id"].as_str() {
            let same = asked == own || of("parent_channel_id") == Some(asked);
            check(same, "El hilo no pertenece al canal", 404)?;
        }
        let project = of("scope_project_id");
        if input["unassigned"] == true {
            let message = "El canal tiene un proyecto asignado";
            check(project.is_none(), message, 404)?;
        }
        let asked = input["project_id"].as_str();
        if asked.is_some() {
            check(project == asked, "El hilo no pertenece al proyecto", 404)?;
        }
        let shared = between_hubs(&channel);
        if shared {
            check(self.sharing, NO_SHARING, 404)?;
            let message = "El canal entre hubs no está disponible hasta que tenga un proyecto.";
            check(project.is_some(), message, 404)?;
        }
        match readable {
            Some(readable) => check(readable.has(self.sql, own)?, DENIED, 403)?,
            // The person proves from which project it comes.
            None if shared => {
                let message = "El canal entre hubs no está disponible fuera de su proyecto";
                check(asked.is_some(), message, 404)?;
            }
            None => {}
        }
        Ok(channel)
    }

    /// To read a message is not to have done what it asks.
    fn mark_read(&self, session: &str, message: &str) -> Result<bool> {
        let new = self.has(
            "INSERT OR IGNORE INTO chat_read_receipts(session_id,message_id) VALUES($1,$2) \
             RETURNING message_id",
            &[session.into(), message.into()],
        )?;
        let delivered = self.has(
            "UPDATE chat_deliveries SET read_at=now() WHERE message_id=$1 AND recipient_id=$2 AND \
             read_at IS NULL AND cancelled_at IS NULL RETURNING message_id",
            &[message.into(), session.into()],
        )?;
        Ok(new || delivered)
    }

    /// Marks the orders whose plan goes on, still led by who wrote them and with the reader in
    /// it. It is looked at again on each reading.
    pub(super) fn tell_authority(&self, items: &mut [Data], reader: Option<&str>) -> Result<()> {
        let mut plans: Vec<String> = Vec::new();
        for item in items.iter() {
            if let Some(plan) = item.string("directive_plan_id") {
                plans.push(plan);
            }
        }
        let Some(reader) = reader.filter(|_| !plans.is_empty()) else {
            return Ok(());
        };
        let query = format!(
            "SELECT t.id,t.created_by,t.approval_source FROM chat_team_plans t JOIN chat_channels \
             master ON master.id=t.master_channel_id JOIN chat_sessions leader ON \
             leader.id=t.created_by WHERE t.id IN (SELECT value FROM json_each($1)) AND t.state IN \
             ({ACTIVE_PLANS}) AND master.closed_at IS NULL AND master.leader_id=t.created_by AND \
             leader.closed_at IS NULL AND leader.removed_at IS NULL AND EXISTS(SELECT 1 FROM \
             chat_team_members m WHERE m.team_id=t.id AND m.session_id=$2 AND m.state='joined')"
        );
        let led = self.sql.query(&query, &[list(&plans), reader.into()])?;
        for item in items {
            let (plan, author) = (item.string("directive_plan_id"), item.string("author_id"));
            let led = led.iter().find(|row| row.text("id") == plan.as_deref());
            let led = led.filter(|row| row.text("created_by") == author.as_deref());
            if let (Some(led), Some(plan), Some(author)) = (led, plan, author) {
                let authority = guidance::directive(&author, &plan, led.text("approval_source"));
                item.set("authority", authority);
            }
        }
        Ok(())
    }

    pub(super) fn team_root(&self, thread: &Row) -> Result<bool> {
        let query = format!(
            "SELECT 1 FROM chat_team_plans p JOIN chat_threads t ON p.root_thread_id={ROOT} WHERE \
             t.id=$1"
        );
        exists(self.sql, &query, &[thread.text("id").into()])
    }

    /// The plan of the thread, when the session takes part in it from where it is now.
    pub(super) fn team_of_thread(&self, who: &Row, thread: &Row) -> Result<Option<Row>> {
        let query = format!(
            "SELECT t.* FROM chat_team_plans t JOIN chat_channels master ON \
             master.id=t.master_channel_id JOIN chat_channels source ON source.id=$2 JOIN \
             chat_sessions leader ON leader.id=t.created_by WHERE t.root_thread_id=$1 AND t.state \
             IN ({ACTIVE_PLANS}) AND master.closed_at IS NULL AND source.closed_at IS NULL AND \
             master.leader_id=t.created_by AND leader.closed_at IS NULL AND leader.removed_at IS \
             NULL AND ((t.created_by=$3 AND t.master_channel_id=$2) OR EXISTS(SELECT 1 FROM \
             chat_team_members m WHERE m.team_id=t.id AND m.session_id=$3 AND m.channel_id=$2 AND \
             m.state='joined'))"
        );
        let root = thread.text("team_root_thread_id").or(thread.text("id"));
        let params = [
            root.into(),
            who.text("channel_id").into(),
            who.text("id").into(),
        ];
        one(self.sql, &query, &params)
    }

    pub(super) fn resolve(&self, who: &Row, input: &Value) -> Result<JsValue> {
        let thread = self.thread(field(input, "thread_id"))?;
        let thread = thread.ok_or_else(|| refused(404, "Hilo inexistente"))?;
        let (id, channel) = (id_of(&thread), text(&thread, "channel_id"));
        self.reachable(&channel)?;
        if thread.text("team_root_thread_id").is_some() {
            self.writable(who.text("channel_id").unwrap_or_default())?;
            let team = self.team_of_thread(who, &thread)?;
            let message = "El hilo de equipo no está activo o no te pertenece.";
            check(team.is_some(), message, 403)?;
        } else {
            let part = may_write(self.sql, who.text("id").unwrap_or_default(), &channel)?;
            check(part.is_some(), "El hilo no pertenece a tu canal", 403)?;
            self.writable(&channel)?;
        }
        let state = field(input, "state");
        if state == "resolved" {
            let query = format!(
                "SELECT 1 FROM chat_deliveries d JOIN chat_messages m ON m.id=d.message_id JOIN \
                 chat_threads t ON t.id=$1 WHERE {AWAITED}"
            );
            let awaited = self.has(&query, &[id.as_str().into()])?;
            let message = "Hay pedidos pendientes de respuesta en este hilo.";
            check(!awaited, message, 409)?;
        }
        let query = "UPDATE chat_threads SET state=$2,updated_at=now() WHERE id=$1 RETURNING *";
        let changed = one(self.sql, query, &[id.into(), state.into()])?;
        changed.as_ref().map_or(Ok(JsValue::Null), json)
    }
}
