//! `interhub/chat.ts`: what the envelopes of other hubs write in the chat of this one, and the
//! questions that move from the leader of one hub to the leader of another.
//!
//! Nothing here trusts a payload about who sent it: the hub is the one of the verified envelope,
//! and the author has to be the signed agent and belong to that hub in the channel.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use hub_contracts::error::{check, parse};
use hub_contracts::interhub::{
    INTERHUB_CHANNEL_KIND, INTERHUB_CLOCK_SKEW_MS, INTERHUB_ESCALATION_TIMEOUT_MS,
};
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, array, object, one_of, string, variants};
use hub_js::parse_date;
use hub_store::{Row, Transaction};
use serde_json::Value;

use crate::agents::access::{iso, membership};
use crate::agents::between_hubs::{REMOTE, stand_in};
use crate::data::{new_id, string as string_of};
use crate::error::Result;
use crate::presence::ACTIVE_PLANS;
use crate::sharing::projects::Book;
use crate::sql::{exists, one, text};

/// Sender of the notices of a question that moved, followed by its id.
const ESCALATION: &str = "interhub-escalation:";

/// Production value is the shared constant; only a test process may shorten it.
pub(super) fn escalation_timeout() -> i64 {
    let testing = std::env::var("NODE_ENV").is_ok_and(|value| value == "test");
    let shortened = testing
        .then(|| std::env::var("AGENTHUB_INTERHUB_ESCALATION_MS").ok())
        .flatten()
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0);
    #[allow(clippy::cast_possible_wrap)]
    shortened.unwrap_or(INTERHUB_ESCALATION_TIMEOUT_MS as i64)
}

fn hidden(value: &str) -> bool {
    static HIDDEN: LazyLock<Option<regress::Regex>> =
        LazyLock::new(|| regress::Regex::with_flags(r"[\p{Cc}\p{Cf}]", "u").ok());
    HIDDEN
        .as_ref()
        .is_none_or(|hidden| hidden.find(value).is_some())
}

fn shown(value: &Value) -> Result<bool, &'static str> {
    let value = value.as_str().unwrap_or_default();
    Ok(!value.trim().is_empty() && !hidden(value))
}

fn filled(value: &Value) -> Result<bool, &'static str> {
    Ok(!value.as_str().unwrap_or_default().trim().is_empty())
}

fn visible(max: u32) -> Schema {
    string()
        .min(1)
        .max(max)
        .refine_with(shown, "Texto vacío o con caracteres de control")
}

fn at() -> Schema {
    string().datetime(false)
}

fn hub_id() -> Schema {
    string().regex("^[a-f0-9]{64}$")
}

fn session_id() -> Schema {
    string().min(1).max(200).regex("^[A-Za-z0-9:._-]+$")
}

fn remote_session() -> Schema {
    object(vec![
        ("id", session_id()),
        ("label", visible(200)),
        ("cli_kind", string().regex("^[a-z0-9_-]{1,40}$")),
        ("role", one_of(&["leader", "member"])),
    ])
    .strict()
}

fn tagged(kind: &'static [&'static str], field: &'static str, body: Schema) -> Schema {
    object(vec![("type", one_of(kind)), (field, body)]).strict()
}

/// The contract of every chat payload; the signed log and the chat both apply it.
pub(super) static PAYLOAD: LazyLock<Schema> = LazyLock::new(|| {
    let thread = object(vec![
        ("id", id()),
        ("title", visible(200)),
        ("author", remote_session()),
        ("created_at", at()),
    ])
    .strict();
    let message = object(vec![
        ("id", id()),
        ("thread_id", id()),
        ("author", remote_session()),
        (
            "text",
            string()
                .min(1)
                .max(16_000)
                .refine_with(filled, "Texto vacío"),
        ),
        ("mentions", array(session_id()).max(20)),
        ("reply_to", id().nullable()),
        (
            "kind",
            one_of(&["proposal", "objection", "fact", "agreement", "question"]).nullable(),
        ),
        ("created_at", at()),
    ])
    .strict();
    let presence = object(vec![
        ("session", remote_session()),
        ("state", one_of(&["online", "offline", "unknown"])),
        ("occurred_at", at()),
    ])
    .strict();
    let escalation = object(vec![
        ("id", id()),
        ("thread_id", id()),
        ("question_message_id", id()),
        ("from_hub_id", hub_id()),
        ("to_hub_id", hub_id()),
        ("created_at", at()),
    ])
    .strict();
    let resolution = object(vec![
        ("escalation_id", id()),
        ("hub_id", hub_id()),
        ("resolved_at", at()),
    ])
    .strict();
    variants(
        "type",
        vec![
            tagged(&["thread"], "thread", thread),
            tagged(&["message"], "message", message),
            tagged(&["presence"], "presence", presence),
            tagged(&["escalation"], "escalation", escalation),
            tagged(&["escalation_resolved"], "resolution", resolution),
        ],
    )
});

static HUB_NAME: LazyLock<Schema> = LazyLock::new(|| visible(200));

/// A chat envelope whose signature, membership and peer were already verified.
pub(super) struct Incoming {
    pub id: String,
    pub channel_id: String,
    pub origin_hub_id: String,
    pub origin_hub_name: String,
    pub origin_agent_id: Option<String>,
    pub occurred_at: String,
    pub payload: Value,
}

