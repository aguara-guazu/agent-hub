//! The signed log of each shared project, its messages,
//! receipts and claims.

use std::collections::{HashMap, HashSet};

use hub_contracts::Secret;
use hub_contracts::error::check;
use hub_js::{JsValue, KeyOrder, iso_string, parse_date};
use hub_net::{
    BoxValue, EventContext, Identity, NetError, digest, encrypt, open_shared_event, seal, sign,
    unseal, validate_payload,
};
use hub_store::sequences::{self, Log, Stored};
use hub_store::{Param, Row};

use crate::AgentContext;
use crate::data::{js, new_id, object, truthy};
use crate::error::{Error, Result};
use crate::presence::agent_label;
use crate::sharing::policy::{active, field, identity_of, member, text_of};
use crate::sharing::projects::{Book, Project, envelope_of, envelope_value, net};
use crate::sql::{exists, one, text};

const MAX_PAYLOAD_BYTES: usize = 36_000_000;
const CLAIM_MS: i64 = 300_000;
const NOTICE_REPEAT_MS: i64 = 30 * 60_000;
const NOTICE: &str = "Pending project messages. Read the hub-collaboration skill if unread; use \
     memory_read_messages when appropriate. Reading is not accepting.";

/// A row of `shared_events`.
#[derive(Clone, Debug)]
pub struct Entry {
    pub seq: i64,
    pub document: JsValue,
    pub payload: JsValue,
}

/// A publication that no other one supersedes.
#[derive(Clone, Debug)]
pub struct Head {
    pub id: String,
    pub payload: JsValue,
}

/// A message to the forum of a project.
#[derive(Clone, Copy, Debug)]
pub struct Message<'a> {
    pub text: &'a str,
    pub expires_at: &'a str,
    pub to_member: Option<&'a str>,
    pub to_agent: Option<&'a str>,
    pub reply_to: Option<&'a str>,
}

/// Which messages [`Book::messages`] returns.
#[derive(Clone, Copy, Debug)]
pub struct Page {
    pub offset: usize,
    pub limit: usize,
    pub unread_only: bool,
}

/// The properties of `value` named by `keys`, in that order: the form a strict schema stores.
fn ordered(value: &JsValue, keys: &[&str]) -> Vec<(hub_js::JsString, JsValue)> {
    keys.iter()
        .filter_map(|key| value.get(key).map(|found| ((*key).into(), found.clone())))
        .collect()
}

/// An event that passed `eventSchema`, as `parse` returns it.
fn parsed_event(event: &JsValue) -> JsValue {
    let mut entries = ordered(
        event,
        &[
            "origin_seq",
            "id",
            "project",
            "policy",
            "author",
            "created_at",
            "nonce",
            "body",
            "signature",
        ],
    );
    for (key, value) in &mut entries {
        if key.to_utf8().as_deref() == Some("body") {
            *value = JsValue::Object(ordered(value, &["nonce", "ciphertext", "tag"]));
        }
    }
    JsValue::Object(entries)
}

/// A failed decryption and an address that `new URL` refuses are not domain refusals in 1.0.x.
fn refusal(error: NetError) -> Error {
    if error.code == "box_invalid" || error.status >= 500 {
        return Error::Store(hub_store::Error::rejected(error.message));
    }
    net(error)
}

fn box_value(sealed: BoxValue) -> JsValue {
    object([
        ("nonce", js(sealed.nonce)),
        ("ciphertext", js(sealed.ciphertext)),
        ("tag", js(sealed.tag)),
    ])
}

/// The key of one epoch among those [`Book::keys`] returns.
fn epoch_key(keys: &JsValue, epoch: &str) -> Option<Secret> {
    let key = keys.get(epoch)?.as_str_units()?;
    Some(Secret::new(key.to_string_lossy()))
}

fn json(row: &Row, name: &str) -> Result<JsValue> {
    Ok(row.json(name)?.cloned().unwrap_or(JsValue::Null))
}

