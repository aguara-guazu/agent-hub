//! Edits of parsed JSON objects that keep the order of their keys.

use hub_js::{JsString, JsValue};

pub(super) fn text(value: &str) -> JsValue {
    JsValue::String(JsString::from(value))
}

pub(super) fn string(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .map(JsString::to_string_lossy)
}

/// Assigns as a JavaScript property: an existing key keeps its place.
pub(super) fn set(object: &mut JsValue, key: &str, value: JsValue) {
    let JsValue::Object(entries) = object else {
        return;
    };
    let name = JsString::from(key);
    match entries.iter_mut().find(|(existing, _)| *existing == name) {
        Some(entry) => entry.1 = value,
        None => entries.push((name, value)),
    }
}

pub(super) fn remove(object: &mut JsValue, key: &str) {
    if let JsValue::Object(entries) = object {
        let name = JsString::from(key);
        entries.retain(|(existing, _)| *existing != name);
    }
}
