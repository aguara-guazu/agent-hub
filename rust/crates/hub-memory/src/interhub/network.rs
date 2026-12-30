//! `interhub/network.ts`: codes, membership, the signed log of each channel and the project its
//! creator grants. Every function runs inside one transaction.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::schema::{Schema, number, object, one_of, string};
use hub_js::{JsString, JsValue, KeyOrder, canonical, parse_date};
use hub_net::{MAX_ENVELOPE_BYTES, digest, random_key, sign};
use hub_store::sequences::{self, Log, Stored};
use hub_store::{Param, Row, Secret};
use icu_normalizer::ComposingNormalizerBorrowed;
use serde_json::Value;

use super::chat::PAYLOAD;
use super::projects;
use crate::agents::access::iso;
use crate::agents::between_hubs::{REMOTE, stand_in};
use crate::data::{js, new_id, object as value, string as string_of};
use crate::error::{Error, Result};
use crate::sharing::policy::{active, identity_of, identity_value, member, role, text_of};
use crate::sharing::projects::{Book, net};
use crate::sql::{exists, flag, one, text};

/// Highest join protocol: 2 understands the project of the join answer and the offer frames.
pub(super) const PROJECT_PROTOCOL: i64 = 2;
const OFFER_BACKOFF_MAX_MS: i64 = 3_600_000;
const HEX_64: &str = "^[a-f0-9]{64}$";

/// The part a join code gives in the shared project of its channel.
pub const ROLES: &[&str] = &["reader", "maintainer", "owner"];

fn rank(role: &str) -> usize {
    ROLES.iter().position(|known| *known == role).unwrap_or(0)
}

static MEMBERSHIP: LazyLock<Schema> = LazyLock::new(|| {
    let identity = object(vec![
        ("id", string().regex(HEX_64)),
        ("signing", string().max(200)),
        ("encryption", string().max(200)),
        ("name", string().min(1).max(120)),
    ])
    .strict();
    object(vec![
        ("action", one_of(&["joined", "removed"])),
        ("hub_id", string().regex(HEX_64)),
        ("leader_id", string().max(200)),
        ("leader_label", string().max(200)),
        ("peer_public_key", string().max(200)),
        ("peer_identity", identity),
    ])
    .strict()
});
static CODE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("action", one_of(&["revoked", "regenerated"])),
        ("generation", number().int().min(0)),
    ])
    .strict()
});
static PROJECT: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("project_id", string().uuid())]).strict());

fn nfkc(value: &str) -> String {
    ComposingNormalizerBorrowed::new_nfkc()
        .normalize(value)
        .into_owned()
}

fn controls(value: &str, replacement: &str) -> String {
    static HIDDEN: LazyLock<Option<regress::Regex>> =
        LazyLock::new(|| regress::Regex::with_flags(r"[\p{Cc}\p{Cf}]", "u").ok());
    let mut buffer = [0_u8; 4];
    value
        .chars()
        .map(|character| {
            let found = HIDDEN
                .as_ref()
                .is_some_and(|hidden| hidden.find(character.encode_utf8(&mut buffer)).is_some());
            match found {
                true => replacement.to_owned(),
                false => character.to_string(),
            }
        })
        .collect()
}

fn sliced(value: &str, units: usize) -> String {
    let units: Vec<u16> = value.encode_utf16().take(units).collect();
    String::from_utf16_lossy(&units)
}

/// Text kept or shown to a person: no control characters, at most 300.
pub(super) fn clean(value: &str) -> String {
    sliced(controls(&nfkc(value), " ").trim(), 300)
}

/// The name of a leader as it is kept.
fn label(value: &str) -> String {
    let label = sliced(controls(&nfkc(value), "").trim(), 200);
    match label.is_empty() {
        true => "Líder".to_owned(),
        false => label,
    }
}

fn secret_key(channel: &str) -> String {
    format!("interhub-channel-code-{channel}")
}

fn code_hash(channel: &str, code: &str) -> String {
    digest(&value([("channel_id", js(channel)), ("code", js(code))]))
}

/// The identity stored for a member.
pub(super) fn stored_identity(row: &Row) -> InterhubPeerIdentity {
    let identity = match row.json("peer_identity") {
        Ok(Some(JsValue::Object(entries))) => JsValue::Object(entries.clone()),
        _ => row
            .text("peer_identity")
            .and_then(|text| hub_js::parse(text).ok())
            .unwrap_or(JsValue::Null),
    };
    identity_of(&identity)
}

fn date_of(row: &Row, name: &str) -> String {
    let stored = text(row, name);
    parse_date(&stored).map_or(stored, iso)
}

fn nullable(row: &Row, name: &str) -> JsValue {
    row.text(name).map_or(JsValue::Null, js)
}

/// The code of a channel this hub created and can still be joined with.
pub(super) struct ActiveCode {
    pub channel_id: String,
    pub code: hub_contracts::Secret,
}

pub(super) struct Admitted {
    pub channel_id: String,
    pub code: hub_contracts::Secret,
    pub roster: JsValue,
    pub added: bool,
}

/// The kinds of a verified event, with what its payload holds.
pub(super) enum Event {
    Chat { origin_name: String, payload: Value },
    Membership(Value),
    Code(Value),
    Project(Value),
}

/// The fields of an envelope that was already authenticated.
pub(super) struct Signed<'a> {
    pub id: &'a str,
    pub channel_id: &'a str,
    pub origin_hub_id: &'a str,
    pub kind: &'a str,
    pub occurred_at: &'a str,
}

pub(super) struct Joined {
    pub channel_id: String,
    pub hub_id: String,
    pub project_id: Option<String>,
    pub leader_changed: bool,
}

/// The kind of log entry of a chat payload.
pub(super) fn chat_kind(payload_type: &str) -> &'static str {
    match payload_type {
        "thread" => "thread",
        "message" => "message",
        "presence" => "presence",
        _ => "escalation",
    }
}

pub(super) fn is_member(book: &Book<'_, '_>, channel: &str, hub: &str) -> Result<bool> {
    exists(
        book.sql,
        "SELECT 1 FROM interhub_members m JOIN chat_channels c ON c.id=m.channel_id WHERE \
         m.channel_id=$1 AND m.hub_id=$2 AND m.removed_at IS NULL AND c.kind='inter-hub' AND \
         c.deleted_at IS NULL",
        &[channel.into(), hub.into()],
    )
}

