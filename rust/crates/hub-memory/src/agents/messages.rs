//! The messages: how one is written, to whom it goes, and what waits for each session.

use std::sync::LazyLock;

use hub_contracts::core::sha256;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, array, boolean, one_of, string};
use hub_js::{JsValue, sort_compare, stringify};
use hub_store::{Param, Row};
use serde_json::Value;

use super::access::{Membership, inter_hub_channels, is_inter_hub_agent, may_write};
use super::archive::{By, used};
use super::presence::column;
use super::room::{Room, between_hubs, field, id_of, named, refused};
use super::threads::AUTHOR_SOURCE;
use super::{keyed, paged};
use crate::data::{Data, js, new_id, object};
use crate::error::Result;
use crate::presence::ACTIVE_PLANS;
use crate::sql::{json, one, text};

pub static SEND: LazyLock<Schema> = LazyLock::new(|| {
    let kinds = one_of(&["proposal", "objection", "fact", "agreement", "question"]);
    let mentions = array(string().min(8).max(200)).max(20);
    keyed(vec![
        ("thread_id", id().optional()),
        ("team_root_thread_id", id().optional()),
        ("channel_id", id().optional()),
        ("title", string().trim().min(1).max(200).optional()),
        ("task_id", id().optional()),
        ("text", string().trim().min(1).max(16_000)),
        ("kind", kinds.optional()),
        ("directive", boolean().optional()),
        ("mentions", mentions.default(Value::Array(Vec::new()))),
        ("reply_to", id().optional()),
        ("response_required", boolean().optional()),
        ("request_id", string().min(1).max(200)),
    ])
});
pub static INBOX: LazyLock<Schema> =
    LazyLock::new(|| keyed(paged(vec![("unread_only", boolean().default(false))])));
pub static ACK: LazyLock<Schema> = LazyLock::new(|| keyed(vec![("message_id", id())]));

/// A message as it is asked for.
struct Draft<'a> {
    input: &'a Value,
    mentions: Vec<String>,
    /// What the same request asked for has to be the same.
    hash: String,
}

fn own_text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str()
}

impl<'a> Draft<'a> {
    fn new(input: &'a Value) -> Self {
        let mut mentions: Vec<String> = Vec::new();
        for mention in input["mentions"].as_array().into_iter().flatten() {
            let mention = mention.as_str().unwrap_or_default();
            if !mentions.iter().any(|known| known == mention) {
                mentions.push(mention.to_owned());
            }
        }
        let mut sorted = mentions.clone();
        sorted.sort_by(|a, b| sort_compare(a, b));
        let of = |key: &str| own_text(input, key).map_or(JsValue::Null, js);
        let mut asked = Data::new(Some(&object([
            ("thread", of("thread_id")),
            ("channel", of("channel_id")),
            ("title", of("title")),
            ("task", of("task_id")),
            ("text", of("text")),
            ("reply", of("reply_to")),
            (
                "mentions",
                JsValue::Array(sorted.iter().map(|one| js(one.as_str())).collect()),
            ),
        ])));
        // The later fields only count when they are given: a request of before is still the same.
        if input["team_root_thread_id"].is_string() {
            asked.put("team_root_thread".into(), of("team_root_thread_id"));
        }
        if let Some(required) = input["response_required"].as_bool() {
            asked.set("response_required", required);
        }
        if input["kind"].is_string() {
            asked.put("kind".into(), of("kind"));
        }
        if let Some(directive) = input["directive"].as_bool() {
            asked.set("directive", directive);
        }
        let asked = stringify(&asked.into_value());
        Self {
            input,
            mentions,
            hash: sha256(asked.as_bytes()),
        }
    }

    fn get(&self, key: &str) -> Option<&'a str> {
        own_text(self.input, key)
    }

    fn is(&self, key: &str) -> bool {
        self.input[key] == true
    }
}

