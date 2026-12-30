//! Values between the memory database and the operations.

use hub_contracts::ContractError;
use hub_contracts::memory::ID;
use hub_js::JsValue;
use hub_store::{Error, Param, Row};
use serde_json::Value;

/// What the routes answer to a failure of the database. MCP hides these texts behind its own.
pub fn failure(error: Error) -> ContractError {
    const CODES: [&str; 3] = [
        "restart_required",
        "database_admission_closed",
        "restore_diagnostics_busy",
    ];
    match error.code() {
        Some(code) if error.status() == 503 && CODES.contains(&code.as_str()) => {
            ContractError::coded(503, code.as_str(), &code)
        }
        _ => ContractError::internal(),
    }
}

/// `bindValue` of an argument that was not validated.
pub fn param(value: Option<&JsValue>) -> Param {
    match value {
        None | Some(JsValue::Null) => Param::Null,
        Some(JsValue::Bool(flag)) => Param::Bool(*flag),
        Some(JsValue::Number(number)) => Param::Number(*number),
        Some(JsValue::String(text)) => Param::Text(text.to_string_lossy()),
        Some(other) => Param::Json(other.clone()),
    }
}

/// A list for `json_each`.
pub fn list<T: AsRef<str>>(items: impl IntoIterator<Item = T>) -> Param {
    let item = |item: T| JsValue::String(item.as_ref().into());
    Param::Json(JsValue::Array(items.into_iter().map(item).collect()))
}

/// The text of `name`, empty when it is null.
pub fn text(row: &Row, name: &str) -> String {
    row.text(name).unwrap_or_default().to_owned()
}

/// Truth value of JavaScript.
pub fn truthy(value: Option<&JsValue>) -> bool {
    match value {
        None | Some(JsValue::Null) => false,
        Some(JsValue::Bool(flag)) => *flag,
        Some(JsValue::Number(number)) => *number != 0.0 && !number.is_nan(),
        Some(JsValue::String(text)) => !text.units().is_empty(),
        Some(JsValue::Array(_) | JsValue::Object(_)) => true,
    }
}

/// `value` when it is a string.
pub fn string(value: Option<&JsValue>) -> Option<String> {
    Some(value?.as_str_units()?.to_string_lossy())
}

pub fn is_id(value: &str) -> bool {
    ID.parse(Some(&Value::String(value.to_owned()))).is_ok()
}
