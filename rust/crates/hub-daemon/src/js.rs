//! The coercions of 1.0.x over parsed JSON.

use hub_js::JsValue;

pub(crate) fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}

pub(crate) fn number(value: u64) -> JsValue {
    JsValue::Number(value as f64)
}

pub(crate) fn object<const N: usize>(entries: [(&str, JsValue); N]) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

/// `String(value)`.
pub(crate) fn coerce(value: &JsValue) -> String {
    match value {
        JsValue::Null => "null".into(),
        JsValue::Bool(found) => found.to_string(),
        JsValue::Number(found) => hub_js::format_number(*found),
        JsValue::String(found) => found.to_string_lossy(),
        JsValue::Array(items) => items
            .iter()
            .map(|item| match item {
                JsValue::Null => String::new(),
                item => coerce(item),
            })
            .collect::<Vec<_>>()
            .join(","),
        JsValue::Object(_) => "[object Object]".into(),
    }
}

/// `String(record[key] ?? '')`.
pub(crate) fn field(record: &JsValue, key: &str) -> String {
    match record.get(key) {
        None | Some(JsValue::Null) => String::new(),
        Some(found) => coerce(found),
    }
}

pub(crate) fn strings(value: Option<&JsValue>) -> Vec<String> {
    match value {
        Some(JsValue::Array(items)) => items.iter().map(coerce).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn set(record: &mut JsValue, key: &str, value: JsValue) {
    let JsValue::Object(entries) = record else {
        return;
    };
    let name = hub_js::JsString::from(key);
    match entries.iter_mut().find(|(existing, _)| *existing == name) {
        Some(entry) => entry.1 = value,
        None => entries.push((name, value)),
    }
}
