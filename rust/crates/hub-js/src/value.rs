use serde_json::{Map, Number, Value};
use std::fmt;

/// A JavaScript string: UTF-16 code units, lone surrogates included.
#[derive(Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JsString(Vec<u16>);

impl JsString {
    pub fn from_units(units: Vec<u16>) -> Self {
        Self(units)
    }

    pub fn units(&self) -> &[u16] {
        &self.0
    }

    /// UTF-8 form as Node writes it: each lone surrogate becomes U+FFFD.
    pub fn to_string_lossy(&self) -> String {
        String::from_utf16_lossy(&self.0)
    }

    /// `None` when the string holds a lone surrogate.
    pub fn to_utf8(&self) -> Option<String> {
        String::from_utf16(&self.0).ok()
    }
}

impl From<&str> for JsString {
    fn from(text: &str) -> Self {
        Self(text.encode_utf16().collect())
    }
}

impl fmt::Debug for JsString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.to_string_lossy(), f)
    }
}

/// A value produced by `JSON.parse`. Objects keep first-insertion order with unique keys.
#[derive(Clone, Debug, PartialEq)]
pub enum JsValue {
    Null,
    Bool(bool),
    Number(f64),
    String(JsString),
    Array(Vec<JsValue>),
    Object(Vec<(JsString, JsValue)>),
}

impl JsValue {
    /// Own property of an object; `None` for other values.
    pub fn get(&self, key: &str) -> Option<&JsValue> {
        let Self::Object(entries) = self else {
            return None;
        };
        entries
            .iter()
            .find(|(name, _)| name.units().iter().copied().eq(key.encode_utf16()))
            .map(|(_, value)| value)
    }

    pub fn as_str_units(&self) -> Option<&JsString> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// Conversion to `serde_json`. It differs from the source value in this:
    ///
    /// - A lone surrogate becomes U+FFFD; keys that then collide keep the first position and the
    ///   last value.
    /// - `-0` becomes `0`.
    /// - NaN, which `parse` never produces, becomes `null`.
    ///
    /// An infinity stays a number (`1e400`, `-1e400`) so that validators reject it as such.
    /// Writing the result with `serde_json` keeps that literal; `JSON.stringify` output comes from
    /// [`crate::stringify`].
    pub fn to_serde(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(flag) => Value::Bool(*flag),
            Self::Number(x) => {
                let literal = if x.is_infinite() {
                    String::from(if *x > 0.0 { "1e400" } else { "-1e400" })
                } else {
                    crate::format_number(*x)
                };
                literal.parse::<Number>().map_or(Value::Null, Value::Number)
            }
            Self::String(text) => Value::String(text.to_string_lossy()),
            Self::Array(items) => Value::Array(items.iter().map(Self::to_serde).collect()),
            Self::Object(entries) => Value::Object(
                entries
                    .iter()
                    .map(|(key, value)| (key.to_string_lossy(), value.to_serde()))
                    .collect::<Map<_, _>>(),
            ),
        }
    }
}

impl From<&Value> for JsValue {
    fn from(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(flag) => Self::Bool(*flag),
            // With `arbitrary_precision` the text is kept; overflow becomes infinity as in V8.
            Value::Number(n) => Self::Number(n.to_string().parse().unwrap_or(f64::NAN)),
            Value::String(text) => Self::String(text.as_str().into()),
            Value::Array(items) => Self::Array(items.iter().map(Self::from).collect()),
            Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(key, value)| (key.as_str().into(), Self::from(value)))
                    .collect(),
            ),
        }
    }
}
