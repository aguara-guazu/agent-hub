use crate::{JsString, JsValue, locale_compare};
use std::fmt::Write as _;

/// Key order of the canonical serializers of 1.0.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOrder {
    /// `a.localeCompare(b)` in Spanish, whatever the computer uses: memory hashes, snapshot signatures,
    /// gateway session ids and `canonicalJson` of the shared package.
    Locale,
    /// Default `Array.prototype.sort`: hub-to-hub signatures and decision digests.
    CodeUnits,
}

/// `Number.prototype.toString`.
pub fn format_number(x: f64) -> String {
    ryu_js::Buffer::new().format(x).to_owned()
}

/// `JSON.stringify`, with the property order of ordinary objects: array indexes first.
pub fn stringify(value: &JsValue) -> String {
    let mut out = String::new();
    write_value(value, None, &mut out);
    out
}

/// The hand-written canonical serializers: every object emits its keys sorted by `order`.
pub fn canonical(value: &JsValue, order: KeyOrder) -> String {
    let mut out = String::new();
    write_value(value, Some(order), &mut out);
    out
}

/// `JSON.stringify(value, null, 2)`.
pub fn pretty(value: &JsValue) -> String {
    let mut out = String::new();
    write_indented(value, 0, &mut out);
    out
}

fn write_indented(value: &JsValue, depth: usize, out: &mut String) {
    let (open, close, empty) = match value {
        JsValue::Array(items) => ('[', ']', items.is_empty()),
        JsValue::Object(entries) => ('{', '}', entries.is_empty()),
        scalar => return write_value(scalar, None, out),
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
                    write_indented(item, depth + 1, out);
                }
            }
            JsValue::Object(entries) => {
                for (key, item) in ordered(entries, None) {
                    line(out);
                    write_string(key, out);
                    out.push_str(": ");
                    write_indented(item, depth + 1, out);
                }
            }
            _ => {}
        }
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    }
    out.push(close);
}

fn array_index(key: &JsString) -> Option<u32> {
    let units = key.units();
    if units.is_empty() || units.len() > 10 || (units.len() > 1 && units[0] == u16::from(b'0')) {
        return None;
    }
    let number = units.iter().try_fold(0u64, |acc, &unit| {
        let digit = unit.checked_sub(u16::from(b'0')).filter(|d| *d < 10)?;
        Some(acc * 10 + u64::from(digit))
    })?;
    u32::try_from(number).ok().filter(|n| *n != u32::MAX)
}

fn ordered(entries: &[(JsString, JsValue)], order: Option<KeyOrder>) -> Vec<&(JsString, JsValue)> {
    let mut sorted: Vec<_> = entries.iter().collect();
    match order {
        None => sorted.sort_by_key(|(key, _)| array_index(key).map_or((1, 0), |n| (0, n))),
        Some(KeyOrder::CodeUnits) => sorted.sort_by(|a, b| a.0.cmp(&b.0)),
        Some(KeyOrder::Locale) => {
            sorted.sort_by(|a, b| locale_compare(&a.0.to_string_lossy(), &b.0.to_string_lossy()));
        }
    }
    sorted
}

fn write_string(text: &JsString, out: &mut String) {
    out.push('"');
    for unit in char::decode_utf16(text.units().iter().copied()) {
        match unit {
            Ok('"') => out.push_str("\\\""),
            Ok('\\') => out.push_str("\\\\"),
            Ok('\u{8}') => out.push_str("\\b"),
            Ok('\t') => out.push_str("\\t"),
            Ok('\n') => out.push_str("\\n"),
            Ok('\u{c}') => out.push_str("\\f"),
            Ok('\r') => out.push_str("\\r"),
            Ok(c) if c < ' ' => push_escape(u32::from(c), out),
            Ok(c) => out.push(c),
            Err(lone) => push_escape(u32::from(lone.unpaired_surrogate()), out),
        }
    }
    out.push('"');
}

fn push_escape(code: u32, out: &mut String) {
    // Writing into a `String` cannot fail.
    let _ = write!(out, "\\u{code:04x}");
}

fn write_value(value: &JsValue, order: Option<KeyOrder>, out: &mut String) {
    match value {
        JsValue::Null => out.push_str("null"),
        JsValue::Bool(true) => out.push_str("true"),
        JsValue::Bool(false) => out.push_str("false"),
        JsValue::Number(x) if x.is_finite() => out.push_str(&format_number(*x)),
        JsValue::Number(_) => out.push_str("null"),
        JsValue::String(text) => write_string(text, out),
        JsValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(item, order, out);
            }
            out.push(']');
        }
        JsValue::Object(entries) => {
            out.push('{');
            for (i, (key, item)) in ordered(entries, order).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_value(item, order, out);
            }
            out.push('}');
        }
    }
}