fn of(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

fn times(payload: &Value) -> String {
    match payload["type"].as_str().unwrap_or_default() {
        "thread" => of(&payload["thread"], "created_at"),
        "message" => of(&payload["message"], "created_at"),
        "presence" => of(&payload["presence"], "occurred_at"),
        "escalation" => of(&payload["escalation"], "created_at"),
        _ => of(&payload["resolution"], "resolved_at"),
    }
}

/// The name in a stored identity, which may be broken.
pub(super) fn identity_name(row: &Row) -> Option<String> {
    let identity = match row.json("peer_identity") {
        Ok(Some(identity)) => Some(identity.clone()),
        _ => row
            .text("peer_identity")
            .and_then(|text| hub_js::parse(text).ok()),
    };
    let name = identity.and_then(|identity| string_of(identity.get("name")));
    name.filter(|name| !name.trim().is_empty())
}

fn channel(sql: &Transaction<'_>, channel_id: &str) -> Result<Row> {
    let row = one(
        sql,
        "SELECT * FROM chat_channels WHERE id=$1 AND kind=$2 AND closed_at IS NULL AND deleted_at \
         IS NULL",
        &[channel_id.into(), INTERHUB_CHANNEL_KIND.into()],
    )?;
    check(row.is_some(), "Canal entre hubs inexistente.", 404)?;
    row.ok_or_else(|| hub_contracts::ContractError::internal().into())
}

fn member(sql: &Transaction<'_>, channel_id: &str, hub: &str) -> Result<Option<Row>> {
    one(
        sql,
        "SELECT hub_id,peer_identity,leader_session_id,leader_label FROM interhub_members WHERE \
         channel_id=$1 AND hub_id=$2 AND removed_at IS NULL",
        &[channel_id.into(), hub.into()],
    )
}

struct Arrival<'a, 'b, 't> {
    book: &'a Book<'b, 't>,
    envelope: &'a Incoming,
    member: Row,
    channel: Row,
    local: &'a str,
    /// With the module that shares off no notice of an escalation is created.
    notices: bool,
}

/// Materializes one envelope of another hub. `false` when it had already been received.
pub(super) fn receive(
    book: &Book<'_, '_>,
    envelope: &Incoming,
    local: &str,
    notices: bool,
) -> Result<bool> {
    parse::<Value>(
        &HUB_NAME,
        Some(&Value::from(envelope.origin_hub_name.as_str())),
    )?;
    let payload: Value = parse(&PAYLOAD, Some(&envelope.payload))?;
    let limit = book
        .now_ms
        .saturating_add(i64::try_from(INTERHUB_CLOCK_SKEW_MS).unwrap_or_default());
    for value in [envelope.occurred_at.clone(), times(&payload)] {
        let within = parse_date(&value).is_some_and(|date| date <= limit);
        check(within, "Sobre inter-hub con fecha futura", 400)?;
    }
    check(
        envelope.origin_hub_id != local,
        "Un hub no materializa sus propios sobres",
        400,
    )?;
    let sql = book.sql;
    let channel = channel(sql, &envelope.channel_id)?;
    let member = member(sql, &envelope.channel_id, &envelope.origin_hub_id)?;
    check(
        member.is_some(),
        "El hub de origen no es miembro vigente del canal",
        403,
    )?;
    let Some(member) = member else {
        return Ok(false);
    };
    let inserted = sql.query(
        "INSERT OR IGNORE INTO \
         interhub_received_envelopes(envelope_id,channel_id,origin_hub_id,origin_peer_id,\
         occurred_at) VALUES($1,$2,$3,$4,$5) RETURNING envelope_id",
        &[
            envelope.id.as_str().into(),
            envelope.channel_id.as_str().into(),
            envelope.origin_hub_id.as_str().into(),
            envelope.origin_hub_id.as_str().into(),
            envelope.occurred_at.as_str().into(),
        ],
    )?;
    if inserted.is_empty() {
        return Ok(false);
    }
    let arrival = Arrival {
        book,
        envelope,
        member,
        channel,
        local,
        notices,
    };
    match payload["type"].as_str().unwrap_or_default() {
        "presence" => arrival.presence(&payload["presence"])?,
        "thread" => arrival.thread(&payload["thread"])?,
        "message" => arrival.message(&payload["message"])?,
        "escalation" => arrival.escalation(&payload["escalation"])?,
        _ => arrival.resolution(&payload["resolution"])?,
    }
    Ok(true)
}