/// Where a message goes: its thread, and the plan through which its author may write there.
struct Destination {
    thread: Row,
    channel: Row,
    team: Option<Row>,
}

impl Room<'_, '_> {
    /// `turn` is the one that was open when the request arrived.
    pub(super) fn send(&self, who: &Row, input: &Value, turn: Option<&str>) -> Result<JsValue> {
        let own = id_of(who);
        let home = text(who, "channel_id");
        let query = "SELECT 1 FROM chat_channels WHERE leader_id=$1 AND id<>$2 AND closed_at IS \
                     NULL AND deleted_at IS NULL LIMIT 1";
        let leads = self.has(query, &[own.as_str().into(), home.as_str().into()])?;
        // Who can only write at home is told at once that it is closed.
        let elsewhere = leads || !inter_hub_channels(self.sql, &own)?.is_empty();
        if !elsewhere {
            self.writable(&home)?;
        }
        let message = "Elegí tu propio nick con chat_set_nick antes de escribir.";
        check(named(who), message, 409)?;
        let draft = Draft::new(input);
        let request = field(input, "request_id");
        let query = "SELECT * FROM chat_messages WHERE author_id=$1 AND request_id=$2";
        let params = [own.as_str().into(), request.into()];
        if let Some(prior) = one(self.sql, query, &params)? {
            let same = prior.text("request_hash") == Some(&draft.hash);
            check(same, "request_id ya usado con otro mensaje", 409)?;
            let thread = self.thread(prior.text("thread_id").unwrap_or_default())?;
            let thread = thread.ok_or_else(|| refused(404, "Hilo inexistente"))?;
            self.reachable(thread.text("channel_id").unwrap_or_default())?;
            self.report_turn(&own, &prior, turn, true)?;
            return json(&prior);
        }
        let thread = self.thread_for(who, &draft)?;
        let to = self.destination(who, thread, elsewhere)?;
        let (recipients, replied) = self.recipients(who, &draft, &to)?;
        let (thread, team) = (id_of(&to.thread), to.team.as_ref().map(id_of));
        let sent = one(
            self.sql,
            "INSERT INTO chat_messages(id,thread_id,author_id,text,reply_to,request_id,\
             request_hash,kind,directive_plan_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING *",
            &[
                new_id().into(),
                thread.as_str().into(),
                own.as_str().into(),
                draft.get("text").into(),
                draft.get("reply_to").into(),
                request.into(),
                draft.hash.as_str().into(),
                draft.get("kind").into(),
                team.clone().filter(|_| draft.is("directive")).into(),
            ],
        )?;
        let sent = sent.ok_or_else(|| refused(500, "error interno"))?;
        let id = id_of(&sent);
        for recipient in &recipients {
            self.sql.query(
                "INSERT INTO chat_deliveries(message_id,recipient_id,response_required) \
                 VALUES($1,$2,$3)",
                &[
                    id.as_str().into(),
                    recipient.as_str().into(),
                    i32::from(draft.is("response_required")).into(),
                ],
            )?;
        }
        if let Some(replied) = &replied {
            self.answered(&own, &id_of(replied), &id)?;
        }
        self.report_turn(&own, &sent, turn, false)?;
        if let Some(team) = team {
            let what = object([
                ("message_id", js(id.as_str())),
                ("request_hash", js(draft.hash.as_str())),
            ]);
            self.sql.query(
                "INSERT INTO chat_team_events(id,team_id,type,actor_session_id,source_channel_id,\
                 target_thread_id,payload) VALUES($1,$2,'chat_message',$3,$4,$5,$6)",
                &[
                    new_id().into(),
                    team.into(),
                    own.as_str().into(),
                    home.into(),
                    thread.as_str().into(),
                    Param::Json(what),
                ],
            )?;
        }
        let query = "UPDATE chat_threads SET updated_at=now(),archived_notice=0 WHERE id=$1";
        self.sql.query(query, &[thread.into()])?;
        let by = By {
            session: Some(&own),
            user: None,
        };
        used(self.sql, &id_of(&to.channel), "message", by)?;
        json(&sent)
    }

