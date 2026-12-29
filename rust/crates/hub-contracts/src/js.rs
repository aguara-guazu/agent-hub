//! JavaScript value semantics the validators depend on.

use hub_js::{JsValue, format_number};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Number, Value};

/// Members of `\s`: the set `String.prototype.trim` removes. It differs from `char::is_whitespace`.
pub(crate) fn is_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// Stands for `xn--` while the `url` crate, which validates Punycode, parses the address.
const PUNYCODE_MARK: &str = "xnzzq";

/// What `new URL` answers. `host` keeps the labels as written; `url` may hold the mark instead.
pub(crate) struct JsUrl {
    pub(crate) url: url::Url,
    pub(crate) host: Option<String>,
}

/// `new URL(text)`: V8 keeps an `xn--` label of an ASCII host even when it is not valid Punycode.
pub(crate) fn url(text: &str) -> Option<JsUrl> {
    if let Ok(url) = url::Url::parse(text) {
        let host = url.host_str().map(str::to_owned);
        return Some(JsUrl { url, host });
    }
    let url = url::Url::parse(&mark_punycode(text)?).ok()?;
    let marked = url.host_str()?;
    // A label converted from Unicode means the host was not ASCII, and then V8 validates every label.
    if marked.contains("xn--") {
        return None;
    }
    let host = marked.replace(PUNYCODE_MARK, "xn--");
    let written = text
        .to_ascii_lowercase()
        .replace(['\t', '\n', '\r'], "")
        .replace("%2d", "-")
        .replace("%2e", ".");
    written.contains(&host).then_some(JsUrl {
        url,
        host: Some(host),
    })
}

/// `text` with every `xn--`, hyphens possibly percent encoded, replaced by the mark; `None` without one.
fn mark_punycode(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let hyphen = |at: usize| {
        let rest = lower.get(at..)?;
        ["-", "%2d"]
            .into_iter()
            .find(|form| rest.starts_with(form))
            .map(str::len)
    };
    let mut marked = String::new();
    let mut copied = 0;
    for (at, _) in lower.match_indices("xn") {
        let Some(first) = hyphen(at + 2) else {
            continue;
        };
        let Some(second) = hyphen(at + 2 + first) else {
            continue;
        };
        marked.push_str(text.get(copied..at)?);
        marked.push_str(PUNYCODE_MARK);
        copied = at + 2 + first + second;
    }
    (copied > 0).then(|| marked + text.get(copied..).unwrap_or_default())
}

/// The double `JSON.parse` would hold; out-of-range literals are infinite.
pub(crate) fn number_value(number: &Number) -> f64 {
    number.to_string().parse().unwrap_or(f64::NAN)
}

/// A finite double as `JSON.parse` followed by `JSON.stringify` would write it.
pub(crate) fn number(value: f64) -> Value {
    JsValue::Number(value).to_serde()
}

/// `serialize_with` for doubles: integral values are written without a fraction, as `JSON.stringify` does.
pub(crate) fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    number(*value).serialize(serializer)
}

pub(crate) fn serialize_option<S: Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value.map(number).serialize(serializer)
}

/// Keeps an explicit `null` apart from an absent field; pair it with `default` and `skip_serializing_if`.
pub(crate) fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn array_index(key: &str) -> Option<u32> {
    let canonical = key == "0"
        || (!key.starts_with('0') && !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()));
    canonical
        .then(|| key.parse().ok())
        .flatten()
        .filter(|index| *index != u32::MAX)
}

/// Own property order: array indices ascending, then the rest in insertion order.
pub(crate) fn entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut indices: Vec<_> = map
        .iter()
        .filter(|(key, _)| array_index(key).is_some())
        .collect();
    if indices.is_empty() {
        return map.iter().collect();
    }
    indices.sort_by_key(|(key, _)| array_index(key));
    indices.extend(map.iter().filter(|(key, _)| array_index(key).is_none()));
    indices
}

/// `Number(text)`.
fn text_number(text: &str) -> f64 {
    let text = trim(text);
    if text.is_empty() {
        return 0.0;
    }
    for (prefixes, radix) in [(["0x", "0X"], 16), (["0o", "0O"], 8), (["0b", "0B"], 2)] {
        if let Some(digits) = prefixes.iter().find_map(|prefix| text.strip_prefix(prefix)) {
            if digits.is_empty() {
                return f64::NAN;
            }
            return digits
                .chars()
                .try_fold(0.0, |total, c| {
                    c.to_digit(radix)
                        .map(|digit| total * f64::from(radix) + f64::from(digit))
                })
                .unwrap_or(f64::NAN);
        }
    }
    match text {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ if text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E')) =>
        {
            text.parse().unwrap_or(f64::NAN)
        }
        _ => f64::NAN,
    }
}

fn primitive_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(n) => format_number(number_value(n)),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(primitive_text)
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `Number(value)`, with `None` standing for `undefined`.
pub(crate) fn coerce_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        Some(Value::Number(n)) => number_value(n),
        Some(Value::String(text)) => text_number(text),
        Some(array @ Value::Array(_)) => text_number(&primitive_text(array)),
        Some(Value::Object(_)) => f64::NAN,
    }
}