/// `value ?? null`.
fn nullable(value: Option<&str>) -> JsValue {
    value.map_or(JsValue::Null, js)
}

impl Book<'_, '_> {
    /// Signs, encrypts and stores a contribution of this hub, and returns its event.
    pub fn append(&self, project_id: &str, payload: &JsValue) -> Result<JsValue> {
        let receipt = text_of(payload, "kind") == "receipt";
        let membership = self.member(project_id, !receipt)?;
        let reader = text_of(&membership.member, "role") == "reader";
        check(!reader || receipt, "Reader no puede publicar", 403)?;
        let (project, who) = (membership.project, membership.who);
        let author = who.public().id.clone();
        let header = [
            ("project".into(), js(project_id)),
            ("policy".into(), js(project.policy_hash.as_str())),
            ("author".into(), js(author.as_str())),
            (
                "created_at".into(),
                js(iso_string(self.now_ms).unwrap_or_default()),
            ),
            ("nonce".into(), js(new_id())),
        ];
        let keys = self.keys(&project, &who)?;
        let size = hub_js::canonical(payload, KeyOrder::CodeUnits).len();
        let message = "El aporte supera 36 MB; dividí la fuente antes de publicarla";
        check(size <= MAX_PAYLOAD_BYTES, message, 422)?;
        let payload = validate_payload(payload).map_err(net)?;
        let Some(key) = epoch_key(&keys, &text_of(&project.policy, "epoch")) else {
            return Err(Error::Store(hub_store::Error::rejected(
                "Falta la clave del proyecto",
            )));
        };
        let header = header.to_vec();
        let purpose = format!("event:{}", digest(&JsValue::Object(header.clone())));
        let body = encrypt(&payload, &key, &purpose).map_err(net)?;
        let mut event = header;
        event.push(("body".into(), box_value(body)));
        let id = digest(&JsValue::Object(event.clone()));
        let proof = sign(&JsValue::Object(event.clone()), &who).map_err(net)?;
        event.push(("id".into(), js(id)));
        event.push(("signature".into(), js(proof)));
        let event = JsValue::Object(event);
        self.receive(&event, &author, None)?;
        Ok(event)
    }

    /// Checks an event against the policies of its project and stores it. `archive` is the
    /// `{policy_hash, policies, exported_at}` of a backup being imported. `false` when the event
    /// was already stored.
    pub fn receive(&self, raw: &JsValue, via: &str, archive: Option<&JsValue>) -> Result<bool> {
        let open = |context: &EventContext<'_>| open_shared_event(raw, 0, context, self.now_ms);
        // Without a policy only the checks that precede the look up of the project run.
        let preflight = open(&EventContext {
            policy: None,
            current: &JsValue::Null,
            current_hash: "",
            recovery_id: "",
            key: None,
            archive: None,
        })
        .err();
        let altered = preflight
            .as_ref()
            .is_some_and(|error| error.message == "Evento alterado");
        let refused = preflight.filter(|error| error.code != "shared_policy_missing");
        if let Some(error) = refused.clone().filter(|_| !altered) {
            return Err(net(error));
        }
        let id = text_of(raw, "id");
        let stored = "SELECT id FROM shared_events WHERE id=$1";
        if exists(self.sql, stored, &[id.as_str().into()])? {
            return Ok(false);
        }
        if let Some(error) = refused {
            return Err(net(error));
        }
        let project = self.get(&text_of(raw, "project"))?;
        let row = one(
            self.sql,
            "SELECT document FROM shared_policies WHERE hash=$1 AND project_id=$2",
            &[
                text_of(raw, "policy").into(),
                text_of(raw, "project").into(),
            ],
        )?;
        let policy = row.as_ref().map(|row| json(row, "document")).transpose()?;
        // A missing key is reported only after the checks of authority, as `keys` is read there.
        let keys = self.identity().and_then(|who| self.keys(&project, &who));
        let key = keys.as_ref().ok().zip(policy.as_ref());
        let key = key.and_then(|(keys, policy)| epoch_key(keys, &text_of(policy, "epoch")));
        let recovery = text_of(field(&project.genesis, "recovery"), "id");
        let opened = open(&EventContext {
            policy: policy.as_ref(),
            current: &project.policy,
            current_hash: &project.policy_hash,
            recovery_id: &recovery,
            key: key.as_ref(),
            archive,
        });
        let opened = match opened {
            Ok(opened) => opened,
            Err(error) if error.code == "shared_key_missing" => {
                return Err(keys.err().unwrap_or_else(|| net(error)));
            }
            Err(error) => return Err(refusal(error)),
        };
        let directory = self.vault.directory();
        sequences::prepare(self.sql, directory, Log::SharedEvents, 0)?;
        let inserted = self.sql.query(
            "INSERT INTO shared_events(id,project_id,document,payload,received_from) \
             VALUES($1,$2,$3,$4,$5) ON CONFLICT(id) DO NOTHING RETURNING seq",
            &[
                opened.id.as_str().into(),
                opened.project.into(),
                Param::Json(parsed_event(raw)),
                Param::Json(opened.payload),
                via.into(),
            ],
        )?;
        if !inserted.is_empty() {
            let event = Stored {
                log: Log::SharedEvents,
                signer: &opened.author,
                at: &opened.created_at,
                id: &opened.id,
                origin_seq: opened.origin_seq,
            };
            sequences::record(self.sql, directory, event)?;
        }
        Ok(true)
    }