impl Arrival<'_, '_, '_> {
    fn leader(&self) -> Option<&str> {
        self.member.text("leader_session_id")
    }

    fn presence(&self, presence: &Value) -> Result<()> {
        let session = &presence["session"];
        let session_id = of(session, "id");
        check(
            self.envelope.origin_agent_id.as_deref() == Some(session_id.as_str()),
            "La presencia no corresponde al agente firmado por el hub de origen",
            403,
        )?;
        // At most one leader per channel and hub: the role follows the signed membership.
        let role = match self.leader() == Some(session_id.as_str()) {
            true => "leader",
            false => "member",
        };
        let (channel, hub) = (&self.envelope.channel_id, &self.envelope.origin_hub_id);
        self.book.sql.query(
            "INSERT INTO \
             interhub_remote_sessions(channel_id,hub_id,session_id,label,cli_kind,role,state,\
             peer_id,occurred_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON \
             CONFLICT(channel_id,hub_id,session_id) DO UPDATE SET \
             label=excluded.label,cli_kind=excluded.cli_kind,role=excluded.role,\
             state=excluded.state,peer_id=excluded.peer_id,occurred_at=excluded.occurred_at,\
             updated_at=now() WHERE excluded.occurred_at>=interhub_remote_sessions.occurred_at",
            &[
                channel.as_str().into(),
                hub.as_str().into(),
                session_id.as_str().into(),
                of(session, "label").into(),
                of(session, "cli_kind").into(),
                role.into(),
                of(presence, "state").into(),
                hub.as_str().into(),
                of(presence, "occurred_at").into(),
            ],
        )?;
        self.book.sql.query(
            "UPDATE chat_sessions SET label=$2 WHERE id=$1 AND cli_kind=$3",
            &[
                stand_in(channel, hub, &session_id).into(),
                of(session, "label").into(),
                REMOTE.into(),
            ],
        )?;
        Ok(())
    }

    /// The signed agent, listed in the roster of its hub. Returns the session that stands for it
    /// here and whether it leads that hub.
    fn author(&self, author: &Value) -> Result<(String, bool)> {
        let author_id = of(author, "id");
        check(
            self.envelope.origin_agent_id.as_deref() == Some(author_id.as_str()),
            "El autor no coincide con el agente firmado por el hub de origen",
            403,
        )?;
        let (channel, hub) = (&self.envelope.channel_id, &self.envelope.origin_hub_id);
        let sql = self.book.sql;
        let announced = one(
            sql,
            "SELECT label FROM interhub_remote_sessions WHERE channel_id=$1 AND hub_id=$2 AND \
             session_id=$3",
            &[
                channel.as_str().into(),
                hub.as_str().into(),
                author_id.as_str().into(),
            ],
        )?;
        let leader = self.leader() == Some(author_id.as_str());
        check(
            leader || announced.is_some(),
            "El autor no figura en el roster firmado de su hub en este canal",
            409,
        )?;
        let label = announced
            .as_ref()
            .and_then(|row| row.text("label").map(str::to_owned))
            .unwrap_or_else(|| match leader {
                true => text(&self.member, "leader_label"),
                false => of(author, "label"),
            });
        let placeholder = stand_in(channel, hub, &author_id);
        sql.query(
            "INSERT INTO \
             chat_sessions(id,agent_id,key_hash,label,cli_kind,channel_id,state,event_at,\
             closed_at) VALUES($1,$1,$1,$2,$3,$4,'offline',now(),now()) ON CONFLICT(id) DO UPDATE \
             SET label=excluded.label WHERE chat_sessions.cli_kind=excluded.cli_kind",
            &[
                placeholder.as_str().into(),
                label.into(),
                REMOTE.into(),
                channel.as_str().into(),
            ],
        )?;
        let ours = one(
            sql,
            "SELECT cli_kind,channel_id FROM chat_sessions WHERE id=$1",
            &[placeholder.as_str().into()],
        )?;
        let ours = ours.is_some_and(|row| {
            row.text("cli_kind") == Some(REMOTE) && row.text("channel_id") == Some(channel.as_str())
        });
        check(
            ours,
            "Identidad remota en conflicto con una sesión local",
            409,
        )?;
        Ok((placeholder, leader))
    }

    fn thread(&self, thread: &Value) -> Result<()> {
        let (author, _) = self.author(&thread["author"])?;
        let sql = self.book.sql;
        let channel = self.envelope.channel_id.as_str();
        let thread_id = of(thread, "id");
        let elsewhere = "El hilo inter-hub ya pertenece a otro canal";
        let existing = one(
            sql,
            "SELECT channel_id FROM chat_threads WHERE id=$1",
            &[thread_id.as_str().into()],
        )?;
        if let Some(existing) = existing {
            check(existing.text("channel_id") == Some(channel), elsewhere, 409)?;
            return Ok(());
        }
        let staged = one(
            sql,
            "SELECT channel_id FROM interhub_thread_staging WHERE thread_id=$1",
            &[thread_id.as_str().into()],
        )?;
        if let Some(staged) = staged {
            check(staged.text("channel_id") == Some(channel), elsewhere, 409)?;
            return Ok(());
        }
        sql.query(
            "INSERT INTO \
             interhub_thread_staging(thread_id,channel_id,title,author_session_id,origin_hub_id,\
             envelope_id,thread_created_at) VALUES($1,$2,$3,$4,$5,$6,$7)",
            &[
                thread_id.into(),
                channel.into(),
                of(thread, "title").into(),
                author.into(),
                self.envelope.origin_hub_id.as_str().into(),
                self.envelope.id.as_str().into(),
                of(thread, "created_at").into(),
            ],
        )?;
        Ok(())
    }

    fn message(&self, message: &Value) -> Result<()> {
        let sql = self.book.sql;
        let channel = self.envelope.channel_id.as_str();
        let (thread_id, message_id) = (of(message, "thread_id"), of(message, "id"));
        let thread = exists(
            sql,
            "SELECT id FROM chat_threads WHERE id=$1 AND channel_id=$2",
            &[thread_id.as_str().into(), channel.into()],
        )?;
        // A remote thread exists here once its first message arrives; until then it waits.
        let staged = match thread {
            true => None,
            false => one(
                sql,
                "SELECT * FROM interhub_thread_staging WHERE thread_id=$1 AND channel_id=$2",
                &[thread_id.as_str().into(), channel.into()],
            )?,
        };
        check(
            thread || staged.is_some(),
            "El mensaje inter-hub refiere a un hilo inexistente",
            409,
        )?;
        let (author, leader) = self.author(&message["author"])?;
        // A colliding id never gains a remote origin: only the same message sent again in another
        // envelope is accepted, and changes nothing.
        let known = "SELECT 1 FROM chat_messages WHERE id=$1";
        if exists(sql, known, &[message_id.as_str().into()])? {
            let same = exists(
                sql,
                "SELECT 1 FROM chat_messages m JOIN interhub_message_origins o ON \
                 o.message_id=m.id WHERE m.id=$1 AND m.thread_id=$2 AND m.author_id=$3 AND \
                 o.hub_id=$4",
                &[
                    message_id.as_str().into(),
                    thread_id.as_str().into(),
                    author.as_str().into(),
                    self.envelope.origin_hub_id.as_str().into(),
                ],
            )?;
            check(
                same,
                "El id del mensaje inter-hub ya pertenece a otro mensaje",
                409,
            )?;
            return Ok(());
        }
        let replied = match message["reply_to"].as_str() {
            Some(reply_to) => one(
                sql,
                "SELECT m.id,m.author_id,o.message_id AS remote FROM chat_messages m LEFT JOIN \
                 interhub_message_origins o ON o.message_id=m.id WHERE m.id=$1 AND m.thread_id=$2",
                &[reply_to.into(), thread_id.as_str().into()],
            )?,
            None => None,
        };
        if let Some(staged) = staged {
            sql.query(
                "INSERT INTO chat_threads(id,channel_id,title,created_by,created_at,updated_at) \
                 VALUES($1,$2,$3,$4,$5,$5)",
                &[
                    text(&staged, "thread_id").into(),
                    text(&staged, "channel_id").into(),
                    text(&staged, "title").into(),
                    text(&staged, "author_session_id").into(),
                    text(&staged, "thread_created_at").into(),
                ],
            )?;
            sql.query(
                "UPDATE interhub_thread_staging SET materialized_at=now() WHERE thread_id=$1",
                &[text(&staged, "thread_id").into()],
            )?;
        }
        let replied_id = replied.as_ref().map(|row| text(row, "id"));
        sql.query(
            "INSERT INTO \
             chat_messages(id,thread_id,author_id,text,reply_to,request_id,request_hash,kind,\
             created_at) VALUES($1,$2,$3,$4,$5,$6,$6,$7,$8)",
            &[
                message_id.as_str().into(),
                thread_id.as_str().into(),
                author.as_str().into(),
                of(message, "text").into(),
                replied_id.clone().into(),
                self.envelope.id.as_str().into(),
                message["kind"].as_str().map(str::to_owned).into(),
                of(message, "created_at").into(),
            ],
        )?;
        let role = if leader { "leader" } else { "member" };
        sql.query(
            "INSERT INTO \
             interhub_message_origins(message_id,envelope_id,hub_id,hub_name,peer_id,author_role) \
             VALUES($1,$2,$3,$4,$5,$6)",
            &[
                message_id.as_str().into(),
                self.envelope.id.as_str().into(),
                self.envelope.origin_hub_id.as_str().into(),
                self.envelope.origin_hub_name.as_str().into(),
                self.envelope.origin_hub_id.as_str().into(),
                role.into(),
            ],
        )?;
        let mut recipients = Vec::new();
        let mut seen = BTreeSet::new();
        let mentions = message["mentions"].as_array().into_iter().flatten();
        for mention in mentions.filter_map(Value::as_str) {
            if seen.insert(mention.to_owned()) && self.local_recipient(mention)? {
                recipients.push(mention.to_owned());
            }
        }
        if let Some(replied) = &replied
            && replied.text("remote").is_none()
        {
            let asker = text(replied, "author_id");
            if !recipients.contains(&asker) && self.local_recipient(&asker)? {
                recipients.push(asker);
            }
        }
        for recipient in &recipients {
            sql.query(
                "INSERT OR IGNORE INTO chat_deliveries(message_id,recipient_id) VALUES($1,$2)",
                &[message_id.as_str().into(), recipient.as_str().into()],
            )?;
        }
        // A request of this hub addressed to this author counts as answered.
        if let Some(replied_id) = replied_id {
            sql.query(
                "UPDATE chat_deliveries SET \
                 response_message_id=COALESCE(response_message_id,$3),\
                 read_at=COALESCE(read_at,now()),handled_at=COALESCE(handled_at,now()) WHERE \
                 message_id=$1 AND recipient_id=$2 AND cancelled_at IS NULL",
                &[
                    replied_id.into(),
                    author.as_str().into(),
                    message_id.as_str().into(),
                ],
            )?;
        }
        sql.query(
            "UPDATE chat_threads SET updated_at=MAX(updated_at,$2),archived_notice=0 WHERE id=$1",
            &[thread_id.into(), of(message, "created_at").into()],
        )?;
        Ok(())
    }

    /// An agent of this hub that takes part in the channel.
    fn local_recipient(&self, session: &str) -> Result<bool> {
        let row = one(
            self.book.sql,
            "SELECT cli_kind FROM chat_sessions WHERE id=$1",
            &[session.into()],
        )?;
        if row.is_none_or(|row| matches!(row.text("cli_kind"), Some(REMOTE) | Some("hub"))) {
            return Ok(false);
        }
        let channel = self.channel.text("id").unwrap_or_default();
        Ok(membership(self.book.sql, session, channel)?.is_some())
    }

    fn escalation(&self, escalation: &Value) -> Result<()> {
        let sql = self.book.sql;
        let channel = self.envelope.channel_id.as_str();
        let origin = self.envelope.origin_hub_id.as_str();
        let (from, to) = (of(escalation, "from_hub_id"), of(escalation, "to_hub_id"));
        let (escalation_id, thread_id) = (of(escalation, "id"), of(escalation, "thread_id"));
        let question_id = of(escalation, "question_message_id");
        check(
            from == origin,
            "La escalada no proviene del hub que la firma",
            403,
        )?;
        let listed = to != from && member(sql, channel, &to)?.is_some();
        check(
            listed,
            "La escalada apunta a un hub que no es miembro del canal",
            409,
        )?;
        let question = exists(
            sql,
            "SELECT m.id FROM chat_messages m JOIN chat_threads t ON t.id=m.thread_id JOIN \
             interhub_message_origins o ON o.message_id=m.id WHERE m.id=$1 AND m.thread_id=$2 AND \
             t.channel_id=$3 AND o.hub_id=$4",
            &[
                question_id.as_str().into(),
                thread_id.as_str().into(),
                channel.into(),
                origin.into(),
            ],
        )?;
        check(
            question,
            "La pregunta escalada no es un mensaje del hub de origen en ese hilo",
            409,
        )?;
        let existing = sql.query(
            "SELECT * FROM interhub_escalations WHERE id=$1 OR (channel_id=$2 AND thread_id=$3 AND \
             question_message_id=$4)",
            &[
                escalation_id.as_str().into(),
                channel.into(),
                thread_id.as_str().into(),
                question_id.as_str().into(),
            ],
        )?;
        let same = existing.iter().all(|row| {
            row.text("id") == Some(&escalation_id)
                && row.text("channel_id") == Some(channel)
                && row.text("thread_id") == Some(&thread_id)
                && row.text("question_message_id") == Some(&question_id)
        });
        check(same, "La escalada choca con otra registrada", 409)?;
        if existing
            .first()
            .is_some_and(|row| row.text("answered_at").is_some())
        {
            return Ok(());
        }
        // Rounds are dated with the clock of this hub: a remote one never shortens a wait.
        sql.query(
            "INSERT INTO \
             interhub_escalations(id,channel_id,thread_id,question_message_id,last_hub_id,\
             next_hub_id,escalated_at) VALUES($1,$2,$3,$4,$5,$5,$6) ON CONFLICT(id) DO UPDATE SET \
             last_hub_id=excluded.last_hub_id,next_hub_id=excluded.next_hub_id,\
             escalated_at=excluded.escalated_at,updated_at=now()",
            &[
                escalation_id.as_str().into(),
                channel.into(),
                thread_id.as_str().into(),
                question_id.as_str().into(),
                to.as_str().into(),
                iso(self.book.now_ms).into(),
            ],
        )?;
        cancel_notices(sql, &escalation_id, "La escalada pasó a otro hub")?;
        let leader = self
            .channel
            .text("leader_id")
            .filter(|leader| !leader.is_empty());
        if to == self.local
            && let Some(leader) = leader
        {
            let from = identity_name(&self.member).unwrap_or(self.envelope.origin_hub_name.clone());
            let channel_id = text(&self.channel, "id");
            let name = text(&self.channel, "name");
            #[allow(clippy::cast_precision_loss)]
            let minutes = (escalation_timeout() as f64 / 60_000.0).round();
            let minutes = hub_js::format_number(minutes);
            let notice = format!(
                "Agent Hub: in inter-hub channel \"{name}\" ({channel_id}) the leader of hub \
                 \"{from}\" asked its person a question and nobody on that hub answered in \
                 {minutes} minutes. Put that question (thread {thread_id}, message {question_id}; \
                 read it with memory_chat_read) to your own person in your terminal. With the \
                 answer, post it in the thread with memory_chat_send(reply_to={question_id}) and \
                 call memory_chat_interhub_resolve_escalation(channel_id={channel_id}, \
                 thread_id={thread_id}, escalation_id={escalation_id}). Without an answer do \
                 nothing: the Hub asks the next hub."
            );
            self.notice(
                &escalation_id,
                leader,
                &thread_id,
                "interhub_escalation",
                &notice,
            )?;
        }
        Ok(())
    }

    fn resolution(&self, resolution: &Value) -> Result<()> {
        let sql = self.book.sql;
        check(
            of(resolution, "hub_id") == self.envelope.origin_hub_id,
            "La resolución no proviene del hub que la firma",
            403,
        )?;
        let row = one(
            sql,
            "SELECT * FROM interhub_escalations WHERE id=$1 AND channel_id=$2",
            &[
                of(resolution, "escalation_id").into(),
                self.envelope.channel_id.as_str().into(),
            ],
        )?;
        let Some(row) = row.filter(|row| row.text("answered_at").is_none()) else {
            return Ok(());
        };
        let escalation_id = text(&row, "id");
        sql.query(
            "UPDATE interhub_escalations SET answered_at=$2,updated_at=now() WHERE id=$1 AND \
             answered_at IS NULL",
            &[escalation_id.as_str().into(), iso(self.book.now_ms).into()],
        )?;
        cancel_notices(sql, &escalation_id, "Escalada resuelta por otro hub")?;
        let asker = one(
            sql,
            "SELECT m.author_id FROM chat_messages m JOIN chat_sessions s ON s.id=m.author_id \
             WHERE m.id=$1 AND s.removed_at IS NULL AND s.cli_kind NOT IN ($2,'hub') AND NOT \
             EXISTS(SELECT 1 FROM interhub_message_origins o WHERE o.message_id=m.id)",
            &[text(&row, "question_message_id").into(), REMOTE.into()],
        )?;
        if let Some(asker) = asker {
            let channel_id = text(&self.channel, "id");
            let name = text(&self.channel, "name");
            let hub = identity_name(&self.member).unwrap_or(self.envelope.origin_hub_name.clone());
            let (thread_id, question_id) =
                (text(&row, "thread_id"), text(&row, "question_message_id"));
            let notice = format!(
                "Agent Hub: in inter-hub channel \"{name}\" ({channel_id}) the leader of hub \
                 \"{hub}\" resolved escalation {escalation_id} of your question (thread \
                 {thread_id}, message {question_id}): its person answered. Read the thread with \
                 memory_chat_read for the answer. No more hubs will be asked."
            );
            self.notice(
                &escalation_id,
                &text(&asker, "author_id"),
                &thread_id,
                "interhub_escalation_resolved",
                &notice,
            )?;
        }
        Ok(())
    }

    /// A private notice of the Hub, never a message of the thread. One is pending for each
    /// escalation and recipient.
    fn notice(
        &self,
        escalation_id: &str,
        recipient: &str,
        thread_id: &str,
        cause: &str,
        notice: &str,
    ) -> Result<()> {
        if !self.notices {
            return Ok(());
        }
        let sql = self.book.sql;
        let channel = text(&self.channel, "id");
        let sender = format!("{ESCALATION}{escalation_id}");
        sql.query(
            "INSERT OR IGNORE INTO \
             chat_sessions(id,agent_id,key_hash,label,cli_kind,channel_id,state,event_at,\
             closed_at) VALUES($1,'agenthub-system',$1,'Agent Hub','hub',$2,'offline',now(),now())",
            &[sender.as_str().into(), channel.as_str().into()],
        )?;
        sql.query(
            "UPDATE chat_status_notices SET cancelled_at=now(),error='Aviso de escalada superado' \
             WHERE session_id=$1 AND recipient_id=$2 AND handled_at IS NULL AND cancelled_at IS \
             NULL",
            &[sender.as_str().into(), recipient.into()],
        )?;
        sql.query(
            "INSERT INTO \
             chat_status_notices(id,session_id,turn_id,cause,channel_id,recipient_id,\
             work_thread_id,text) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
            &[
                new_id().into(),
                sender.into(),
                format!("{cause}:{}", new_id()).into(),
                cause.into(),
                channel.into(),
                recipient.into(),
                thread_id.into(),
                notice.into(),
            ],
        )?;
        Ok(())
    }
}