    fn check_task(&self, task: Option<&str>, channel: &str, message: &str) -> Result<()> {
        let Some(task) = task.filter(|task| !task.is_empty()) else {
            return Ok(());
        };
        let query = "SELECT id FROM tasks WHERE id=$1 AND project_id=(SELECT project_id FROM \
                     chat_channels WHERE id=$2)";
        let same = self.has(query, &[task.into(), channel.into()])?;
        Ok(check(same, message, 400)?)
    }

    fn begin_thread(
        &self,
        who: &Row,
        channel: &str,
        title: &str,
        task: Option<&str>,
        root: Option<&str>,
    ) -> Result<Row> {
        let query = "INSERT INTO \
                     chat_threads(id,channel_id,title,created_by,task_id,team_root_thread_id) \
                     VALUES($1,$2,$3,$4,$5,$6) RETURNING *";
        let params = [
            new_id().into(),
            channel.into(),
            title.into(),
            who.text("id").into(),
            task.into(),
            root.into(),
        ];
        let begun = one(self.sql, query, &params)?;
        begun.ok_or_else(|| refused(500, "error interno"))
    }

    /// The thread it names, or a new one: of its team, or of a channel where it may begin them.
    fn thread_for(&self, who: &Row, draft: &Draft<'_>) -> Result<Row> {
        let (title, channel) = (draft.get("title"), draft.get("channel_id"));
        let root = draft.get("team_root_thread_id");
        if let Some(thread) = draft.get("thread_id") {
            let message = "team_root_thread_id sólo crea un hilo nuevo; no puede retaggear uno \
                           existente.";
            check(root.is_none(), message, 400)?;
            let thread = self.thread(thread)?;
            return thread.ok_or_else(|| refused(404, "Hilo inexistente"));
        }
        let (own, home) = (id_of(who), text(who, "channel_id"));
        if let Some(root) = root {
            let message = "Un hilo de equipo requiere title.";
            let title = title.ok_or_else(|| refused(400, message))?;
            let missing = "Hilo raíz inexistente";
            let root = self.thread(root)?.ok_or_else(|| refused(404, missing))?;
            let message = "team_root_thread_id debe referirse al hilo raíz canónico, no a un hilo \
                           hijo.";
            check(root.text("team_root_thread_id").is_none(), message, 400)?;
            let master = text(&root, "channel_id");
            let team = self.team_of_thread(who, &root)?.filter(|team| {
                let same = team.text("root_thread_id") == root.text("id");
                same && team.text("master_channel_id") == Some(&master)
            });
            let message = "Sólo el coordinador o un miembro vigente puede crear un hilo de este \
                           equipo activo.";
            check(team.is_some(), message, 403)?;
            let message = "El hilo de equipo pertenece al canal master de su raíz.";
            let same = channel.is_none_or(|channel| channel == master);
            check(same, message, 400)?;
            let task = draft.get("task_id").or(root.text("task_id"));
            let message = "La tarea no pertenece al proyecto del equipo.";
            self.check_task(task, &master, message)?;
            return self.begin_thread(who, &master, title, task, root.text("id"));
        }
        let query = format!(
            "SELECT p.root_thread_id FROM chat_team_members m JOIN chat_team_plans p ON \
             p.id=m.team_id WHERE m.session_id=$1 AND m.channel_id=$2 AND m.state='joined' AND \
             p.state IN ({ACTIVE_PLANS})"
        );
        let params = [own.as_str().into(), home.as_str().into()];
        let member = one(self.sql, &query, &params)?;
        // A worker names the channel between hubs where it also takes part.
        let abroad = channel.filter(|channel| *channel != home);
        let abroad = match abroad {
            Some(channel) => is_inter_hub_agent(self.sql, &own, channel)?,
            None => false,
        };
        let message = "La tarea no pertenece al proyecto";
        let task = draft.get("task_id");
        if let Some(member) = member.filter(|_| !abroad) {
            let title = title.filter(|_| channel.is_none_or(|channel| channel == home));
            let wrong = "Para iniciar un tema usá title y el channel_id propio, o \
                         team_root_thread_id.";
            let title = title.ok_or_else(|| refused(400, wrong))?;
            let gone = || refused(403, "El equipo ya no está activo.");
            let root = self.thread(member.text("root_thread_id").unwrap_or_default())?;
            let root = root.ok_or_else(gone)?;
            if self.team_of_thread(who, &root)?.is_none() {
                return Err(gone());
            }
            let master = text(&root, "channel_id");
            self.check_task(task, &master, message)?;
            let task = task.or(root.text("task_id"));
            return self.begin_thread(who, &master, title, task, root.text("id"));
        }
        let wrong = "Para iniciar un hilo usá el channel_id de tu sesión (o de un canal que \
                     liderás) y un título";
        let (title, channel) = title.zip(channel).ok_or_else(|| refused(400, wrong))?;
        let may = channel == home
            || abroad
            || may_write(self.sql, &own, channel)? == Some(Membership::Leader);
        check(may, wrong, 400)?;
        self.check_task(task, channel, message)?;
        self.begin_thread(who, channel, title, task, None)
    }