/// Channels where this hub is an active member and the local copy is usable.
pub(super) fn member_channels(book: &Book<'_, '_>, local: &str) -> Result<Vec<String>> {
    let rows = book.sql.query(
        "SELECT i.channel_id,i.creator_hub_id FROM interhub_channels i JOIN chat_channels c ON \
         c.id=i.channel_id JOIN interhub_members m ON m.channel_id=i.channel_id AND m.hub_id=$1 \
         AND m.removed_at IS NULL WHERE c.kind='inter-hub' AND c.deleted_at IS NULL",
        &[local.into()],
    )?;
    Ok(rows.iter().map(|row| text(row, "channel_id")).collect())
}

pub(super) fn active_members(book: &Book<'_, '_>, channel: &str) -> Result<Vec<String>> {
    let rows = book.sql.query(
        "SELECT hub_id FROM interhub_members WHERE channel_id=$1 AND removed_at IS NULL",
        &[channel.into()],
    )?;
    Ok(rows.iter().map(|row| text(row, "hub_id")).collect())
}

/// The hubs of a channel with whether each one was heard of in the last half minute.
pub(super) fn list_hubs(
    book: &Book<'_, '_>,
    channel: &str,
    local: &str,
) -> Result<Vec<(String, String, bool, bool)>> {
    let since = iso(book.now_ms.saturating_sub(30_000));
    let rows = book.sql.query(
        "SELECT hub_id AS id,leader_label AS name,hub_id=$2 AS is_local,CASE WHEN hub_id=$2 OR \
         last_seen_at>$3 THEN 'online' ELSE 'offline' END AS connection FROM interhub_members \
         WHERE channel_id=$1 AND removed_at IS NULL ORDER BY hub_id=$2 DESC,joined_at",
        &[channel.into(), local.into(), since.into()],
    )?;
    Ok(rows
        .iter()
        .map(|row| {
            let online = row.text("connection") == Some("online");
            (
                text(row, "id"),
                text(row, "name"),
                flag(row, "is_local"),
                online,
            )
        })
        .collect())
}

pub(super) fn touch(book: &Book<'_, '_>, hub: &str) -> Result<()> {
    book.sql.query(
        "UPDATE interhub_members SET last_seen_at=now() WHERE hub_id=$1 AND removed_at IS NULL",
        &[hub.into()],
    )?;
    Ok(())
}

pub(super) fn last_sequence(book: &Book<'_, '_>, channel: &str) -> Result<u64> {
    let row = one(
        book.sql,
        "SELECT COALESCE(max(seq),0) AS seq FROM interhub_events WHERE channel_id=$1",
        &[channel.into()],
    )?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(row
        .and_then(|row| row.number("seq"))
        .map_or(0, |seq| seq as u64))
}

/// Signs and appends a local event to the log every member pulls from. The caller has already
/// applied it here.
pub(super) fn append(
    book: &Book<'_, '_>,
    channel: &str,
    kind: &str,
    payload: JsValue,
    agent: Option<&str>,
) -> Result<JsValue> {
    let identity = book.identity()?;
    let (id, occurred_at) = (new_id(), iso(book.now_ms));
    let hub = identity.public().id.clone();
    let mut envelope = vec![
        ("version".into(), JsValue::Number(1.0)),
        ("channel_id".into(), js(channel)),
        ("origin_agent_id".into(), agent.map_or(JsValue::Null, js)),
        ("kind".into(), js(kind)),
        ("occurred_at".into(), js(occurred_at.as_str())),
        ("payload".into(), payload),
        ("id".into(), js(id.as_str())),
        ("origin_hub_id".into(), js(hub.as_str())),
        (
            "origin_peer_public_key".into(),
            js(identity.public().signing.as_str()),
        ),
    ];
    let proof = sign(&JsValue::Object(envelope.clone()), &identity).map_err(net)?;
    envelope.push(("signature".into(), js(proof)));
    let envelope = JsValue::Object(envelope);
    check(
        canonical(&envelope, KeyOrder::CodeUnits).len() <= MAX_ENVELOPE_BYTES,
        "Evento inter-hub demasiado grande",
        413,
    )?;
    let stored = Stored {
        log: Log::InterhubEvents,
        signer: &hub,
        at: &occurred_at,
        id: &id,
        origin_seq: None,
    };
    insert(book, &stored, channel, &envelope, "local", true)?;
    Ok(envelope)
}

/// Writes one event of the log and its sequence floor. `None` when it was already stored.
pub(super) fn insert(
    book: &Book<'_, '_>,
    event: &Stored<'_>,
    channel: &str,
    envelope: &JsValue,
    via: &str,
    applied: bool,
) -> Result<Option<u64>> {
    let directory = book.vault.directory();
    sequences::prepare(book.sql, directory, Log::InterhubEvents, 0)?;
    let applied_at = applied.then(|| iso(book.now_ms));
    let rows = book.sql.query(
        "INSERT INTO interhub_events(id,channel_id,origin_hub_id,envelope,received_from,\
         applied_at) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(id) DO NOTHING RETURNING seq",
        &[
            event.id.into(),
            channel.into(),
            event.signer.into(),
            Param::Json(envelope.clone()),
            via.into(),
            applied_at.into(),
        ],
    )?;
    let Some(seq) = rows.first().and_then(|row| row.number("seq")) else {
        return Ok(None);
    };
    sequences::record(book.sql, directory, *event)?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(Some(seq as u64))
}

/// Creates a channel this hub is the creator of. The code is stored once the channel is.
pub(super) fn create_channel(
    book: &Book<'_, '_>,
    caller: &str,
    name: &str,
    project: Option<&str>,
    part: &str,
) -> Result<(String, hub_contracts::Secret)> {
    let (channel, code) = (new_id(), random_key().map_err(net)?);
    let identity = book.identity()?;
    let local = identity.public().id.as_str();
    let sql = book.sql;
    sql.query(
        "INSERT INTO \
         chat_channels(id,project_id,scope_key,path,name,kind,leader_id,activated_at) \
         VALUES($1,$2,$3,'',$4,'inter-hub',$5,now())",
        &[
            channel.as_str().into(),
            project.map(str::to_owned).into(),
            format!("interhub:{channel}").into(),
            name.into(),
            caller.into(),
        ],
    )?;
    sql.query(
        "INSERT INTO \
         interhub_channels(channel_id,creator_hub_id,creator_session_id,code_hash,\
         code_generation,code_role) VALUES($1,$2,$3,$4,1,$5)",
        &[
            channel.as_str().into(),
            local.into(),
            caller.into(),
            code_hash(&channel, code.expose()).into(),
            part.into(),
        ],
    )?;
    sql.query(
        "INSERT INTO \
         interhub_members(channel_id,hub_id,peer_identity,leader_session_id,leader_label) SELECT \
         $1,$2,$3,$4,COALESCE(nickname,label) FROM chat_sessions WHERE id=$4",
        &[
            channel.as_str().into(),
            local.into(),
            Param::Json(identity_value(identity.public())),
            caller.into(),
        ],
    )?;
    Ok((channel, code))
}