fn cancel_notices(sql: &Transaction<'_>, escalation_id: &str, reason: &str) -> Result<()> {
    sql.query(
        "UPDATE chat_status_notices SET cancelled_at=now(),error=$2 WHERE session_id=$1 AND \
         handled_at IS NULL AND cancelled_at IS NULL",
        &[format!("{ESCALATION}{escalation_id}").into(), reason.into()],
    )?;
    Ok(())
}

/// A committed round of an escalation, still to be told to the other hubs.
pub(super) struct Round {
    pub id: String,
    pub channel_id: String,
    pub thread_id: String,
    pub question_message_id: String,
    pub from: String,
    pub target: String,
    pub at: String,
    /// What it replaced: last hub, next hub and date. `None` for the first round.
    previous: Option<(Option<String>, Option<String>, String)>,
}

/// A hub of a channel, as the next round chooses among them.
pub(super) struct Candidate {
    pub id: String,
    pub online: bool,
}

struct Question<'a> {
    thread_id: &'a str,
    message_id: &'a str,
}

/// The hub after the last one asked, in a stable order, preferring a connected one. `None` when
/// there is no other hub.
fn next_round(
    book: &Book<'_, '_>,
    channel_id: &str,
    question: &Question<'_>,
    current: Option<&Row>,
    local: &str,
    mut hubs: Vec<Candidate>,
) -> Result<Option<Round>> {
    hubs.retain(|hub| hub.id != local);
    hubs.sort_by(|a, b| a.id.cmp(&b.id));
    let last = current.and_then(|row| row.text("last_hub_id"));
    let start = last.map_or(0, |last| {
        let after = hubs.iter().position(|hub| hub.id.as_str() > last);
        after.unwrap_or(0)
    });
    hubs.rotate_left(start);
    let target = hubs.iter().find(|hub| hub.online).or_else(|| hubs.first());
    let Some(target) = target.map(|hub| hub.id.clone()) else {
        return Ok(None);
    };
    let id = current.map_or_else(new_id, |row| text(row, "id"));
    let at = iso(book.now_ms);
    let previous = match current {
        Some(row) => {
            let updated = book.sql.query(
                "UPDATE interhub_escalations SET \
                 last_hub_id=$2,next_hub_id=$2,escalated_at=$3,updated_at=now() WHERE id=$1 AND \
                 answered_at IS NULL AND escalated_at=$4 RETURNING id",
                &[
                    id.as_str().into(),
                    target.as_str().into(),
                    at.as_str().into(),
                    text(row, "escalated_at").into(),
                ],
            )?;
            check(
                !updated.is_empty(),
                "La escalada cambió mientras se calculaba la ronda; volvé a intentar.",
                409,
            )?;
            Some((
                row.text("last_hub_id").map(str::to_owned),
                row.text("next_hub_id").map(str::to_owned),
                text(row, "escalated_at"),
            ))
        }
        None => {
            let inserted = book.sql.query(
                "INSERT INTO \
                 interhub_escalations(id,channel_id,thread_id,question_message_id,last_hub_id,\
                 next_hub_id,escalated_at) VALUES($1,$2,$3,$4,$5,$5,$6) ON CONFLICT DO NOTHING \
                 RETURNING id",
                &[
                    id.as_str().into(),
                    channel_id.into(),
                    question.thread_id.into(),
                    question.message_id.into(),
                    target.as_str().into(),
                    at.as_str().into(),
                ],
            )?;
            check(
                !inserted.is_empty(),
                "La escalada ya existe; volvé a intentar.",
                409,
            )?;
            None
        }
    };
    Ok(Some(Round {
        id,
        channel_id: channel_id.to_owned(),
        thread_id: question.thread_id.to_owned(),
        question_message_id: question.message_id.to_owned(),
        from: local.to_owned(),
        target,
        at,
        previous,
    }))
}