    fn destination(&self, who: &Row, thread: Row, elsewhere: bool) -> Result<Destination> {
        let id = text(&thread, "channel_id");
        self.reachable(&id)?;
        let rooted = self.team_root(&thread)?;
        let own = who.text("id").unwrap_or_default();
        let part = match rooted {
            true => None,
            false => may_write(self.sql, own, &id)?,
        };
        let team = if part.is_some() {
            self.writable(&id)?;
            None
        } else {
            let team = self.team_of_thread(who, &thread)?;
            let message = if rooted {
                "Sólo el master y miembros vinculados pueden escribir en un hilo activo de su \
                 equipo."
            } else {
                "No estás asociado a este canal (o fuiste desplazado de su liderazgo): podés \
                 leerlo, no escribir. Para recuperar un canal tomado usá \
                 memory_chat_take_leadership."
            };
            check(team.is_some(), message, 403)?;
            if elsewhere {
                self.writable(who.text("channel_id").unwrap_or_default())?;
            }
            team
        };
        let missing = || refused(404, "Canal inexistente");
        Ok(Destination {
            channel: self.channel(&id)?.ok_or_else(missing)?,
            thread,
            team,
        })
    }

    /// Who gets the message, and the one it answers.
    fn recipients(
        &self,
        who: &Row,
        draft: &Draft<'_>,
        to: &Destination,
    ) -> Result<(Vec<String>, Option<Row>)> {
        let own = id_of(who);
        let shared = between_hubs(&to.channel);
        let mut recipients: Vec<String> = Vec::new();
        let add = |recipients: &mut Vec<String>, id: String| {
            if !recipients.contains(&id) {
                recipients.push(id);
            }
        };
        let mentions = draft.mentions.clone();
        let mentions = match shared {
            true => self.resolve_mentions(&id_of(&to.channel), mentions)?,
            false => mentions,
        };
        for mention in mentions {
            add(&mut recipients, mention);
        }
        let mut replied = None;
        if let Some(reply) = draft.get("reply_to") {
            let query = "SELECT * FROM chat_messages WHERE id=$1 AND thread_id=$2";
            let params = [reply.into(), to.thread.text("id").into()];
            let message = "La respuesta debe apuntar al mismo hilo";
            let found = one(self.sql, query, &params)?.ok_or_else(|| refused(400, message))?;
            let author = text(&found, "author_id");
            let displaced = to.channel.text("displaced_leader_id") == Some(&author);
            let query = "SELECT 1 FROM chat_sessions WHERE id=$1 AND closed_at IS NULL AND \
                         removed_at IS NULL";
            let there = self.has(query, &[author.as_str().into()])?;
            if author != own && !displaced && there {
                add(&mut recipients, author);
            }
            replied = Some(found);
        }
        // A report or an order has to arrive also when nobody was mentioned.
        if let Some(team) = &to.team
            && recipients.is_empty()
            && replied.is_none()
        {
            let leader = text(team, "created_by");
            let other = if own == leader {
                let query = "SELECT session_id FROM chat_team_members WHERE team_id=$1 AND \
                             work_thread_id=$2 AND state='joined'";
                let params = [team.text("id").into(), to.thread.text("id").into()];
                let member = one(self.sql, query, &params)?;
                member.and_then(|member| member.text("session_id").map(str::to_owned))
            } else {
                Some(leader)
            };
            if let Some(other) = other.filter(|other| *other != own)
                && self.is_of_team(team, &other)?
            {
                recipients.push(other);
            }
        }
        let any = !recipients.is_empty();
        let message = "Un pedido de respuesta necesita al menos un destinatario.";
        check(!draft.is("response_required") || any, message, 400)?;
        if draft.is("directive") {
            let leads = to.team.as_ref().is_some_and(|team| {
                let own = team.text("created_by") == Some(&own);
                own && !shared
            });
            let message = "Sólo el coordinador de un equipo local activo envía directivas, en los \
                           hilos de ese equipo.";
            check(leads, message, 403)?;
            let message = "Una directiva necesita mencionar al menos a un miembro del equipo.";
            check(any, message, 400)?;
        }
        let message = "Este hilo está resuelto; reabrilo antes de continuar el mismo objetivo.";
        check(to.thread.text("state") == Some("open"), message, 409)?;
        for recipient in &recipients {
            let message = "No podés despertarte mencionándote a vos mismo";
            check(*recipient != own, message, 400)?;
            self.may_receive(recipient, to)?;
        }
        Ok((recipients, replied))
    }

