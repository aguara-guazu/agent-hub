//! `payloadSchema` of 1.0.1: the decrypted body of a shared event.

use hub_contracts::schema::{self, Schema};
use hub_js::JsValue;
use serde_json::Value;

use crate::NetError;
use crate::schema::envelope_schema;

const HEX_64: &str = "^[a-f0-9]{64}$";

fn kind(name: &'static [&'static str]) -> Schema {
    schema::one_of(name)
}

fn message() -> Schema {
    schema::object(vec![
        ("kind", kind(&["message"])),
        ("text", schema::string().min(1).max(8_000)),
        ("agent", schema::string().max(200).nullable()),
        ("agent_label", schema::string().max(200)),
        ("to_member", schema::string().nullable()),
        ("to_agent", schema::string().max(200).nullable()),
        ("expires_at", schema::string().datetime(false)),
        ("reply_to", schema::string().nullable()),
        ("private_body", envelope_schema().nullable()),
        ("sender_body", envelope_schema().nullable()),
    ])
    .strict()
}

fn fragment() -> Schema {
    schema::object(vec![
        ("text", schema::string().min(1).max(100_000)),
        ("speaker", schema::string().max(200).optional()),
        ("offset_ms", schema::number().int().min(0).optional()),
    ])
    .strict()
}

fn attachment() -> Schema {
    schema::object(vec![
        ("format", schema::one_of(&["agenthub-file-v1"])),
        ("filename", schema::string().max(300)),
        ("mime_type", schema::string().max(200)),
        ("size", schema::number().int().min(0).max(25_000_000)),
        ("sha256", schema::string().regex(HEX_64)),
        ("data_base64", schema::string().max(34_000_000)),
    ])
    .strict()
}

fn fact() -> Schema {
    schema::object(vec![
        ("text", schema::string().max(20_000)),
        ("category", schema::string().max(100)),
        (
            "evidence",
            schema::array(schema::number().int().min(0)).max(100),
        ),
        ("model", schema::string().max(200).optional()),
    ])
    .strict()
}

fn publication() -> Schema {
    schema::object(vec![
        ("kind", kind(&["publication"])),
        ("key", schema::string().min(1).max(1_000)),
        ("previous", schema::array(schema::string()).max(100)),
        ("title", schema::string().min(1).max(300)),
        (
            "source_kind",
            schema::one_of(&["meeting", "document", "message", "note", "issue", "event"]),
        ),
        ("fragments", schema::array(fragment()).max(20_000)),
        ("url", schema::string().max(2_000).nullable()),
        ("occurred_at", schema::string().nullable()),
        ("attachment", attachment().nullable()),
        ("facts", schema::array(fact()).max(5_000)),
        ("agent", schema::string().max(200).nullable()),
        ("processing_key", schema::string().max(200).nullable()),
    ])
    .strict()
}

fn object() -> Schema {
    schema::object(vec![
        ("kind", kind(&["object"])),
        ("key", schema::string().min(1).max(1_000)),
        ("previous", schema::array(schema::string()).max(100)),
        ("agent", schema::string().max(200).nullable()),
        ("value", schema::any()),
    ])
    .strict()
}

/// `fieldsSchema`; the uniqueness of the keys is checked by the caller.
fn fields() -> Schema {
    schema::array(
        schema::object(vec![
            ("key", schema::string().regex("^[a-z][a-z0-9_]{0,63}$")),
            ("label", schema::string().trim().min(1).max(100)),
            (
                "type",
                schema::one_of(&[
                    "text", "number", "boolean", "date", "datetime", "entity", "json",
                ]),
            ),
            ("required", schema::boolean().default(false)),
        ])
        .strict(),
    )
    .max(64)
}

fn collection() -> Schema {
    schema::object(vec![
        ("kind", kind(&["collection"])),
        ("title", schema::string().min(1).max(500)),
        ("description", schema::string().max(8_000)),
        ("fields", fields()),
        (
            "rows",
            schema::array(
                schema::object(vec![
                    ("key", schema::string().max(200)),
                    ("values", schema::record(schema::json())),
                ])
                .strict(),
            )
            .max(10_000),
        ),
    ])
    .strict()
}