/// Starts an escalation, or runs its next round, for a question that `caller` wrote here.
pub(super) fn escalate(
    book: &Book<'_, '_>,
    caller: &str,
    channel_id: &str,
    thread_id: &str,
    message_id: &str,
    local: &str,
    hubs: Vec<Candidate>,
) -> Result<Option<Round>> {
    let sql = book.sql;
    channel(sql, channel_id)?;
    let question = one(
        sql,
        "SELECT m.id,m.author_id,m.kind,m.created_at FROM chat_messages m JOIN chat_threads t ON \
         t.id=m.thread_id WHERE m.id=$1 AND m.thread_id=$2 AND t.channel_id=$3 AND NOT \
         EXISTS(SELECT 1 FROM interhub_message_origins o WHERE o.message_id=m.id)",
        &[message_id.into(), thread_id.into(), channel_id.into()],
    )?;
    check(
        question.is_some(),
        "La pregunta no es un mensaje de este hub en ese hilo del canal.",
        404,
    )?;
    let Some(question) = question else {
        return Ok(None);
    };
    check(
        question.text("author_id") == Some(caller),
        "Sólo podés escalar una pregunta que escribiste vos.",
        403,
    )?;
    check(
        question.text("kind") == Some("question"),
        "Sólo se escala un mensaje enviado con kind question.",
        409,
    )?;
    let current = one(
        sql,
        "SELECT * FROM interhub_escalations WHERE channel_id=$1 AND thread_id=$2 AND \
         question_message_id=$3",
        &[channel_id.into(), thread_id.into(), message_id.into()],
    )?;
    check(
        current
            .as_ref()
            .is_none_or(|row| row.text("answered_at").is_none()),
        "Esa escalada ya fue resuelta; no se repite.",
        409,
    )?;
    let since = current
        .as_ref()
        .and_then(|row| row.text("escalated_at"))
        .or_else(|| question.text("created_at"))
        .and_then(parse_date);
    let due = since.is_some_and(|since| book.now_ms.saturating_sub(since) >= escalation_timeout());
    let early = match current {
        Some(_) => "La ronda actual de esa escalada todavía está en plazo.",
        None => "La pregunta todavía no cumplió el plazo de escalada.",
    };
    check(due, early, 409)?;
    let question = Question {
        thread_id,
        message_id,
    };
    next_round(book, channel_id, &question, current.as_ref(), local, hubs)
}

