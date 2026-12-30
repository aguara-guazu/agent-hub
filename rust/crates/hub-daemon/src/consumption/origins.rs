//! The split of the input of a response among the origins of its characters
//! (`usage-consumption/origins.ts`).

use hub_js::JsValue;

use crate::js::set;

const CHARS_PER_TOKEN: f64 = 4.0;

/// Characters seen per origin since the session start or its last compaction.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Chars(pub Vec<(String, f64)>);

impl Chars {
    pub fn from_value(value: Option<&JsValue>) -> Self {
        let Some(JsValue::Object(entries)) = value else {
            return Self::default();
        };
        Self(
            entries
                .iter()
                .map(|(origin, value)| {
                    let value = match value {
                        JsValue::Number(found) => *found,
                        _ => 0.0,
                    };
                    (origin.to_string_lossy(), value)
                })
                .collect(),
        )
    }

    pub fn to_value(&self) -> JsValue {
        let mut value = JsValue::Object(Vec::new());
        for (origin, chars) in &self.0 {
            set(&mut value, origin, JsValue::Number(*chars));
        }
        value
    }

    pub fn add(&mut self, origin: &str, chars: f64) {
        add(&mut self.0, origin, chars);
    }
}

fn add(entries: &mut Vec<(String, f64)>, origin: &str, value: f64) {
    match entries.iter_mut().find(|(known, _)| known == origin) {
        Some(entry) => entry.1 += value,
        None => entries.push((origin.to_owned(), value)),
    }
}

/// Estimates are scaled down when they exceed the input; the rest of it is `fixed`, and the
/// output goes to `model`. The total is always `input + output`.
pub fn distribute(chars: &Chars, input: f64, output: f64) -> Vec<(String, f64)> {
    let estimated: Vec<(String, f64)> = chars
        .0
        .iter()
        .map(|(origin, chars)| (origin.clone(), chars / CHARS_PER_TOKEN))
        .filter(|(_, value)| *value > 0.0)
        .collect();
    let sum: f64 = estimated.iter().fold(0.0, |sum, (_, value)| sum + value);
    let scale = if sum > 0.0 && sum >= input {
        input / sum
    } else {
        1.0
    };
    let mut result: Vec<(String, f64)> = estimated
        .into_iter()
        .map(|(origin, value)| (origin, value * scale))
        .collect();
    add(&mut result, "fixed", (input - sum).max(0.0));
    add(&mut result, "model", output);
    result
}