    /// The log of a project from the sequence number `after`.
    pub fn events(&self, project_id: &str, after: i64, limit: usize) -> Result<Vec<Entry>> {
        let rows = self.sql.query(
            "SELECT seq,document,payload FROM shared_events WHERE project_id=$1 AND seq>$2 \
             ORDER BY seq LIMIT $3",
            &[
                project_id.into(),
                Param::Integer(after),
                Param::Integer(i64::try_from(limit).unwrap_or(i64::MAX)),
            ],
        )?;
        rows.iter()
            .map(|row| {
                Ok(Entry {
                    #[allow(clippy::cast_possible_truncation)]
                    seq: row.number("seq").unwrap_or_default() as i64,
                    document: json(row, "document")?,
                    payload: json(row, "payload")?,
                })
            })
            .collect()
    }

    /// The text of a private message is sealed twice: for its recipient and for this hub.
    fn sealed(
        &self,
        project: &Project,
        who: &Identity,
        message: Message<'_>,
        to_member: &str,
    ) -> Result<(JsValue, JsValue)> {
        let target = member(&project.policy, to_member);
        let text = "El destinatario no tiene acceso vigente";
        check(active(target, self.now_ms), text, 403)?;
        let target = target.map_or(&JsValue::Null, |target| field(target, "identity"));
        let content = object([
            ("text", js(message.text)),
            ("to_agent", nullable(message.to_agent)),
        ]);
        let purpose = format!("message:{}", project.id);
        let private = seal(&content, &identity_of(target), &purpose).map_err(net)?;
        let sender = seal(&content, who.public(), &purpose).map_err(net)?;
        Ok((envelope_value(&private), envelope_value(&sender)))
    }

    /// Publishes a message of this hub or of one of its agents.
    pub fn message(
        &self,
        project_id: &str,
        message: Message<'_>,
        agent: Option<&AgentContext>,
    ) -> Result<JsValue> {
        let membership = self.member(project_id, true)?;
        let (project, who) = (membership.project, membership.who);
        let to_member = message.to_member.filter(|to| !to.is_empty());
        let to_agent = message.to_agent.filter(|to| !to.is_empty());
        let addressed = to_agent.is_none() || to_member.is_some();
        let text = "Elegí al participante del agente destinatario";
        check(addressed, text, 422)?;
        let sealed = to_member
            .map(|to| self.sealed(&project, &who, message, to))
            .transpose()?;
        let private = sealed.is_some();
        let (private_body, sender_body) = sealed.unwrap_or((JsValue::Null, JsValue::Null));
        let shown = if private {
            "[Mensaje privado]"
        } else {
            message.text
        };
        let label = agent.map_or_else(|| who.public().name.clone(), agent_label);
        let payload = object([
            ("kind", js("message")),
            ("text", js(shown)),
            (
                "agent",
                nullable(agent.map(|agent| agent.agent_id.as_str())),
            ),
            ("agent_label", js(label)),
            ("to_member", nullable(message.to_member)),
            ("to_agent", nullable(message.to_agent)),
            ("expires_at", js(message.expires_at)),
            ("reply_to", nullable(message.reply_to)),
            ("private_body", private_body),
            ("sender_body", sender_body),
        ]);
        let event = self.append(project_id, &payload)?;
        Ok(object([
            ("id", field(&event, "id").clone()),
            ("expires_at", js(message.expires_at)),
        ]))
    }