pub(super) fn save_code(book: &Book<'_, '_>, channel: &str, code: &str) -> Result<()> {
    let stored = Secret::new(value([("code", js(code))]));
    Ok(book.vault.save(&secret_key(channel), &stored)?)
}

/// Channels created here whose code is active and whose copy in the vault still matches.
pub(super) fn active_codes(book: &Book<'_, '_>, local: &str) -> Result<Vec<ActiveCode>> {
    let rows = book.sql.query(
        "SELECT i.channel_id,i.code_hash FROM interhub_channels i JOIN chat_channels c ON \
         c.id=i.channel_id WHERE i.creator_hub_id=$1 AND i.code_revoked_at IS NULL AND \
         c.kind='inter-hub' AND c.closed_at IS NULL AND c.deleted_at IS NULL",
        &[local.into()],
    )?;
    let mut codes = Vec::new();
    for row in &rows {
        let channel = text(row, "channel_id");
        let stored = book.vault.read(&secret_key(&channel))?;
        let code = stored.and_then(|stored| string_of(stored.expose().get("code")));
        if let Some(code) = code.filter(|code| !code.is_empty())
            && row.text("code_hash") == Some(code_hash(&channel, &code).as_str())
        {
            codes.push(ActiveCode {
                channel_id: channel,
                code: hub_contracts::Secret::new(code),
            });
        }
    }
    Ok(codes)
}

fn generation(book: &Book<'_, '_>, channel: &str) -> Result<f64> {
    let row = one(
        book.sql,
        "SELECT code_generation FROM interhub_channels WHERE channel_id=$1",
        &[channel.into()],
    )?;
    Ok(row
        .and_then(|row| row.number("code_generation"))
        .unwrap_or_default())
}

pub(super) struct Rotated {
    /// `None` after a revocation.
    pub code: Option<hub_contracts::Secret>,
    pub generation: f64,
}

/// Regenerates the code with the role `part`, or revokes it when there is none.
pub(super) fn rotate_code(
    book: &Book<'_, '_>,
    caller: &str,
    channel: &str,
    part: Option<&str>,
) -> Result<Rotated> {
    let row = one(
        book.sql,
        "SELECT i.creator_hub_id FROM interhub_channels i JOIN chat_channels c ON \
         c.id=i.channel_id JOIN chat_sessions s ON s.id=$2 WHERE i.channel_id=$1 AND \
         c.kind='inter-hub' AND c.leader_id=s.id AND s.closed_at IS NULL AND s.removed_at IS NULL",
        &[channel.into(), caller.into()],
    )?;
    let local = book.identity()?.public().id.clone();
    check(
        row.is_some_and(|row| row.text("creator_hub_id") == Some(local.as_str())),
        "Sólo el líder vigente del hub creador puede gestionar el código",
        403,
    )?;
    let Some(part) = part else {
        book.sql.query(
            "UPDATE interhub_channels SET code_revoked_at=now(),updated_at=now() WHERE \
             channel_id=$1",
            &[channel.into()],
        )?;
        book.vault.delete(&secret_key(channel))?;
        return Ok(Rotated {
            code: None,
            generation: generation(book, channel)?,
        });
    };
    let code = random_key().map_err(net)?;
    // The vault goes first: a cut in between leaves a code that does not match the hash.
    save_code(book, channel, code.expose())?;
    book.sql.query(
        "UPDATE interhub_channels SET \
         code_hash=$2,code_generation=code_generation+1,code_role=$3,code_revoked_at=NULL,\
         updated_at=now() WHERE channel_id=$1",
        &[
            channel.into(),
            code_hash(channel, code.expose()).into(),
            part.into(),
        ],
    )?;
    Ok(Rotated {
        code: Some(code),
        generation: generation(book, channel)?,
    })
}

/// The state of a channel, signed. Only its creator issues it.
pub(super) fn signed_roster(book: &Book<'_, '_>, channel: &str) -> Result<JsValue> {
    let identity = book.identity()?;
    let local = identity.public().id.clone();
    let row = one(
        book.sql,
        "SELECT c.id,c.name,c.description,i.creator_hub_id,i.created_at FROM chat_channels c JOIN \
         interhub_channels i ON i.channel_id=c.id WHERE c.id=$1",
        &[channel.into()],
    )?;
    let own = row
        .as_ref()
        .is_some_and(|row| row.text("creator_hub_id") == Some(local.as_str()));
    check(own, "Sólo el hub creador emite el estado del canal", 403)?;
    let Some(row) = row else {
        return Err(ContractError::internal().into());
    };
    let members = book.sql.query(
        "SELECT hub_id,peer_identity,leader_session_id,leader_label,joined_at FROM \
         interhub_members WHERE channel_id=$1 AND removed_at IS NULL ORDER BY joined_at,hub_id",
        &[channel.into()],
    )?;
    let members = members
        .iter()
        .map(|member| {
            value([
                ("hub_id", js(text(member, "hub_id"))),
                ("peer_identity", identity_value(&stored_identity(member))),
                ("leader_session_id", nullable(member, "leader_session_id")),
                ("leader_label", js(text(member, "leader_label"))),
                ("joined_at", js(date_of(member, "joined_at"))),
            ])
        })
        .collect();
    let mut roster = vec![
        ("version".into(), JsValue::Number(1.0)),
        (
            "channel".into(),
            value([
                ("id", js(text(&row, "id"))),
                ("name", js(text(&row, "name"))),
                ("description", nullable(&row, "description")),
                ("creator_hub_id", js(local)),
                ("created_at", js(date_of(&row, "created_at"))),
            ]),
        ),
        ("members".into(), JsValue::Array(members)),
        ("issued_at".into(), js(iso(book.now_ms))),
    ];
    let proof = sign(&JsValue::Object(roster.clone()), &identity).map_err(net)?;
    roster.push(("signature".into(), js(proof)));
    Ok(JsValue::Object(roster))
}

