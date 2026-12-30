//! JSON of the database, with the property order and the UTF-16 text of JavaScript.

use hub_contracts::memory::ID;
use hub_js::{JsString, JsValue, KeyOrder, format_number};
use hub_store::Param;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// An object such as `entities.data`.
#[derive(Clone, Debug, PartialEq)]
pub struct Data(JsValue);

impl Default for Data {
    fn default() -> Self {
        Self(JsValue::Object(Vec::new()))
    }
}

impl Data {
    /// Anything but an object counts as an empty one.
    pub fn new(value: Option<&JsValue>) -> Self {
        match value {
            Some(value @ JsValue::Object(_)) => Self(value.clone()),
            _ => Self::default(),
        }
    }

    pub fn value(&self) -> &JsValue {
        &self.0
    }

    pub fn into_value(self) -> JsValue {
        self.0
    }

    pub fn get(&self, key: &str) -> Option<&JsValue> {
        self.0.get(key)
    }

    /// `data.key ?? undefined`.
    pub fn some(&self, key: &str) -> Option<&JsValue> {
        self.get(key).filter(|value| **value != JsValue::Null)
    }

    pub fn string(&self, key: &str) -> Option<String> {
        string(self.get(key))
    }

    pub fn truthy(&self, key: &str) -> bool {
        truthy(self.get(key))
    }

    /// The strings of a list; empty without one.
    pub fn strings(&self, key: &str) -> Vec<String> {
        match self.get(key) {
            Some(JsValue::Array(items)) => items.iter().filter_map(|i| string(Some(i))).collect(),
            _ => Vec::new(),
        }
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.put(key.into(), JsValue::from(&value.into()));
    }

    /// Replaces in place or adds at the end, as an assignment does.
    pub fn put(&mut self, key: JsString, value: JsValue) {
        let JsValue::Object(entries) = &mut self.0 else {
            return;
        };
        match entries.iter_mut().find(|(name, _)| *name == key) {
            Some((_, old)) => *old = value,
            None => entries.push((key, value)),
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<JsValue> {
        let JsValue::Object(entries) = &mut self.0 else {
            return None;
        };
        let at = entries.iter().position(|(name, _)| *name == key.into())?;
        Some(entries.remove(at).1)
    }

    /// `Object.assign(this, other)`.
    pub fn assign(&mut self, other: &JsValue) {
        let JsValue::Object(entries) = other else {
            return;
        };
        for (key, value) in entries {
            self.put(key.clone(), value.clone());
        }
    }

    pub fn to_map(&self) -> Map<String, Value> {
        match self.0.to_serde() {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }
}

impl From<&Map<String, Value>> for Data {
    fn from(map: &Map<String, Value>) -> Self {
        let entry = |(key, value): (&String, &Value)| (key.as_str().into(), JsValue::from(value));
        Self(JsValue::Object(map.iter().map(entry).collect()))
    }
}

/// An object of literal properties.
pub fn object<const N: usize>(entries: [(&str, JsValue); N]) -> JsValue {
    let entry = |(key, value): (&str, JsValue)| (key.into(), value);
    JsValue::Object(entries.into_iter().map(entry).collect())
}

pub fn js(value: impl Into<Value>) -> JsValue {
    JsValue::from(&value.into())
}

/// Bound as its `JSON.stringify` text.
impl From<&Data> for Param {
    fn from(data: &Data) -> Self {
        Self::Json(data.0.clone())
    }
}

/// A list for `json_each`.
pub fn list<T: AsRef<str>>(items: impl IntoIterator<Item = T>) -> Param {
    let item = |item: T| JsValue::String(item.as_ref().into());
    Param::Json(JsValue::Array(items.into_iter().map(item).collect()))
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

/// `String(value)`.
pub fn to_text(value: &JsValue) -> String {
    match value {
        JsValue::Null => "null".to_owned(),
        JsValue::Bool(flag) => flag.to_string(),
        JsValue::Number(number) => format_number(*number),
        JsValue::String(text) => text.to_string_lossy(),
        JsValue::Array(items) => {
            let item = |item: &JsValue| match item {
                JsValue::Null => String::new(),
                item => to_text(item),
            };
            items.iter().map(item).collect::<Vec<_>>().join(",")
        }
        JsValue::Object(_) => "[object Object]".to_owned(),
    }
}

/// `a === b`, where two objects are never the same one.
pub fn same(a: Option<&JsValue>, b: Option<&JsValue>) -> bool {
    let compound = |value: &JsValue| matches!(value, JsValue::Array(_) | JsValue::Object(_));
    a == b && !a.is_some_and(compound)
}

pub fn is_id(value: &str) -> bool {
    ID.parse(Some(&Value::String(value.to_owned()))).is_ok()
}

/// Keys of versions and proposals: the stored ones were computed over this same text.
pub fn canonical(value: &JsValue) -> String {
    hub_js::canonical(value, KeyOrder::Locale)
}

pub fn hash(value: &JsValue) -> String {
    let digest = Sha256::digest(canonical(value).as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `text.slice(0, units)`.
pub fn head(text: &str, units: usize) -> JsString {
    JsString::from_units(text.encode_utf16().take(units).collect())
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}
