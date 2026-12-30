use chrono::DateTime;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::schema::{self, Schema};
use hub_js::{JsString, JsValue};

use crate::{MAX_FRAME, NetError, digest, verify};

const CLOCK_WINDOW_MS: i64 = 300_000;
const HEX_64: &str = "^[a-f0-9]{64}$";
const MAX_EVENT_CIPHERTEXT: usize = 48_000_000;

#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedSharedEvent {
    pub value: JsValue,
    pub id: String,
    pub project: String,
    pub policy: String,
    pub author: String,
    pub created_at: String,
    pub origin_seq: Option<i64>,
}

fn public_identity_schema() -> Schema {
    schema::object(vec![
        ("id", schema::string().regex(HEX_64)),
        ("signing", schema::string().max(200)),
        ("encryption", schema::string().max(200)),
        ("name", schema::string().min(1).max(120)),
    ])
    .strict()
}

fn envelope_schema() -> Schema {
    schema::object(vec![
        ("enc", schema::string().max(200)),
        ("ciphertext", schema::string().max(200_000)),
    ])
    .strict()
}

fn member_schema() -> Schema {
    schema::object(vec![
        ("identity", public_identity_schema()),
        ("role", schema::one_of(&["owner", "maintainer", "reader"])),
        ("invite", schema::boolean()),
        ("expires_at", schema::string().datetime(false).nullable()),
        ("revoked", schema::boolean()),
    ])
    .strict()
}

fn policy_schema() -> Schema {
    schema::object(vec![
        ("project", schema::string().uuid()),
        ("revision", schema::number().int().min(0)),
        ("parent", schema::string().nullable()),
        ("issuer", schema::string()),
        ("epoch", schema::string().uuid()),
        ("created_at", schema::string().datetime(false)),
        ("members", schema::array(member_schema()).min(1).max(100)),
        ("keys", schema::record(envelope_schema())),
        ("recovery_keys", schema::record(envelope_schema())),
        ("history", schema::array(schema::string()).max(100_000)),
        ("supersedes", schema::array(schema::string()).max(1_000)),
        ("signature", schema::string().max(200)),
    ])
    .strict()
}

fn genesis_schema() -> Schema {
    schema::object(vec![
        ("id", schema::string().uuid()),
        ("title", schema::string().min(1).max(300)),
        ("description", schema::string().max(8_000)),
        ("recovery", public_identity_schema()),
        ("owner", public_identity_schema()),
        ("created_at", schema::string().datetime(false)),
        ("signature", schema::string().max(200)),
    ])
    .strict()
}

fn invitation_schema() -> Schema {
    schema::object(vec![
        ("format", schema::one_of(&["agenthub-invitation-v1"])),
        ("genesis", genesis_schema()),
        (
            "policies",
            schema::array(policy_schema()).min(1).max(10_000),
        ),
        (
            "proofs",
            schema::array(policy_schema()).max(10_000).optional(),
        ),
    ])
    .strict()
}

pub fn validate_invitation(value: &JsValue) -> Result<(), NetError> {
    invitation_schema()
        .parse(Some(&value.to_serde()))
        .map(|_| ())
        .map_err(|failure| {
            let error = hub_contracts::ContractError::from(failure);
            NetError::new(error.status, "invitation_schema_invalid", error.message)
        })
}

pub fn validate_policy(value: &JsValue) -> Result<(), NetError> {
    policy_schema()
        .parse(Some(&value.to_serde()))
        .map(|_| ())
        .map_err(|failure| {
            let error = hub_contracts::ContractError::from(failure);
            NetError::new(error.status, "policy_invalid", error.message)
        })
}

fn box_schema() -> Schema {
    schema::object(vec![
        ("nonce", schema::string().max(30)),
        ("ciphertext", schema::string().max(180_000_000)),
        ("tag", schema::string().max(30)),
    ])
    .strict()
}