/// Creator side of a join. `proves` checks the proof of the joiner against one code. `None` for
/// any failure, so that a wrong, revoked or unknown code looks the same.
pub(super) fn admit(
    book: &Book<'_, '_>,
    joiner: &InterhubPeerIdentity,
    leader: (&str, &str),
    protocol: i64,
    proves: impl Fn(&hub_contracts::Secret) -> bool,
) -> Result<Option<Admitted>> {
    let local = book.identity()?.public().id.clone();
    if joiner.id == local {
        return Ok(None);
    }
    let codes = active_codes(book, &local)?;
    let Some(found) = codes.into_iter().find(|candidate| proves(&candidate.code)) else {
        return Ok(None);
    };
    let sql = book.sql;
    let channel = found.channel_id.as_str();
    // Read in the transaction that admits: a revocation committed meanwhile wins.
    let current = one(
        sql,
        "SELECT code_hash,code_revoked_at,code_role,code_generation FROM interhub_channels WHERE \
         channel_id=$1",
        &[channel.into()],
    )?;
    let Some(current) = current.filter(|current| {
        current.text("code_revoked_at").is_none()
            && current.text("code_hash") == Some(code_hash(channel, found.code.expose()).as_str())
    }) else {
        return Ok(None);
    };
    let existing = one(
        sql,
        "SELECT leader_session_id,leader_label,removed_at FROM interhub_members WHERE \
         channel_id=$1 AND hub_id=$2",
        &[channel.into(), joiner.id.as_str().into()],
    )?;
    // An active member keeps its leader and only raises its protocol through that same leader.
    let kept = existing.filter(|existing| existing.text("removed_at").is_none());
    if kept
        .as_ref()
        .is_some_and(|kept| kept.text("leader_session_id") != Some(leader.0))
    {
        return Ok(None);
    }
    let identity = Param::Json(identity_value(joiner));
    let (leader_id, leader_label) = match &kept {
        Some(kept) => (text(kept, "leader_session_id"), text(kept, "leader_label")),
        None => (leader.0.to_owned(), label(leader.1)),
    };
    if kept.is_none() {
        sql.query(
            "INSERT INTO \
             interhub_members(channel_id,hub_id,peer_identity,leader_session_id,leader_label,\
             join_code_role,join_code_generation,join_protocol_version) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(channel_id,hub_id) DO UPDATE SET \
             peer_identity=excluded.peer_identity,leader_session_id=excluded.leader_session_id,\
             leader_label=excluded.leader_label,removed_at=NULL,joined_at=now(),\
             last_seen_at=now(),join_code_role=excluded.join_code_role,\
             join_code_generation=excluded.join_code_generation,\
             join_protocol_version=excluded.join_protocol_version,project_offer_request=NULL,\
             project_offer_project=NULL,project_offer_policy=NULL,project_offer_status=NULL,\
             project_offer_attempts=0,project_offer_at=NULL,project_offer_next_at=NULL,\
             project_offer_message=NULL",
            &[
                channel.into(),
                joiner.id.as_str().into(),
                identity,
                leader_id.as_str().into(),
                leader_label.as_str().into(),
                text(&current, "code_role").into(),
                Param::Number(current.number("code_generation").unwrap_or_default()),
                Param::Integer(protocol),
            ],
        )?;
        let joined = value([
            ("action", js("joined")),
            ("hub_id", js(joiner.id.as_str())),
            ("leader_id", js(leader_id)),
            ("leader_label", js(leader_label)),
            ("peer_public_key", js(joiner.signing.as_str())),
            ("peer_identity", identity_value(joiner)),
        ]);
        append(book, channel, "membership", joined, None)?;
    } else {
        sql.query(
            "UPDATE interhub_members SET peer_identity=$3,last_seen_at=now(),\
             join_protocol_version=MAX(join_protocol_version,$4) WHERE channel_id=$1 AND hub_id=$2",
            &[
                channel.into(),
                joiner.id.as_str().into(),
                identity,
                Param::Integer(protocol),
            ],
        )?;
    }
    let roster = signed_roster(book, channel)?;
    Ok(Some(Admitted {
        added: kept.is_none(),
        channel_id: found.channel_id,
        code: found.code,
        roster,
    }))
}

fn own_membership(book: &Book<'_, '_>, channel: &str, local: &str) -> Result<Option<Row>> {
    one(
        book.sql,
        "SELECT m.leader_session_id,i.creator_hub_id FROM interhub_members m JOIN \
         interhub_channels i ON i.channel_id=m.channel_id WHERE m.channel_id=$1 AND m.hub_id=$2 \
         AND m.removed_at IS NULL",
        &[channel.into(), local.into()],
    )
}