    /// Live messages this hub, or one of its agents, may read.
    pub fn messages(
        &self,
        project_id: &str,
        agent: Option<&AgentContext>,
        page: Page,
    ) -> Result<JsValue> {
        self.member(project_id, false)?;
        let who = self.identity()?;
        let me = who.public().id.clone();
        let agent_id = agent.map(|agent| agent.agent_id.as_str());
        // Messages and receipts have no key: asking for none leaves the documents, of megabytes, unread.
        let rows = self.sql.query(
            "SELECT id,document,payload FROM shared_events
             WHERE project_id=$1 AND payload->>'key' IS NULL
             AND payload->>'kind'='message' AND payload->>'expires_at'>now()
             AND (payload->>'to_member' IS NULL OR payload->>'to_member'=$2 OR document->>'author'=$2)
             AND ($3 IS NULL OR payload->>'to_agent' IS NULL OR payload->>'to_agent'=$3 OR \
             (document->>'author'=$2 AND payload->>'agent'=$3))
             ORDER BY +seq DESC",
            &[project_id.into(), me.as_str().into(), agent_id.into()],
        )?;
        let receipts = self.sql.query(
            "SELECT payload FROM shared_events WHERE project_id=$1 AND payload->>'key' IS NULL
             AND payload->>'kind'='receipt'
             AND document->>'author'=$2 AND payload->>'agent' IS $3",
            &[project_id.into(), me.as_str().into(), agent_id.into()],
        )?;
        let mut states: HashMap<String, String> = HashMap::new();
        for receipt in &receipts {
            let payload = json(receipt, "payload")?;
            let state = states.entry(text_of(&payload, "message")).or_default();
            if state != "handled" {
                *state = text_of(&payload, "state");
            }
        }
        let mut visible = Vec::new();
        for row in &rows {
            let (id, document) = (text(row, "id"), json(row, "document")?);
            let payload = json(row, "payload")?;
            let own = text_of(&document, "author") == me
                && *field(&payload, "agent") == nullable(agent_id);
            if !page.unread_only || !states.contains_key(&id) && !own {
                visible.push((id, document, payload));
            }
        }
        let mut items = Vec::new();
        for (id, document, payload) in visible.iter().skip(page.offset).take(page.limit) {
            let mut content = Some(field(payload, "text").clone());
            if truthy(payload.get("to_member")) {
                let mine = text_of(document, "author") == me;
                let body = if mine { "sender_body" } else { "private_body" };
                let purpose = format!("message:{project_id}");
                let envelope = envelope_of(field(payload, body));
                let Ok(opened) = unseal(&envelope, &who, &purpose) else {
                    continue;
                };
                content = opened.get("text").cloned();
            }
            let state = states.get(id).map_or("unread", String::as_str);
            let copied = |name: &str| (name.into(), field(payload, name).clone());
            let mut item = vec![("id".into(), js(id.as_str()))];
            item.extend(content.map(|content| ("text".into(), content)));
            item.push(("author".into(), field(document, "author").clone()));
            let names = [
                "agent",
                "agent_label",
                "to_member",
                "to_agent",
                "reply_to",
                "expires_at",
            ];
            item.extend(names.map(copied));
            item.push(("created_at".into(), field(document, "created_at").clone()));
            item.push(("state".into(), js(state)));
            items.push(JsValue::Object(item));
        }
        let count = |number: usize| JsValue::Number(number as f64);
        Ok(object([
            ("items", JsValue::Array(items)),
            ("total", count(visible.len())),
            ("offset", count(page.offset)),
            ("limit", count(page.limit)),
        ]))
    }