fn task() -> Schema {
    schema::object(vec![
        ("kind", kind(&["task"])),
        ("title", schema::string().min(1).max(500)),
        ("description", schema::string().max(8_000)),
        (
            "status",
            schema::one_of(&["todo", "in_progress", "blocked", "done", "dropped"]),
        ),
        ("external_url", schema::string().max(2_000).nullable()),
    ])
    .strict()
}

fn observation() -> Schema {
    schema::object(vec![
        ("kind", kind(&["observation"])),
        ("publication", schema::string().min(64).max(64)),
        ("agent", schema::string().max(200).nullable()),
    ])
    .strict()
}

fn receipt() -> Schema {
    schema::object(vec![
        ("kind", kind(&["receipt"])),
        ("message", schema::string()),
        ("agent", schema::string().nullable()),
        ("state", schema::one_of(&["read", "handled"])),
    ])
    .strict()
}

fn claim() -> Schema {
    schema::object(vec![
        ("kind", kind(&["claim"])),
        ("key", schema::string().max(200)),
        ("expires_at", schema::string().datetime(false)),
        ("agent", schema::string().nullable()),
    ])
    .strict()
}

fn invalid(message: impl Into<String>) -> NetError {
    NetError::invalid("shared_payload_invalid", message)
}

fn checked(schema: Schema, value: &Value) -> Result<Value, NetError> {
    schema.parse(Some(value)).map_err(|failure| {
        let error = hub_contracts::ContractError::from(failure);
        NetError::new(error.status, "shared_payload_invalid", error.message)
    })
}

fn kind_of(value: &Value) -> &str {
    value
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// The received value laid out as zod returns it: schema key order and defaults. Strings the schema
/// leaves alone keep their UTF-16 units, and the free-form `values` of a row is taken as received.
fn reshape(original: &JsValue, parsed: &Value) -> JsValue {
    match (original, parsed) {
        (JsValue::Object(_), Value::Object(map)) => JsValue::Object(
            map.iter()
                .map(|(key, item)| {
                    let value = match original.get(key) {
                        Some(found) if key == "values" => found.clone(),
                        Some(found) => reshape(found, item),
                        None => JsValue::Bool(item.as_bool().unwrap_or_default()),
                    };
                    (key.as_str().into(), value)
                })
                .collect(),
        ),
        (JsValue::Array(items), Value::Array(list)) => JsValue::Array(
            items
                .iter()
                .zip(list)
                .map(|(item, parsed)| reshape(item, parsed))
                .collect(),
        ),
        (JsValue::String(_), Value::String(text)) if original.to_serde() != *parsed => {
            JsValue::String(text.as_str().into())
        }
        _ => original.clone(),
    }
}

/// Validates a payload and returns it as 1.0.1 stores it.
pub fn validate_payload(value: &JsValue) -> Result<JsValue, NetError> {
    let input = value.to_serde();
    let schema = match kind_of(&input) {
        "message" => message(),
        "publication" => publication(),
        "object" => object(),
        "observation" => observation(),
        "receipt" => receipt(),
        "claim" => claim(),
        _ => return Err(invalid("kind: Invalid input")),
    };
    let mut parsed = checked(schema, &input)?;
    if kind_of(&input) == "object" {
        let inner = &input["value"];
        let schema = match kind_of(inner) {
            "collection" => collection(),
            "task" => task(),
            _ => return Err(invalid("value.kind: Invalid input")),
        };
        parsed["value"] = checked(schema, inner)?;
        if let Some(fields) = parsed["value"]["fields"].as_array() {
            let mut keys: Vec<&str> = fields.iter().filter_map(|f| f["key"].as_str()).collect();
            keys.sort_unstable();
            keys.dedup();
            if keys.len() != fields.len() {
                return Err(invalid("value.fields: Campos repetidos"));
            }
        }
    }
    Ok(reshape(value, &parsed))
}