/// Joiner side: makes the local copy of the channel of a roster signed by its creator, with
/// `caller` as the leader of this hub.
pub(super) fn complete_join(
    book: &Book<'_, '_>,
    caller: (&str, &str),
    creator: &InterhubPeerIdentity,
    roster: &JsValue,
    project: Option<&str>,
    reentry: bool,
) -> Result<Joined> {
    let identity = book.identity()?;
    let local = identity.public().id.clone();
    let sql = book.sql;
    let channel = roster.get("channel").unwrap_or(&JsValue::Null);
    let channel_id = text_of(channel, "id");
    let Some(JsValue::Array(members)) = roster.get("members") else {
        return Err(ContractError::new(403, "Respuesta del hub creador inválida").into());
    };
    let listed = |hub: &str| members.iter().find(|entry| text_of(entry, "hub_id") == hub);
    let Some(creator_entry) = listed(&creator.id) else {
        return Err(ContractError::new(403, "Respuesta del hub creador inválida").into());
    };
    let leader_of = |entry: &JsValue| string_of(entry.get("leader_session_id"));
    let existing = one(
        sql,
        "SELECT kind,deleted_at FROM chat_channels WHERE id=$1",
        &[channel_id.as_str().into()],
    )?;
    let already = "Tu hub ya es parte de este canal entre hubs";
    if let Some(existing) = &existing {
        check(
            existing.text("kind") == Some("inter-hub"),
            "El identificador del canal ya existe en este hub",
            409,
        )?;
        if let Some(own) = own_membership(book, &channel_id, &local)? {
            // Entering again is idempotent for the same leader and creator, a deleted copy included.
            check(reentry, already, 409)?;
            let listed = listed(&local).and_then(leader_of);
            check(
                own.text("leader_session_id") == Some(caller.0)
                    && listed.as_deref() == Some(caller.0)
                    && own.text("creator_hub_id") == Some(creator.id.as_str()),
                already,
                409,
            )?;
        }
    }
    // The stand-in the chat derives for this author, so the leader of the creator has one here.
    let remote = leader_of(creator_entry).unwrap_or_else(|| "creator".to_owned());
    let placeholder = stand_in(&channel_id, &creator.id, &remote);
    let owner = one(
        sql,
        "SELECT creator_hub_id FROM interhub_channels WHERE channel_id=$1",
        &[channel_id.as_str().into()],
    )?;
    check(
        owner.is_none_or(|owner| owner.text("creator_hub_id") == Some(creator.id.as_str())),
        "Este canal ya pertenece a otro creador",
        409,
    )?;
    if existing.is_none() {
        let description = string_of(channel.get("description")).map(|text| clean(&text));
        sql.query(
            "INSERT INTO \
             chat_channels(id,project_id,scope_key,path,name,kind,leader_id,activated_at,\
             description) VALUES($1,$6,$2,'',$3,'inter-hub',$4,now(),$5)",
            &[
                channel_id.as_str().into(),
                format!("interhub:{channel_id}").into(),
                clean(&text_of(channel, "name")).into(),
                caller.0.into(),
                description.into(),
                None::<String>.into(),
            ],
        )?;
    } else {
        sql.query(
            "UPDATE chat_channels SET leader_id=$2,deleted_at=NULL,closed_at=NULL,updated_at=now() \
             WHERE id=$1",
            &[channel_id.as_str().into(), caller.0.into()],
        )?;
    }
    // The leader of the creator is a closed remote session: the channel refers to a local one.
    sql.query(
        "INSERT OR IGNORE INTO \
         chat_sessions(id,agent_id,key_hash,label,cli_kind,channel_id,state,event_at,closed_at) \
         VALUES($1,$1,$1,$2,$3,$4,'offline',now(),now())",
        &[
            placeholder.as_str().into(),
            label(&text_of(creator_entry, "leader_label")).into(),
            REMOTE.into(),
            channel_id.as_str().into(),
        ],
    )?;
    sql.query(
        "INSERT INTO \
         interhub_channels(channel_id,creator_hub_id,creator_session_id,code_hash,\
         code_generation) VALUES($1,$2,$3,'',0) ON CONFLICT(channel_id) DO UPDATE SET \
         creator_hub_id=excluded.creator_hub_id,updated_at=now()",
        &[
            channel_id.as_str().into(),
            creator.id.as_str().into(),
            placeholder.as_str().into(),
        ],
    )?;
    for entry in members {
        let hub = text_of(entry, "hub_id");
        let own = hub == local;
        let peer = match own {
            true => identity_value(identity.public()),
            false => entry.get("peer_identity").cloned().unwrap_or(JsValue::Null),
        };
        let leader = match own {
            true => Some(caller.0.to_owned()),
            false => leader_of(entry),
        };
        let name = match own {
            true => label(caller.1),
            false => label(&text_of(entry, "leader_label")),
        };
        sql.query(
            "INSERT INTO \
             interhub_members(channel_id,hub_id,peer_identity,leader_session_id,leader_label,\
             joined_at) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(channel_id,hub_id) DO UPDATE SET \
             peer_identity=excluded.peer_identity,leader_session_id=excluded.leader_session_id,\
             leader_label=excluded.leader_label,removed_at=NULL",
            &[
                channel_id.as_str().into(),
                hub.into(),
                Param::Json(peer),
                leader.into(),
                name.into(),
                text_of(entry, "joined_at").into(),
            ],
        )?;
    }
    let settled = projects::settle(sql, &channel_id, &local, &creator.id, project, book.now_ms)?;
    let recorded = listed(&local).and_then(leader_of);
    Ok(Joined {
        hub_id: local,
        project_id: settled,
        leader_changed: recorded.as_deref() != Some(caller.0),
        channel_id,
    })
}

fn member_identity(
    book: &Book<'_, '_>,
    channel: &str,
    hub: &str,
) -> Result<Option<(InterhubPeerIdentity, bool)>> {
    let row = one(
        book.sql,
        "SELECT peer_identity,removed_at FROM interhub_members WHERE channel_id=$1 AND hub_id=$2",
        &[channel.into(), hub.into()],
    )?;
    Ok(row.map(|row| (stored_identity(&row), row.text("removed_at").is_some())))
}

/// The identity on record for a hub, removed members included.
pub(super) fn member_record(
    book: &Book<'_, '_>,
    channel: &str,
    hub: &str,
) -> Result<Option<(InterhubPeerIdentity, bool)>> {
    member_identity(book, channel, hub)
}

pub(super) fn creator_of(book: &Book<'_, '_>, channel: &str) -> Result<Option<String>> {
    let row = one(
        book.sql,
        "SELECT creator_hub_id FROM interhub_channels WHERE channel_id=$1",
        &[channel.into()],
    )?;
    Ok(row.map(|row| text(&row, "creator_hub_id")))
}