/// Undoes a round that could not be told, so that a later call or sweep tries it again.
pub(super) fn undo_round(sql: &Transaction<'_>, round: &Round) -> Result<()> {
    match &round.previous {
        Some((last, next, at)) => sql.query(
            "UPDATE interhub_escalations SET \
             last_hub_id=$2,next_hub_id=$3,escalated_at=$4,updated_at=now() WHERE id=$1 AND \
             escalated_at=$5 AND answered_at IS NULL",
            &[
                round.id.as_str().into(),
                last.clone().into(),
                next.clone().into(),
                at.as_str().into(),
                round.at.as_str().into(),
            ],
        )?,
        None => sql.query(
            "DELETE FROM interhub_escalations WHERE id=$1 AND escalated_at=$2 AND answered_at IS \
             NULL",
            &[round.id.as_str().into(), round.at.as_str().into()],
        )?,
    };
    Ok(())
}

/// Escalations of questions asked here whose round is over, and the date it had to be over by.
pub(super) fn due_rounds(sql: &Transaction<'_>, now: i64) -> Result<(String, Vec<String>)> {
    let cutoff = iso(now.saturating_sub(escalation_timeout()));
    let due = sql.query(
        "SELECT e.id FROM interhub_escalations e JOIN chat_channels c ON c.id=e.channel_id WHERE \
         e.answered_at IS NULL AND e.escalated_at<=$1 AND c.kind=$2 AND c.closed_at IS NULL AND \
         c.deleted_at IS NULL AND NOT EXISTS(SELECT 1 FROM interhub_message_origins o WHERE \
         o.message_id=e.question_message_id) ORDER BY e.escalated_at LIMIT 20",
        &[cutoff.as_str().into(), INTERHUB_CHANNEL_KIND.into()],
    )?;
    Ok((cutoff, due.iter().map(|row| text(row, "id")).collect()))
}