    fn is_of_team(&self, team: &Row, session: &str) -> Result<bool> {
        self.has(
            "SELECT s.id FROM chat_sessions s JOIN chat_channels c ON c.id=s.channel_id WHERE \
             s.id=$2 AND s.closed_at IS NULL AND s.removed_at IS NULL AND c.closed_at IS NULL AND \
             ((s.id=$3 AND s.channel_id=$4) OR EXISTS(SELECT 1 FROM chat_team_members m WHERE \
             m.team_id=$1 AND m.session_id=s.id AND m.channel_id=s.channel_id AND \
             m.state='joined'))",
            &[
                team.text("id").into(),
                session.into(),
                team.text("created_by").into(),
                team.text("master_channel_id").into(),
            ],
        )
    }

    fn may_receive(&self, recipient: &str, to: &Destination) -> Result<()> {
        let target = self.session(recipient)?;
        let person = target
            .as_ref()
            .is_some_and(|target| target.text("cli_kind") == Some("hub"));
        let message = "Sólo se menciona a agentes; la persona lee el hilo en la UI.";
        check(!person, message, 400)?;
        if let Some(team) = &to.team {
            if target.is_none() {
                return Err(refused(400, self.wrong_mention(team, recipient)?));
            }
            let message = "La mención debe pertenecer al equipo vinculado a este hilo.";
            return Ok(check(self.is_of_team(team, recipient)?, message, 400)?);
        }
        let channel = to.channel.text("id");
        let part = match &target {
            None => false,
            Some(target) => {
                let displaced = to.channel.text("displaced_leader_id") == Some(recipient);
                (target.text("channel_id") == channel && !displaced)
                    || to.channel.text("leader_id") == Some(recipient)
                    || (between_hubs(&to.channel)
                        && is_inter_hub_agent(self.sql, recipient, channel.unwrap_or_default())?)
            }
        };
        check(part, "La mención debe pertenecer al mismo canal.", 400)?;
        let out = target.is_some_and(|target| target.text("removed_at").is_some());
        let message = "La mención no puede dirigirse a una sesión expulsada";
        Ok(check(!out, message, 400)?)
    }