/// What each kind of event asks of an origin that was already authenticated.
pub(super) fn authorize(
    book: &Book<'_, '_>,
    event: &Signed<'_>,
    payload: &JsValue,
) -> Result<Event> {
    let channel = event.channel_id;
    let from_creator = creator_of(book, channel)?.as_deref() == Some(event.origin_hub_id);
    let refused = |message: &str| Error::Refused(ContractError::new(403, message));
    let payload = payload.to_serde();
    match event.kind {
        "membership" => {
            let payload: Value = parse(&MEMBERSHIP, Some(&payload))?;
            let identity = identity_of(&JsValue::from(&payload["peer_identity"]));
            hub_net::validate_identity(&identity).map_err(net)?;
            check(
                payload["hub_id"] == identity.id.as_str()
                    && payload["peer_public_key"] == identity.signing.as_str(),
                "Membresía inter-hub inválida",
                403,
            )?;
            let own = payload["hub_id"] == event.origin_hub_id
                && is_member(book, channel, event.origin_hub_id)?;
            check(
                from_creator || own,
                "Sólo el hub creador admite miembros",
                403,
            )?;
            Ok(Event::Membership(payload))
        }
        "code" => {
            check(from_creator, "Sólo el hub creador gestiona el código", 403)?;
            Ok(Event::Code(parse(&CODE, Some(&payload))?))
        }
        "project" => {
            check(
                from_creator,
                "Sólo el hub creador declara el proyecto del canal",
                403,
            )?;
            Ok(Event::Project(parse(&PROJECT, Some(&payload))?))
        }
        kind => {
            let payload: Value = parse(&PAYLOAD, Some(&payload))?;
            let found = payload["type"].as_str().unwrap_or_default();
            check(
                chat_kind(found) == kind,
                "Tipo de evento inter-hub inválido",
                403,
            )?;
            if found == "escalation" {
                let escalation = &payload["escalation"];
                check(
                    escalation["from_hub_id"] == event.origin_hub_id,
                    "La escalada debe provenir del hub que escala",
                    403,
                )?;
                let target = escalation["to_hub_id"].as_str().unwrap_or_default();
                check(
                    is_member(book, channel, target)?,
                    "La escalada apunta a un hub ajeno al canal",
                    403,
                )?;
            }
            let origin = member_identity(book, channel, event.origin_hub_id)?;
            let (identity, _) =
                origin.ok_or_else(|| refused("El origen del evento no pertenece al canal"))?;
            Ok(Event::Chat {
                origin_name: identity.name,
                payload,
            })
        }
    }
}

/// Applies a code, project or membership event. True when the members or the declared project
/// changed, which may complete the evidence for the project of the channel.
pub(super) fn apply_control(
    book: &Book<'_, '_>,
    event: &Signed<'_>,
    applied: &Event,
    local: &str,
) -> Result<bool> {
    let sql = book.sql;
    let channel = event.channel_id;
    let at = parse_date(event.occurred_at).map_or_else(|| event.occurred_at.to_owned(), iso);
    match applied {
        Event::Code(payload) => {
            // Members only mirror the generation; a revocation does not raise it.
            let revoked = (payload["action"] == "revoked").then_some(event.occurred_at);
            sql.query(
                "UPDATE interhub_channels SET code_generation=MAX(code_generation,$2),\
                 code_revoked_at=CASE WHEN $2>code_generation THEN $3 WHEN $2=code_generation AND \
                 $3 IS NOT NULL THEN COALESCE(code_revoked_at,$3) ELSE code_revoked_at END,\
                 updated_at=now() WHERE channel_id=$1 AND creator_hub_id<>$4",
                &[
                    channel.into(),
                    Param::Integer(payload["generation"].as_i64().unwrap_or_default()),
                    revoked.map(str::to_owned).into(),
                    local.into(),
                ],
            )?;
            Ok(false)
        }
        Event::Project(payload) => {
            // The latest declaration wins; a replay may deliver several in any order.
            let updated = sql.query(
                "UPDATE interhub_channels SET shared_project_hint=$2,shared_project_hint_at=$3,\
                 shared_project_hint_event=$4,updated_at=now() WHERE channel_id=$1 AND \
                 creator_hub_id<>$5 AND (shared_project_hint_at IS NULL OR \
                 shared_project_hint_at<$3 OR shared_project_hint_at=$3 AND \
                 shared_project_hint_event<$4) RETURNING channel_id",
                &[
                    channel.into(),
                    payload["project_id"].as_str().unwrap_or_default().into(),
                    at.into(),
                    event.id.into(),
                    local.into(),
                ],
            )?;
            Ok(!updated.is_empty())
        }
        Event::Membership(payload) => {
            let hub = payload["hub_id"].as_str().unwrap_or_default();
            // A removal of this hub stops its copy; its own leader never comes from another one.
            if payload["action"] == "removed" {
                sql.query(
                    "UPDATE interhub_members SET removed_at=COALESCE(removed_at,$3) WHERE \
                     channel_id=$1 AND hub_id=$2",
                    &[channel.into(), hub.into(), at.into()],
                )?;
                return Ok(false);
            }
            if hub == local {
                return Ok(false);
            }
            let leader = payload["leader_id"]
                .as_str()
                .filter(|leader| !leader.is_empty())
                .map(str::to_owned);
            sql.query(
                "INSERT INTO \
                 interhub_members(channel_id,hub_id,peer_identity,leader_session_id,leader_label) \
                 VALUES($1,$2,$3,$4,$5) ON CONFLICT(channel_id,hub_id) DO UPDATE SET \
                 peer_identity=excluded.peer_identity,\
                 leader_session_id=excluded.leader_session_id,\
                 leader_label=excluded.leader_label,removed_at=NULL WHERE \
                 interhub_members.removed_at IS NULL OR interhub_members.removed_at<$6",
                &[
                    channel.into(),
                    hub.into(),
                    Param::Json(JsValue::from(&payload["peer_identity"])),
                    leader.into(),
                    label(payload["leader_label"].as_str().unwrap_or_default()).into(),
                    at.into(),
                ],
            )?;
            Ok(true)
        }
        Event::Chat { .. } => Ok(false),
    }
}

/// Appends the declaration of the project of a channel this hub created, when it differs from the
/// last one.
pub(super) fn announce_project(book: &Book<'_, '_>, channel: &str, local: &str) -> Result<bool> {
    let row = one(
        book.sql,
        "SELECT c.project_id,i.shared_project_hint FROM chat_channels c JOIN interhub_channels i \
         ON i.channel_id=c.id WHERE c.id=$1 AND c.kind='inter-hub' AND c.deleted_at IS NULL AND \
         i.creator_hub_id=$2",
        &[channel.into(), local.into()],
    )?;
    let project = row.as_ref().and_then(|row| {
        let project = row
            .text("project_id")
            .filter(|project| !project.is_empty())?;
        (row.text("shared_project_hint") != Some(project)).then(|| project.to_owned())
    });
    let Some(project) = project else {
        return Ok(false);
    };
    let declared = value([("project_id", js(project.as_str()))]);
    let envelope = append(book, channel, "project", declared, None)?;
    book.sql.query(
        "UPDATE interhub_channels SET shared_project_hint=$2,shared_project_hint_at=$3,\
         shared_project_hint_event=$4 WHERE channel_id=$1",
        &[
            channel.into(),
            project.into(),
            text_of(&envelope, "occurred_at").into(),
            text_of(&envelope, "id").into(),
        ],
    )?;
    Ok(true)
}

