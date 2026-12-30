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

/// Sort key of the property order of ordinary objects: array indexes first.
fn property_rank(key: &JsString) -> (u8, u32) {
    let text = key.to_string_lossy();
    match text.parse::<u32>() {
        Ok(index) if index != u32::MAX && index.to_string() == text => (0, index),
        _ => (1, 0),
    }
}

/// `JSON.stringify(value, null, 2)`.
pub fn pretty(value: &JsValue) -> String {
    let mut out = String::new();
    write(value, 0, &mut out);
    out
}

fn write(value: &JsValue, depth: usize, out: &mut String) {
    let (open, close, empty) = match value {
        JsValue::Array(items) => ('[', ']', items.is_empty()),
        JsValue::Object(entries) => ('{', '}', entries.is_empty()),
        scalar => return out.push_str(&hub_js::stringify(scalar)),
    };
    out.push(open);
    if !empty {
        let indent = "  ".repeat(depth + 1);
        let mut first = true;
        let mut line = |out: &mut String| {
            out.push_str(if first { "\n" } else { ",\n" });
            out.push_str(&indent);
            first = false;
        };
        match value {
            JsValue::Array(items) => {
                for item in items {
                    line(out);
                    write(item, depth + 1, out);
                }
            }
            JsValue::Object(entries) => {
                let mut ordered: Vec<_> = entries.iter().collect();
                ordered.sort_by_key(|(key, _)| property_rank(key));
                for (key, item) in ordered {
                    line(out);
                    out.push_str(&hub_js::stringify(&JsValue::String(key.clone())));
                    out.push_str(": ");
                    write(item, depth + 1, out);
                }
            }
            _ => {}
        }
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    }
    out.push(close);
}
