//! Reading of the answers of the providers.

use hub_js::JsValue;

use crate::data::{Data, to_text, truthy};

/// The items of a list, none for any other value.
pub(super) fn items(value: Option<&JsValue>) -> Vec<JsValue> {
    match value {
        Some(JsValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

/// What `??` keeps: present and not null.
pub(super) fn given(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|value| **value != JsValue::Null)
}

/// What `||` keeps.
pub(super) fn filled(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|value| truthy(Some(value)))
}

/// `value ?? null`.
pub(super) fn or_null(value: Option<&JsValue>) -> JsValue {
    given(value).cloned().unwrap_or(JsValue::Null)
}

/// An object without the entries that are absent.
pub(super) fn present<const N: usize>(entries: [(&str, Option<JsValue>); N]) -> JsValue {
    let mut data = Data::default();
    for (key, value) in entries {
        if let Some(value) = value {
            data.put(key.into(), value);
        }
    }
    data.into_value()
}

/// A value inside a template literal.
pub(super) fn shown(value: Option<&JsValue>) -> String {
    value.map_or_else(|| "undefined".to_owned(), to_text)
}