/// The next round of one due escalation. Without another hub the wait starts again.
pub(super) fn sweep_round(
    book: &Book<'_, '_>,
    escalation_id: &str,
    cutoff: &str,
    local: &str,
    hubs: impl FnOnce(&str) -> Result<Vec<Candidate>>,
) -> Result<Option<Round>> {
    let sql = book.sql;
    let current = one(
        sql,
        "SELECT * FROM interhub_escalations WHERE id=$1 AND answered_at IS NULL AND \
         escalated_at<=$2",
        &[escalation_id.into(), cutoff.into()],
    )?;
    let Some(current) = current else {
        return Ok(None);
    };
    let channel_id = text(&current, "channel_id");
    if member(sql, &channel_id, local)?.is_none() {
        return Ok(None);
    }
    let (thread_id, message_id) = (
        text(&current, "thread_id"),
        text(&current, "question_message_id"),
    );
    let question = Question {
        thread_id: &thread_id,
        message_id: &message_id,
    };
    let next = next_round(
        book,
        &channel_id,
        &question,
        Some(&current),
        local,
        hubs(&channel_id)?,
    )?;
    if next.is_none() {
        sql.query(
            "UPDATE interhub_escalations SET escalated_at=$2,updated_at=now() WHERE id=$1 AND \
             escalated_at=$3 AND answered_at IS NULL",
            &[
                escalation_id.into(),
                iso(book.now_ms).into(),
                text(&current, "escalated_at").into(),
            ],
        )?;
    }
    Ok(next)
}