    /// A name, or an id of before, is the usual mistake: the answer gives the current id.
    fn wrong_mention(&self, team: &Row, mention: &str) -> Result<String> {
        let named = one(
            self.sql,
            "SELECT s.id FROM chat_sessions s WHERE (s.nickname=$2 OR s.label=$2) AND s.closed_at \
             IS NULL AND s.removed_at IS NULL AND ((s.id=$3 AND s.channel_id=$4) OR EXISTS(SELECT \
             1 FROM chat_team_members m WHERE m.team_id=$1 AND m.session_id=s.id AND \
             m.state='joined'))",
            &[
                team.text("id").into(),
                mention.into(),
                team.text("created_by").into(),
                team.text("master_channel_id").into(),
            ],
        )?;
        Ok(match named {
            Some(named) => format!(
                "«{mention}» es un nick; mencioná su id de sesión: {}.",
                id_of(&named)
            ),
            None => "La mención debe ser el id de sesión vigente de un miembro del equipo; \
                     consultá memory_chat_agents."
                .to_owned(),
        })
    }

    fn answered(&self, session: &str, asked: &str, answer: &str) -> Result<()> {
        self.sql.query(
            "UPDATE chat_deliveries SET \
             response_message_id=COALESCE(response_message_id,$3),read_at=COALESCE(read_at,now()),\
             handled_at=COALESCE(handled_at,now()) WHERE message_id=$1 AND recipient_id=$2 AND \
             cancelled_at IS NULL",
            &[asked.into(), session.into(), answer.into()],
        )?;
        self.sql.query(
            "UPDATE chat_status_notices SET cancelled_at=now(),error='El pedido ya recibió \
             respuesta' WHERE cause='response_due' AND turn_id=$1 AND session_id=$2 AND handled_at \
             IS NULL AND cancelled_at IS NULL",
            &[format!("response:{asked}").into(), session.into()],
        )?;
        Ok(())
    }

    /// What waits for the session. To read it is not to have done it.
    pub(super) fn inbox(&self, who: &Row, input: &Value) -> Result<JsValue> {
        let own = id_of(who);
        self.activate(&own)?;
        self.seen(&own)?;
        let query = format!(
            "SELECT * FROM (SELECT \
             m.id,m.thread_id,m.author_id,m.text,m.reply_to,m.request_id,m.created_at,m.seq,\
             s.label AS author_label,s.cli_kind,{AUTHOR_SOURCE} AS author_source,'mention' AS \
             kind,t.title,d.read_at,d.handled_at,d.response_required,NULL AS session_id,NULL AS \
             turn_id,NULL AS cause,NULL AS work_thread_id,NULL AS payload,m.directive_plan_id FROM \
             chat_deliveries d JOIN chat_messages m ON m.id=d.message_id JOIN chat_threads t ON \
             t.id=m.thread_id JOIN chat_sessions s ON s.id=m.author_id WHERE d.recipient_id=$1 AND \
             d.handled_at IS NULL AND d.cancelled_at IS NULL AND ($2=0 OR d.read_at IS NULL) AND \
             ($3=1 OR t.channel_id NOT IN (SELECT id FROM chat_channels WHERE kind='inter-hub')) \
             UNION ALL SELECT id,NULL,'agenthub-system',text,NULL,NULL,created_at,NULL,'Agent \
             Hub','hub','hub','status_notice',NULL,read_at,handled_at,0,session_id,turn_id,cause,\
             work_thread_id,payload,NULL FROM chat_status_notices WHERE recipient_id=$1 AND \
             handled_at IS NULL AND cancelled_at IS NULL AND ($2=0 OR read_at IS NULL) AND ($3=1 \
             OR channel_id IS NULL OR channel_id NOT IN (SELECT id FROM chat_channels WHERE \
             kind='inter-hub')))"
        );
        let unread = i32::from(input["unread_only"] == true);
        let params = vec![own.as_str().into(), unread.into(), self.flags()];
        let page = self.page(&query, params, "created_at,id", input)?;
        let mut items = Vec::with_capacity(page.rows.len());
        for item in &page.rows {
            let params = [item.text("id").into(), own.as_str().into()];
            if item.text("kind") == Some("status_notice") {
                let query = "UPDATE chat_status_notices SET read_at=COALESCE(read_at,now()) WHERE \
                             id=$1 AND recipient_id=$2 AND cancelled_at IS NULL";
                self.sql.query(query, &params)?;
            } else {
                for query in [
                    "UPDATE chat_deliveries SET read_at=COALESCE(read_at,now()) WHERE \
                     message_id=$1 AND recipient_id=$2 AND cancelled_at IS NULL",
                    "INSERT OR IGNORE INTO chat_read_receipts(session_id,message_id) VALUES($2,$1)",
                ] {
                    self.sql.query(query, &params)?;
                }
            }
            items.push(Data::new(Some(&json(item)?)));
        }
        self.tell_authority(&mut items, Some(&own))?;
        let items = items.into_iter().map(Data::into_value).collect();
        let mut answer = Data::new(Some(&page.answer(items)));
        let home = who.text("channel_id").unwrap_or_default();
        answer.put("team".into(), self.team(home, false, Some(&own))?);
        answer.put("usage_notices".into(), self.usage_notices(&own, true)?);
        Ok(answer.into_value())
    }

