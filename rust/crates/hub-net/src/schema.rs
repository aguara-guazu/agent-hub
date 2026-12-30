use hub_contracts::collaboration::CHAT_CHANNEL_DESCRIPTION_MAX;
use hub_contracts::schema::{self, Schema};
use hub_js::{JsString, JsValue};

use crate::NetError;

const HEX_64: &str = "^[a-f0-9]{64}$";

pub(crate) fn is_uuid(value: &str) -> bool {
    let value = serde_json::Value::String(value.to_owned());
    schema::string().uuid().parse(Some(&value)).is_ok()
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

pub(crate) fn envelope_schema() -> Schema {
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

/// `rosterSchema` of `interhub/network.ts`.
fn roster_schema() -> Schema {
    let datetime = || schema::string().datetime(false);
    let hub_id = || schema::string().regex(HEX_64);
    let channel = schema::object(vec![
        ("id", schema::string().uuid()),
        ("name", schema::string().min(1).max(200)),
        (
            "description",
            schema::string()
                .max(CHAT_CHANNEL_DESCRIPTION_MAX as u32)
                .nullable(),
        ),
        ("creator_hub_id", hub_id()),
        ("created_at", datetime()),
    ])
    .strict();
    let member = schema::object(vec![
        ("hub_id", hub_id()),
        ("peer_identity", public_identity_schema()),
        ("leader_session_id", schema::string().max(200).nullable()),
        ("leader_label", schema::string().max(200)),
        ("joined_at", datetime()),
    ])
    .strict();
    schema::object(vec![
        ("version", schema::number().int().min(1).max(1)),
        ("channel", channel),
        ("members", schema::array(member).min(1).max(64)),
        ("issued_at", datetime()),
        ("signature", schema::string().min(1).max(200)),
    ])
    .strict()
}

/// The project block of a version 2 join result, discriminated by `status`.
fn transfer_schema(status: Option<&str>) -> Schema {
    let mut fields = vec![(
        "status",
        schema::one_of(&["none", "invitation", "unavailable"]),
    )];
    match status {
        Some("invitation") => fields.push(("packet", invitation_schema())),
        Some("unavailable") => fields.push(("message", schema::string().max(500))),
        _ => {}
    }
    schema::object(fields).strict()
}

pub(crate) fn validate_roster(value: &JsValue) -> Result<(), NetError> {
    validate_join(roster_schema(), value)
}

pub(crate) fn validate_transfer(value: &JsValue) -> Result<(), NetError> {
    let status = value
        .get("status")
        .and_then(JsValue::as_str_units)
        .and_then(JsString::to_utf8);
    validate_join(transfer_schema(status.as_deref()), value)
}

fn validate_join(schema: Schema, value: &JsValue) -> Result<(), NetError> {
    schema
        .parse(Some(&value.to_serde()))
        .map(|_| ())
        .map_err(|failure| {
            let error = hub_contracts::ContractError::from(failure);
            NetError::new(error.status, "join_invalid", error.message)
        })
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

pub(crate) fn event_schema() -> Schema {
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