    /// Records that a message was read or handled. `state` is `read` or `handled`.
    pub fn receipt(
        &self,
        project_id: &str,
        message_id: &str,
        state: &str,
        agent: Option<&AgentContext>,
    ) -> Result<JsValue> {
        let row = one(
            self.sql,
            "SELECT document,payload FROM shared_events WHERE id=$1 AND project_id=$2 AND \
             payload->>'kind'='message'",
            &[message_id.into(), project_id.into()],
        )?;
        let who = self.identity()?;
        let me = who.public().id.as_str();
        let available = match &row {
            Some(row) => {
                let (document, payload) = (json(row, "document")?, json(row, "payload")?);
                let mine = text_of(&document, "author") == me;
                let live = parse_date(&text_of(&payload, "expires_at"))
                    .is_some_and(|expires| expires > self.now_ms);
                let to_me = !truthy(payload.get("to_member"))
                    || text_of(&payload, "to_member") == me
                    || mine;
                let to_agent = agent.is_none_or(|agent| {
                    !truthy(payload.get("to_agent"))
                        || text_of(&payload, "to_agent") == agent.agent_id
                        || mine && *field(&payload, "agent") == js(agent.agent_id.as_str())
                });
                live && to_me && to_agent
            }
            None => false,
        };
        check(available, "Mensaje no disponible", 404)?;
        let agent_id = agent.map(|agent| agent.agent_id.as_str());
        let done = exists(
            self.sql,
            "SELECT id FROM shared_events WHERE project_id=$1 AND payload->>'key' IS NULL
             AND payload->>'kind'='receipt'
             AND payload->>'message'=$2 AND document->>'author'=$3 AND payload->>'agent' IS $4 \
             AND (payload->>'state'=$5 OR payload->>'state'='handled')",
            &[
                project_id.into(),
                message_id.into(),
                me.into(),
                agent_id.into(),
                state.into(),
            ],
        )?;
        if !done {
            let payload = object([
                ("kind", js("receipt")),
                ("message", js(message_id)),
                ("state", js(state)),
                ("agent", nullable(agent_id)),
            ]);
            self.append(project_id, &payload)?;
        }
        Ok(object([("id", js(message_id)), ("state", js(state))]))
    }

    /// The pending messages of an agent, unless the same ones were announced to it recently.
    pub fn notice(&self, project_id: &str, agent: &AgentContext) -> Result<Option<JsValue>> {
        let page = Page {
            offset: 0,
            limit: 100,
            unread_only: true,
        };
        let messages = self.messages(project_id, Some(agent), page)?;
        let total = field(&messages, "total").clone();
        if total == JsValue::Number(0.0) {
            return Ok(None);
        }
        let mut ids: Vec<String> = match field(&messages, "items") {
            JsValue::Array(items) => items.iter().map(|item| text_of(item, "id")).collect(),
            _ => Vec::new(),
        };
        ids.sort_unstable();
        let fingerprint = digest(&js(ids));
        let recipient = agent.agent_id.as_str();
        let old = one(
            self.sql,
            "SELECT * FROM shared_notices WHERE project_id=$1 AND recipient=$2",
            &[project_id.into(), recipient.into()],
        )?;
        let repeated = old.is_some_and(|old| {
            text(&old, "fingerprint") == fingerprint
                && parse_date(&text(&old, "shown_at"))
                    .is_some_and(|shown| self.now_ms - shown < NOTICE_REPEAT_MS)
        });
        if repeated {
            return Ok(None);
        }
        self.sql.query(
            "INSERT INTO shared_notices(project_id,recipient,fingerprint,shown_at) \
             VALUES($1,$2,$3,now())
             ON CONFLICT(project_id,recipient) DO UPDATE SET \
             fingerprint=excluded.fingerprint,shown_at=excluded.shown_at",
            &[project_id.into(), recipient.into(), fingerprint.into()],
        )?;
        Ok(Some(object([
            ("project_id", js(project_id)),
            ("pending", total),
            ("skill", js("hub-collaboration")),
            ("tool", js("memory_read_messages")),
            ("guidance", js(NOTICE)),
        ])))
    }