fn unavailable(message: &str) -> JsValue {
    value([("status", js("unavailable")), ("message", js(message))])
}

/// The project of a channel for `joiner`, an active member hub: `none`, `invitation` or
/// `unavailable`. A hub already in the project keeps what it has and a revoked one is not
/// restored. A failure undoes what this wrote.
pub(super) fn project_transfer(
    book: &Book<'_, '_>,
    channel: &str,
    joiner: &InterhubPeerIdentity,
    local: &str,
) -> Result<JsValue> {
    let row = one(
        book.sql,
        "SELECT c.project_id,m.peer_identity,m.join_code_role FROM chat_channels c JOIN \
         interhub_channels i ON i.channel_id=c.id JOIN interhub_members m ON m.channel_id=c.id \
         AND m.hub_id=$2 AND m.removed_at IS NULL WHERE c.id=$1 AND c.kind='inter-hub' AND \
         c.deleted_at IS NULL AND i.creator_hub_id=$3",
        &[channel.into(), joiner.id.as_str().into(), local.into()],
    )?;
    let Some(row) = row else {
        return Ok(unavailable("El hub ya no es miembro activo del canal."));
    };
    let project = row.text("project_id").filter(|project| !project.is_empty());
    let Some(project) = project.map(str::to_owned) else {
        return Ok(value([("status", js("none"))]));
    };
    if !projects::usable(book.sql, &project, &[local], book.now_ms)? {
        return Ok(unavailable(
            "El proyecto del canal no es un proyecto compartido activo del hub creador.",
        ));
    }
    let current = stored_identity(&row);
    if current.id != joiner.id
        || current.signing != joiner.signing
        || current.encryption != joiner.encryption
    {
        return Ok(unavailable(
            "El canal, su proyecto o la membresía del hub cambiaron durante la operación.",
        ));
    }
    let policy = book.get(&project)?.policy;
    let found = member(&policy, &joiner.id);
    if found.is_some_and(|found| crate::data::truthy(found.get("revoked"))) {
        return Ok(unavailable(
            "El acceso de este hub al proyecto fue revocado.",
        ));
    }
    if !active(found, book.now_ms) {
        let joined = text(&row, "join_code_role");
        let part = match found.map(role) {
            Some(previous) if rank(&previous) >= rank(&joined) => previous,
            _ => joined,
        };
        let invite =
            part == "owner" || found.is_some_and(|found| crate::data::truthy(found.get("invite")));
        book.change_member(&project, joiner, &part, invite, false)?;
    }
    let packet = book.invitation(&project)?;
    Ok(value([("status", js("invitation")), ("packet", packet)]))
}

/// A member that should be offered the project of its channel.
#[derive(Clone)]
pub(super) struct Pending {
    pub channel_id: String,
    pub hub_id: String,
    pub project_id: String,
}

/// Creator side: active members that speak the transfer, without an accepted offer for the current
/// project and policy, whose backoff is over.
pub(super) fn pending_offers(book: &Book<'_, '_>, local: &str) -> Result<Vec<Pending>> {
    let rows = book.sql.query(
        "SELECT m.channel_id,m.hub_id,c.project_id,p.policy_hash FROM interhub_members m JOIN \
         interhub_channels i ON i.channel_id=m.channel_id JOIN chat_channels c ON c.id=m.channel_id \
         JOIN shared_projects p ON p.id=c.project_id AND p.enabled=1 AND p.conflict IS NULL WHERE \
         i.creator_hub_id=$1 AND m.hub_id<>$1 AND m.removed_at IS NULL AND \
         m.join_protocol_version>=$2 AND c.kind='inter-hub' AND c.deleted_at IS NULL AND \
         c.closed_at IS NULL AND c.project_id IS NOT NULL AND (m.project_offer_status IS NOT \
         'accepted' OR m.project_offer_project IS NOT c.project_id OR m.project_offer_policy IS \
         NOT p.policy_hash) AND (m.project_offer_next_at IS NULL OR m.project_offer_next_at<=$3) \
         ORDER BY m.channel_id,m.joined_at,m.hub_id",
        &[
            local.into(),
            Param::Integer(PROJECT_PROTOCOL),
            iso(book.now_ms).into(),
        ],
    )?;
    Ok(rows
        .iter()
        .map(|row| Pending {
            channel_id: text(row, "channel_id"),
            hub_id: text(row, "hub_id"),
            project_id: text(row, "project_id"),
        })
        .collect())
}

pub(super) struct Offer {
    pub request: String,
    pub policy_hash: String,
    pub packet: JsValue,
}

