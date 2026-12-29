//! Reading and editing `JsValue` as the TypeScript of 1.0.1 does with plain objects.

use hub_js::{JsString, JsValue};

pub(crate) fn string(value: &str) -> JsValue {
    JsValue::String(value.into())
}

pub(crate) fn object<const N: usize>(entries: [(&str, JsValue); N]) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

/// The property when it is a string.
pub(crate) fn get_str(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .map(JsString::to_string_lossy)
}

/// `Boolean(value)` of an optional property.
pub(crate) fn truthy(value: Option<&JsValue>) -> bool {
    match value {
        None | Some(JsValue::Null) => false,
        Some(JsValue::Bool(flag)) => *flag,
        Some(JsValue::Number(number)) => *number != 0.0 && !number.is_nan(),
        Some(JsValue::String(text)) => !text.units().is_empty(),
        Some(JsValue::Array(_) | JsValue::Object(_)) => true,
    }
}

/// Assigns a property; an existing key keeps its position. Anything but an object is left alone.
pub(crate) fn set(target: &mut JsValue, key: &str, value: JsValue) {
    if let JsValue::Object(entries) = target {
        let key = JsString::from(key);
        match entries.iter_mut().find(|(name, _)| *name == key) {
            Some(entry) => entry.1 = value,
            None => entries.push((key, value)),
        }
    }
}

pub(crate) fn remove(target: &mut JsValue, key: &str) {
    if let JsValue::Object(entries) = target {
        let key = JsString::from(key);
        entries.retain(|(name, _)| *name != key);
    }
}