    pub(super) fn acknowledge(&self, who: &Row, input: &Value) -> Result<JsValue> {
        let own = who.text("id");
        let params =
            || -> [Param; 3] { [field(input, "message_id").into(), own.into(), self.flags()] };
        let owed = self.has(
            "SELECT 1 FROM chat_deliveries d JOIN chat_messages m ON m.id=d.message_id JOIN \
             chat_threads t ON t.id=m.thread_id JOIN chat_channels c ON c.id=t.channel_id WHERE \
             d.message_id=$1 AND d.recipient_id=$2 AND d.response_required=1 AND \
             d.response_message_id IS NULL AND d.cancelled_at IS NULL AND ($3=1 OR \
             c.kind<>'inter-hub')",
            &params(),
        )?;
        let message = "Reply in this thread with reply_to before marking the request handled; if \
                       blocked, reply with the concrete reason.";
        check(!owed, message, 409)?;
        let delivery = one(
            self.sql,
            "UPDATE chat_deliveries SET \
             read_at=COALESCE(read_at,now()),handled_at=COALESCE(handled_at,now()) WHERE \
             message_id=$1 AND recipient_id=$2 AND cancelled_at IS NULL AND ($3=1 OR EXISTS(SELECT \
             1 FROM chat_messages m JOIN chat_threads t ON t.id=m.thread_id JOIN chat_channels c \
             ON c.id=t.channel_id WHERE m.id=chat_deliveries.message_id AND c.kind<>'inter-hub')) \
             RETURNING *",
            &params(),
        )?;
        if let Some(delivery) = delivery {
            return json(&delivery);
        }
        let notice = one(
            self.sql,
            "UPDATE chat_status_notices SET \
             read_at=COALESCE(read_at,now()),handled_at=COALESCE(handled_at,now()) WHERE id=$1 AND \
             recipient_id=$2 AND ($3=1 OR channel_id IS NULL OR channel_id NOT IN (SELECT id FROM \
             chat_channels WHERE kind='inter-hub')) RETURNING id,handled_at",
            &params(),
        )?;
        let message = "La mención o aviso no está destinado a esta sesión";
        let notice = notice.ok_or_else(|| refused(403, message))?;
        Ok(object([
            ("id", column(&notice, "id")),
            ("handled_at", column(&notice, "handled_at")),
        ]))
    }
}