/// Claims one attempt and builds the offer from the current policy, or `None` when the member no
/// longer qualifies.
pub(super) fn build_offer(
    book: &Book<'_, '_>,
    target: &Pending,
    local: &str,
) -> Result<Option<Offer>> {
    let (request, now) = (new_id(), iso(book.now_ms));
    let claimed = book.sql.query(
        "UPDATE interhub_members SET project_offer_request=$4,project_offer_project=$3,\
         project_offer_policy=NULL,project_offer_status='sent',\
         project_offer_attempts=project_offer_attempts+1,project_offer_at=$5,\
         project_offer_message=NULL,project_offer_next_at=strftime('%Y-%m-%dT%H:%M:%fZ',$5,\
         '+'||min(15*(1<<min(project_offer_attempts,8)),3600)||' seconds') WHERE channel_id=$1 \
         AND hub_id=$2 AND removed_at IS NULL AND join_protocol_version>=$6 AND \
         (project_offer_next_at IS NULL OR project_offer_next_at<=$5) AND EXISTS(SELECT 1 FROM \
         chat_channels c JOIN interhub_channels i ON i.channel_id=c.id WHERE c.id=$1 AND \
         c.project_id=$3 AND c.deleted_at IS NULL AND i.creator_hub_id=$7) RETURNING \
         peer_identity",
        &[
            target.channel_id.as_str().into(),
            target.hub_id.as_str().into(),
            target.project_id.as_str().into(),
            request.as_str().into(),
            now.as_str().into(),
            Param::Integer(PROJECT_PROTOCOL),
            local.into(),
        ],
    )?;
    let Some(claimed) = claimed.first() else {
        return Ok(None);
    };
    let joiner = stored_identity(claimed);
    let granted = crate::sql::savepoint(book.sql, |_| {
        project_transfer(book, &target.channel_id, &joiner, local)
    });
    let grant = granted.unwrap_or_else(|error| unavailable(&refusal(&error)));
    let keys = |extra: Param| {
        [
            target.channel_id.as_str().into(),
            target.hub_id.as_str().into(),
            extra,
            request.as_str().into(),
            now.as_str().into(),
        ]
    };
    let packet = grant.get("packet").cloned();
    let Some(packet) = packet else {
        if text_of(&grant, "status") == "unavailable" {
            book.sql.query(
                "UPDATE interhub_members SET project_offer_status='unavailable',\
                 project_offer_message=$3 WHERE channel_id=$1 AND hub_id=$2 AND \
                 project_offer_request=$4 AND project_offer_at=$5",
                &keys(text_of(&grant, "message").into()),
            )?;
        }
        return Ok(None);
    };
    let Some(latest) = projects::latest_policy(&packet) else {
        return Ok(None);
    };
    let policy_hash = digest(latest);
    let recorded = book.sql.query(
        "UPDATE interhub_members SET project_offer_policy=$3 WHERE channel_id=$1 AND hub_id=$2 \
         AND project_offer_request=$4 AND project_offer_at=$5 AND removed_at IS NULL RETURNING \
         hub_id",
        &keys(policy_hash.as_str().into()),
    )?;
    Ok((!recorded.is_empty()).then_some(Offer {
        request,
        policy_hash,
        packet,
    }))
}

/// The message of a failure to prepare the project of a channel.
pub(super) fn refusal(error: &Error) -> String {
    match error {
        Error::Refused(error) => clean(&error.message),
        Error::Store(_) => "No se pudo preparar el proyecto compartido.".to_owned(),
    }
}

/// Stores the answer to the last offer of a member, if it still awaits one.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_offer_result(
    book: &Book<'_, '_>,
    channel: &str,
    hub: &str,
    request: &str,
    project: &str,
    policy_hash: &str,
    status: &str,
) -> Result<()> {
    book.sql.query(
        "UPDATE interhub_members SET project_offer_status=$6,project_offer_message=NULL,\
         project_offer_attempts=CASE WHEN $6='accepted' THEN 0 ELSE project_offer_attempts END,\
         project_offer_next_at=CASE WHEN $6='accepted' THEN NULL WHEN $6='rejected' THEN $7 ELSE \
         project_offer_next_at END WHERE channel_id=$1 AND hub_id=$2 AND removed_at IS NULL AND \
         project_offer_request=$3 AND project_offer_project=$4 AND project_offer_policy=$5 AND \
         project_offer_status='sent'",
        &[
            channel.into(),
            hub.into(),
            request.into(),
            project.into(),
            policy_hash.into(),
            status.into(),
            iso(book.now_ms.saturating_add(OFFER_BACKOFF_MAX_MS)).into(),
        ],
    )?;
    Ok(())
}

/// Starts an import of a project while the channel has none or already uses that one.
pub(super) fn begin_attempt(
    book: &Book<'_, '_>,
    channel: &str,
    project: &str,
) -> Result<Option<String>> {
    let attempt = new_id();
    let updated = book.sql.query(
        "UPDATE interhub_channels SET project_pending_attempt=$2,project_pending_id=NULL,\
         project_pending_reason=NULL,updated_at=now() WHERE channel_id=$1 AND EXISTS(SELECT 1 \
         FROM chat_channels WHERE id=$1 AND (project_id IS NULL OR project_id=$3)) RETURNING \
         channel_id",
        &[channel.into(), attempt.as_str().into(), project.into()],
    )?;
    Ok((!updated.is_empty()).then_some(attempt))
}

/// Ends one attempt, unless a newer one replaced it.
pub(super) fn finish_attempt(
    book: &Book<'_, '_>,
    channel: &str,
    attempt: &str,
    pending: Option<(&str, &str)>,
) -> Result<bool> {
    let updated = book.sql.query(
        "UPDATE interhub_channels SET project_pending_id=$3,project_pending_reason=$4,\
         project_pending_attempt=CASE WHEN $3 IS NULL AND $4 IS NULL THEN NULL ELSE \
         project_pending_attempt END,updated_at=now() WHERE channel_id=$1 AND \
         project_pending_attempt=$2 RETURNING channel_id",
        &[
            channel.into(),
            attempt.into(),
            pending.map(|(project, _)| project.to_owned()).into(),
            pending.map(|(_, reason)| clean(reason)).into(),
        ],
    )?;
    Ok(!updated.is_empty())
}

/// Sets or clears what is pending outside an attempt, which voids every older one.
pub(super) fn set_pending(
    book: &Book<'_, '_>,
    channel: &str,
    pending: Option<(&str, &str)>,
) -> Result<()> {
    book.sql.query(
        "UPDATE interhub_channels SET project_pending_id=$2,project_pending_reason=$3,\
         project_pending_attempt=NULL,updated_at=now() WHERE channel_id=$1",
        &[
            channel.into(),
            pending.map(|(project, _)| project.to_owned()).into(),
            pending.map(|(_, reason)| clean(reason)).into(),
        ],
    )?;
    Ok(())
}

/// The project awaiting and why.
pub(super) fn pending_project(
    book: &Book<'_, '_>,
    channel: &str,
) -> Result<Option<(Option<String>, String)>> {
    let row = one(
        book.sql,
        "SELECT project_pending_id,project_pending_reason FROM interhub_channels WHERE \
         channel_id=$1",
        &[channel.into()],
    )?;
    Ok(row.and_then(|row| {
        let reason = row
            .text("project_pending_reason")
            .filter(|reason| !reason.is_empty())?
            .to_owned();
        let project = row.text("project_pending_id").map(str::to_owned);
        Some((project.filter(|project| !project.is_empty()), reason))
    }))
}

/// `JsString` of a leader as the protocol carries it.
pub(super) fn units(value: &str) -> JsString {
    value.into()
}