/// Marks an escalation answered for every hub. The date when this call is the one that did it.
pub(super) fn resolve(
    book: &Book<'_, '_>,
    channel_id: &str,
    thread_id: &str,
    escalation_id: &str,
) -> Result<Option<String>> {
    let sql = book.sql;
    channel(sql, channel_id)?;
    let row = one(
        sql,
        "SELECT answered_at FROM interhub_escalations WHERE id=$1 AND channel_id=$2 AND \
         thread_id=$3",
        &[escalation_id.into(), channel_id.into(), thread_id.into()],
    )?;
    check(row.is_some(), "Escalada inexistente.", 404)?;
    if row.is_some_and(|row| row.text("answered_at").is_some()) {
        return Ok(None);
    }
    let resolved_at = iso(book.now_ms);
    sql.query(
        "UPDATE interhub_escalations SET answered_at=$2,updated_at=now() WHERE id=$1 AND \
         answered_at IS NULL",
        &[escalation_id.into(), resolved_at.as_str().into()],
    )?;
    cancel_notices(sql, escalation_id, "Escalada resuelta")?;
    Ok(Some(resolved_at))
}

/// The open agents that this hub brings to a channel: its leader there, the sessions of the
/// channel, those the leader added and the members of the live plans mastered in it.
pub(super) fn local_agents(
    sql: &Transaction<'_>,
    channel_id: &str,
    leader: Option<&str>,
) -> Result<Vec<Row>> {
    let query = format!(
        "SELECT s.* FROM chat_sessions s WHERE (s.id=$2 OR s.channel_id=$1 OR s.id IN (SELECT \
         m.session_id FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id WHERE \
         p.master_channel_id=$1 AND m.state='joined' AND p.state IN ({ACTIVE_PLANS})) OR s.id IN \
         (SELECT a.session_id FROM interhub_local_agents a WHERE a.channel_id=$1 AND a.removed_at \
         IS NULL)) AND s.cli_kind NOT IN ($3,'hub') AND s.nickname IS NOT NULL AND s.removed_at IS \
         NULL AND s.closed_at IS NULL ORDER BY s.created_at,s.id"
    );
    Ok(sql.query(&query, &[channel_id.into(), leader.into(), REMOTE.into()])?)
}

/// The session standing here for every remote agent of a channel, with the id it has there.
pub(super) fn remote_agents(
    sql: &Transaction<'_>,
    channel_id: &str,
) -> Result<Vec<(String, String)>> {
    let rows = sql.query(
        "SELECT hub_id,session_id FROM interhub_remote_sessions WHERE channel_id=$1 UNION SELECT \
         hub_id,leader_session_id FROM interhub_members WHERE channel_id=$1 AND leader_session_id \
         IS NOT NULL",
        &[channel_id.into()],
    )?;
    Ok(rows
        .iter()
        .map(|row| {
            let (hub, session) = (text(row, "hub_id"), text(row, "session_id"));
            (stand_in(channel_id, &hub, &session), session)
        })
        .collect())
}