fn event_schema() -> Schema {
    schema::object(vec![
        ("origin_seq", schema::number().int().min(1).optional()),
        ("id", schema::string().regex(HEX_64)),
        ("project", schema::string().uuid()),
        ("policy", schema::string()),
        ("author", schema::string()),
        ("created_at", schema::string().datetime(false)),
        ("nonce", schema::string().uuid()),
        ("body", box_schema()),
        ("signature", schema::string().max(200)),
    ])
    .strict()
}

fn field<'a>(value: &'a JsValue, key: &str) -> Result<&'a JsValue, NetError> {
    value
        .get(key)
        .ok_or_else(|| NetError::invalid("shared_event_invalid", format!("falta {key}")))
}

fn text(value: &JsValue) -> Result<String, NetError> {
    value
        .as_str_units()
        .and_then(JsString::to_utf8)
        .ok_or_else(|| NetError::invalid("shared_event_invalid", "se esperaba texto UTF-8"))
}

fn unsigned(value: &JsValue) -> Result<JsValue, NetError> {
    let JsValue::Object(entries) = value else {
        return Err(NetError::invalid(
            "shared_event_invalid",
            "se esperaba un objeto",
        ));
    };
    Ok(JsValue::Object(
        entries
            .iter()
            .filter(|(key, _)| !matches!(key.to_utf8().as_deref(), Some("id" | "signature")))
            .cloned()
            .collect(),
    ))
}

pub fn verify_shared_event_at(
    value: &JsValue,
    wire_bytes: usize,
    author: &InterhubPeerIdentity,
    now_ms: i64,
) -> Result<VerifiedSharedEvent, NetError> {
    if wire_bytes > MAX_FRAME {
        return Err(NetError::new(
            413,
            "shared_event_too_large",
            "El aporte supera el límite de transferencia",
        ));
    }
    event_schema()
        .parse(Some(&value.to_serde()))
        .map_err(|failure| {
            let error = hub_contracts::ContractError::from(failure);
            NetError::new(error.status, "shared_event_invalid", error.message)
        })?;
    let ciphertext = text(field(field(value, "body")?, "ciphertext")?)?;
    if ciphertext.len() > MAX_EVENT_CIPHERTEXT {
        return Err(NetError::new(
            413,
            "shared_event_too_large",
            "El aporte supera el límite de transferencia",
        ));
    }
    let unsigned = unsigned(value)?;
    let id = text(field(value, "id")?)?;
    let author_id = text(field(value, "author")?)?;
    let proof = text(field(value, "signature")?)?;
    let created_at = text(field(value, "created_at")?)?;
    let created_ms = DateTime::parse_from_rfc3339(&created_at)
        .map_err(|_| NetError::invalid("shared_event_invalid", "Fecha de aporte inválida"))?
        .timestamp_millis();
    if digest(&unsigned) != id
        || author_id != author.id
        || created_ms > now_ms.saturating_add(CLOCK_WINDOW_MS)
        || !verify(&unsigned, &proof, author)
    {
        return Err(NetError::new(
            403,
            "shared_event_signature_invalid",
            "Firma de aporte inválida",
        ));
    }
    let origin_seq = match value.get("origin_seq") {
        Some(JsValue::Number(number)) => Some(*number as i64),
        Some(_) => {
            return Err(NetError::invalid(
                "shared_event_invalid",
                "secuencia de origen inválida",
            ));
        }
        None => None,
    };
    Ok(VerifiedSharedEvent {
        value: value.clone(),
        id,
        project: text(field(value, "project")?)?,
        policy: text(field(value, "policy")?)?,
        author: author_id,
        created_at,
        origin_seq,
    })
}

pub fn verify_shared_event(
    value: &JsValue,
    wire_bytes: usize,
    author: &InterhubPeerIdentity,
) -> Result<VerifiedSharedEvent, NetError> {
    verify_shared_event_at(
        value,
        wire_bytes,
        author,
        chrono::Utc::now().timestamp_millis(),
    )
}
