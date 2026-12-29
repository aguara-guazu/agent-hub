//! The input schema as a client accepts it (`tool-schema.ts`).

use serde_json::{Map, Value};

fn strings(value: Option<&Value>) -> impl Iterator<Item = &Value> {
    value.and_then(Value::as_array).into_iter().flatten()
}

/// The model API of Kiro rejects unions at the root of a schema. Only the advertised shape is
/// widened; the upstream server still validates the union when the call runs.
pub fn client_tool_schema(schema: &Value, cli_kind: &str) -> Value {
    widened(schema, cli_kind).unwrap_or_else(|| schema.clone())
}

fn widened(schema: &Value, cli_kind: &str) -> Option<Value> {
    if cli_kind != "kiro" {
        return None;
    }
    let root = schema.as_object()?;
    let union = ["oneOf", "anyOf"]
        .into_iter()
        .find(|key| root.get(*key).is_some_and(Value::is_array))?;
    let variants = root.get(union)?.as_array()?;
    let shapes: Vec<&Map<String, Value>> = variants
        .iter()
        .map(|variant| {
            (variant.get("type")?.as_str()? == "object")
                .then(|| variant.get("properties")?.as_object())?
        })
        .collect::<Option<_>>()?;
    let first = variants.first()?;

    let mut properties = root
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut fields: Vec<&String> = Vec::new();
    for key in shapes.iter().flat_map(|shape| shape.keys()) {
        if !fields.contains(&key) {
            fields.push(key);
        }
    }
    for key in fields {
        let mut choices: Vec<(String, &Value)> = Vec::new();
        for choice in shapes.iter().filter_map(|shape| shape.get(key)) {
            let text = choice.to_string();
            if !choices.iter().any(|(known, _)| *known == text) {
                choices.push((text, choice));
            }
        }
        let value = match choices.as_slice() {
            [(_, only)] => (*only).clone(),
            _ => serde_json::json!({
                "anyOf": choices.iter().map(|(_, choice)| (*choice).clone()).collect::<Vec<_>>()
            }),
        };
        properties.insert(key.clone(), value);
    }

    let in_every_variant = |key: &&Value| {
        variants
            .iter()
            .all(|variant| strings(variant.get("required")).any(|item| item == *key))
    };
    let mut required: Vec<Value> = Vec::new();
    for key in
        strings(root.get("required")).chain(strings(first.get("required")).filter(in_every_variant))
    {
        if !required.contains(key) {
            required.push(key.clone());
        }
    }

    let mut result = root.clone();
    result.insert("type".to_owned(), Value::from("object"));
    result.insert("properties".to_owned(), Value::Object(properties));
    result.insert("required".to_owned(), Value::Array(required));
    result.shift_remove(union);
    Some(Value::Object(result))
}