    /// Reserves `key` for five minutes, or tells who holds it.
    pub fn claim(
        &self,
        project_id: &str,
        key: &str,
        agent: Option<&AgentContext>,
    ) -> Result<JsValue> {
        self.member(project_id, true)?;
        let held = one(
            self.sql,
            "SELECT document FROM shared_events WHERE project_id=$1 AND payload->>'kind'='claim'
             AND payload->>'key'=$2 AND payload->>'expires_at'>now() \
             ORDER BY document->>'created_at',id",
            &[project_id.into(), key.into()],
        )?;
        let who = self.identity()?;
        let me = who.public().id.as_str();
        if let Some(held) = held {
            let owner = text_of(&json(&held, "document")?, "author");
            return Ok(object([
                ("claimed", JsValue::Bool(owner == me)),
                ("owner", js(owner)),
                ("coordinated", JsValue::Bool(true)),
            ]));
        }
        let expires_at = iso_string(self.now_ms.saturating_add(CLAIM_MS)).unwrap_or_default();
        let payload = object([
            ("kind", js("claim")),
            ("key", js(key)),
            ("expires_at", js(expires_at.as_str())),
            (
                "agent",
                nullable(agent.map(|agent| agent.agent_id.as_str())),
            ),
        ]);
        self.append(project_id, &payload)?;
        Ok(object([
            ("claimed", JsValue::Bool(true)),
            ("owner", js(me)),
            ("expires_at", js(expires_at)),
            ("coordinated", JsValue::Bool(false)),
        ]))
    }

    /// Latest publications of `key`, by id.
    pub fn publication_heads(&self, project_id: &str, key: &str) -> Result<Vec<Head>> {
        let rows = self.sql.query(
            "SELECT id,payload FROM shared_events WHERE project_id=$1 AND \
             payload->>'kind'='publication' AND payload->>'key'=$2 ORDER BY id",
            &[project_id.into(), key.into()],
        )?;
        let mut heads = Vec::new();
        for row in &rows {
            heads.push(Head {
                id: text(row, "id"),
                payload: json(row, "payload")?,
            });
        }
        let superseded = superseded(heads.iter().map(|head| field(&head.payload, "previous")));
        heads.retain(|head| !superseded.contains(&head.id));
        Ok(heads)
    }

    /// The ids of `publication_heads`, without reading what was published: every source asks for
    /// them on each pass.
    pub fn publication_head_ids(&self, project_id: &str, key: &str) -> Result<Vec<String>> {
        let rows = self.sql.query(
            "SELECT id,payload->'previous' AS \"previous:json\" FROM shared_events WHERE project_id=$1 AND \
             payload->>'kind'='publication' AND payload->>'key'=$2 ORDER BY id",
            &[project_id.into(), key.into()],
        )?;
        let mut previous = Vec::new();
        for row in &rows {
            previous.push(json(row, "previous")?);
        }
        let superseded = superseded(previous.iter());
        let ids = rows.iter().map(|row| text(row, "id"));
        Ok(ids.filter(|id| !superseded.contains(id)).collect())
    }
}

/// The ids in the lists `previous`.
fn superseded<'a>(previous: impl Iterator<Item = &'a JsValue>) -> HashSet<String> {
    let lists = previous.filter_map(|previous| match previous {
        JsValue::Array(previous) => Some(previous),
        _ => None,
    });
    let ids = lists.flatten().filter_map(JsValue::as_str_units);
    ids.map(|id| id.to_string_lossy()).collect()
}
