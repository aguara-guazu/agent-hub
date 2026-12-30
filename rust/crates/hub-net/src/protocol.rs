use chrono::{DateTime, SecondsFormat, Utc};
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::schema::{self, Schema};
use hub_js::{JsString, JsValue};

use crate::{Identity, MAX_ENVELOPE_BYTES, NetError, sign, validate_identity, verify};

const CLOCK_WINDOW_MS: u64 = 300_000;
const HEX_64: &str = "^[a-f0-9]{64}$";

#[derive(Clone, Debug, PartialEq)]
pub struct AuthenticatedHello {
    pub identity: InterhubPeerIdentity,
    pub projects: Vec<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EnvelopeShape {
    value: JsValue,
    unsigned: JsValue,
    proof: String,
    pub id: String,
    pub channel_id: String,
    pub origin_seq: Option<i64>,
    pub origin_hub_id: String,
    pub origin_peer_public_key: String,
    pub kind: String,
    pub occurred_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedEnvelope {
    pub value: JsValue,
    pub id: String,
    pub channel_id: String,
    pub origin_seq: Option<i64>,
    pub origin_hub_id: String,
    pub kind: String,
    pub occurred_at: String,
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

fn hello_schema() -> Schema {
    schema::object(vec![
        ("type", schema::one_of(&["hello"])),
        ("identity", public_identity_schema()),
        ("noise_key", schema::string()),
        ("created_at", schema::string()),
        (
            "projects",
            schema::array(schema::string().uuid()).max(1_000),
        ),
        ("signature", schema::string()),
    ])
    .strict()
}

fn envelope_schema() -> Schema {
    schema::object(vec![
        ("version", schema::number().int().min(1).max(1)),
        ("id", schema::string().uuid()),
        ("channel_id", schema::string().uuid()),
        ("origin_seq", schema::number().int().min(1).optional()),
        ("origin_hub_id", schema::string().regex(HEX_64)),
        ("origin_peer_public_key", schema::string().min(1).max(200)),
        ("origin_agent_id", schema::string().max(200).nullable()),
        (
            "kind",
            schema::one_of(&[
                "membership",
                "message",
                "thread",
                "presence",
                "escalation",
                "code",
                "project",
            ]),
        ),
        ("occurred_at", schema::string().datetime(false)),
        ("payload", schema::any()),
        ("signature", schema::string().min(1).max(200)),
    ])
    .strict()
}

fn shape(schema: &Schema, value: &JsValue, code: &'static str) -> Result<(), NetError> {
    schema
        .parse(Some(&value.to_serde()))
        .map(|_| ())
        .map_err(|failure| {
            let error = hub_contracts::ContractError::from(failure);
            NetError::new(error.status, code, error.message)
        })
}

fn field<'a>(value: &'a JsValue, key: &str, code: &'static str) -> Result<&'a JsValue, NetError> {
    value
        .get(key)
        .ok_or_else(|| NetError::invalid(code, format!("falta {key}")))
}

fn utf8(value: &JsValue, code: &'static str) -> Result<String, NetError> {
    value
        .as_str_units()
        .and_then(JsString::to_utf8)
        .ok_or_else(|| NetError::invalid(code, "se esperaba texto UTF-8"))
}

fn text_lossy(value: &JsValue, code: &'static str) -> Result<String, NetError> {
    value
        .as_str_units()
        .map(JsString::to_string_lossy)
        .ok_or_else(|| NetError::invalid(code, "se esperaba texto"))
}

fn identity_value(identity: &InterhubPeerIdentity) -> JsValue {
    JsValue::Object(vec![
        ("id".into(), JsValue::String(identity.id.as_str().into())),
        (
            "signing".into(),
            JsValue::String(identity.signing.as_str().into()),
        ),
        (
            "encryption".into(),
            JsValue::String(identity.encryption.as_str().into()),
        ),
        (
            "name".into(),
            JsValue::String(identity.name.as_str().into()),
        ),
    ])
}

pub(crate) fn identity_from_value(
    value: &JsValue,
    code: &'static str,
) -> Result<InterhubPeerIdentity, NetError> {
    let identity = InterhubPeerIdentity {
        id: utf8(field(value, "id", code)?, code)?,
        signing: utf8(field(value, "signing", code)?, code)?,
        encryption: utf8(field(value, "encryption", code)?, code)?,
        name: text_lossy(field(value, "name", code)?, code)?,
    };
    validate_identity(&identity)?;
    Ok(identity)
}

fn without_field(value: &JsValue, omitted: &str, code: &'static str) -> Result<JsValue, NetError> {
    let JsValue::Object(entries) = value else {
        return Err(NetError::invalid(code, "se esperaba un objeto"));
    };
    Ok(JsValue::Object(
        entries
            .iter()
            .filter(|(key, _)| key.to_utf8().as_deref() != Some(omitted))
            .cloned()
            .collect(),
    ))
}

pub fn hello_at(
    identity: &Identity,
    local_noise: &[u8; 32],
    projects: &[String],
    created_at: &str,
) -> Result<JsValue, NetError> {
    let body = JsValue::Object(vec![
        ("type".into(), JsValue::String("hello".into())),
        ("identity".into(), identity_value(identity.public())),
        (
            "noise_key".into(),
            JsValue::String(hex::encode(local_noise).as_str().into()),
        ),
        ("created_at".into(), JsValue::String(created_at.into())),
        (
            "projects".into(),
            JsValue::Array(
                projects
                    .iter()
                    .map(|project| JsValue::String(project.as_str().into()))
                    .collect(),
            ),
        ),
    ]);
    let proof = sign(&body, identity)?;
    let JsValue::Object(mut entries) = body else {
        return Err(NetError::new(
            500,
            "hello_invalid",
            "hello interno inválido",
        ));
    };
    entries.push(("signature".into(), JsValue::String(proof.as_str().into())));
    Ok(JsValue::Object(entries))
}

pub fn hello_now(
    identity: &Identity,
    local_noise: &[u8; 32],
    projects: &[String],
) -> Result<JsValue, NetError> {
    hello_at(
        identity,
        local_noise,
        projects,
        &Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    )
}

pub fn verify_hello_at(
    value: &JsValue,
    expected_noise: &[u8; 32],
    now_ms: i64,
) -> Result<AuthenticatedHello, NetError> {
    const CODE: &str = "hello_invalid";
    shape(&hello_schema(), value, CODE)?;
    let unsigned = without_field(value, "signature", CODE)?;
    let identity_raw = field(value, "identity", CODE)?;
    let identity = identity_from_value(identity_raw, CODE)?;
    let noise = utf8(field(value, "noise_key", CODE)?, CODE)?;
    let created_at = utf8(field(value, "created_at", CODE)?, CODE)?;
    let created_ms = DateTime::parse_from_rfc3339(&created_at)
        .map_err(|_| NetError::invalid(CODE, "fecha de hello inválida"))?
        .timestamp_millis();
    let proof = utf8(field(value, "signature", CODE)?, CODE)?;
    if noise != hex::encode(expected_noise)
        || now_ms.abs_diff(created_ms) >= CLOCK_WINDOW_MS
        || !verify(&unsigned, &proof, &identity)
    {
        return Err(NetError::new(
            403,
            "peer_identity_invalid",
            "Identidad del peer inválida",
        ));
    }
    let JsValue::Array(projects) = field(value, "projects", CODE)? else {
        return Err(NetError::invalid(CODE, "proyectos inválidos"));
    };
    let projects = projects
        .iter()
        .map(|project| utf8(project, CODE))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AuthenticatedHello {
        identity,
        projects,
        created_at,
    })
}

pub fn verify_hello(
    value: &JsValue,
    expected_noise: &[u8; 32],
) -> Result<AuthenticatedHello, NetError> {
    verify_hello_at(value, expected_noise, Utc::now().timestamp_millis())
}

pub fn inspect_envelope_at(
    value: &JsValue,
    wire_bytes: usize,
    now_ms: i64,
) -> Result<EnvelopeShape, NetError> {
    if wire_bytes > MAX_ENVELOPE_BYTES {
        return Err(NetError::new(
            413,
            "envelope_too_large",
            "Evento inter-hub demasiado grande",
        ));
    }
    const CODE: &str = "envelope_invalid";
    shape(&envelope_schema(), value, CODE)?;
    let occurred_at = utf8(field(value, "occurred_at", CODE)?, CODE)?;
    let occurred_ms = DateTime::parse_from_rfc3339(&occurred_at)
        .map_err(|_| NetError::invalid(CODE, "fecha de evento inválida"))?
        .timestamp_millis();
    if occurred_ms > now_ms.saturating_add(CLOCK_WINDOW_MS as i64) {
        return Err(NetError::new(403, CODE, "Fecha de evento inválida"));
    }
    let origin_seq = match field(value, "origin_seq", CODE) {
        Ok(JsValue::Number(number)) => Some(*number as i64),
        Ok(_) => return Err(NetError::invalid(CODE, "secuencia de origen inválida")),
        Err(_) => None,
    };
    Ok(EnvelopeShape {
        value: value.clone(),
        unsigned: without_field(value, "signature", CODE)?,
        proof: utf8(field(value, "signature", CODE)?, CODE)?,
        id: utf8(field(value, "id", CODE)?, CODE)?,
        channel_id: utf8(field(value, "channel_id", CODE)?, CODE)?,
        origin_seq,
        origin_hub_id: utf8(field(value, "origin_hub_id", CODE)?, CODE)?,
        origin_peer_public_key: utf8(field(value, "origin_peer_public_key", CODE)?, CODE)?,
        kind: utf8(field(value, "kind", CODE)?, CODE)?,
        occurred_at,
    })
}

pub fn inspect_envelope(value: &JsValue, wire_bytes: usize) -> Result<EnvelopeShape, NetError> {
    inspect_envelope_at(value, wire_bytes, Utc::now().timestamp_millis())
}

pub fn authenticate_envelope(
    envelope: EnvelopeShape,
    origin: &InterhubPeerIdentity,
) -> Result<VerifiedEnvelope, NetError> {
    if envelope.origin_hub_id != origin.id
        || envelope.origin_peer_public_key != origin.signing
        || !verify(&envelope.unsigned, &envelope.proof, origin)
    {
        return Err(NetError::new(
            403,
            "signature_invalid",
            "Firma de evento inter-hub inválida",
        ));
    }
    Ok(VerifiedEnvelope {
        value: envelope.value,
        id: envelope.id,
        channel_id: envelope.channel_id,
        origin_seq: envelope.origin_seq,
        origin_hub_id: envelope.origin_hub_id,
        kind: envelope.kind,
        occurred_at: envelope.occurred_at,
    })
}

pub fn verify_envelope_at(
    value: &JsValue,
    wire_bytes: usize,
    origin: &InterhubPeerIdentity,
    now_ms: i64,
) -> Result<VerifiedEnvelope, NetError> {
    authenticate_envelope(inspect_envelope_at(value, wire_bytes, now_ms)?, origin)
}

pub fn verify_envelope(
    value: &JsValue,
    wire_bytes: usize,
    origin: &InterhubPeerIdentity,
) -> Result<VerifiedEnvelope, NetError> {
    authenticate_envelope(inspect_envelope(value, wire_bytes)?, origin)
}
