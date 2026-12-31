//! What a model wrote, read as the answer that it was asked for.

use std::sync::LazyLock;

use hub_js::JsValue;
use hub_memory::JobFailure;
use hub_memory::ai::{Extracted, Extraction, Usage};
use regress::Regex;

use crate::failure::refused;

static FENCED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::with_flags(r"^```(?:json)?\s*\n([\s\S]*?)\n```$", "i").ok());

/// The JSON of `text`, that can come as a block of Markdown.
pub fn json_in(text: &str) -> Option<JsValue> {
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let fenced = FENCED.as_ref().and_then(|fenced| fenced.find(text));
    let fenced = fenced.and_then(|found| text.get(found.group(1)?));
    hub_js::parse(fenced.unwrap_or(text)).ok()
}

/// The programs are told the schema, and nothing else makes them keep to it.
pub fn fits(value: &JsValue, schema: &JsValue) -> Result<bool, JobFailure> {
    let options = jsonschema::draft202012::options().should_validate_formats(false);
    let validator = options.build(&schema.to_serde());
    let validator = validator.map_err(|error| JobFailure {
        diagnostic: Some(error.to_string()),
        ..JobFailure::default()
    })?;
    Ok(validator.is_valid(&value.to_serde()))
}

/// The answer of a program that writes text.
pub fn extracted(
    label: &str,
    text: &str,
    asked: &Extraction,
    usage: Usage,
) -> Result<Extracted, JobFailure> {
    let unreadable = || refused(502, format!("{label} no devolvió JSON válido."));
    let value = json_in(text).ok_or_else(unreadable)?;
    if !fits(&value, &asked.schema)? {
        let message = format!("La respuesta de {label} no cumple el esquema de extracción.");
        return Err(refused(502, message).into());
    }
    Ok(Extracted {
        answer: value.to_serde(),
        usage,
    })
}

/// An invented text that a model has to read to show that it works.
pub fn proof(system: &str, text: &str) -> Extraction {
    let schema = serde_json::json!({
        "type": "object",
        "properties": { "code": { "type": "string", "enum": ["AGENTHUB_OK"] } },
        "required": ["code"],
        "additionalProperties": false,
    });
    let content = serde_json::json!({ "text": text });
    Extraction {
        system: system.to_owned(),
        content: JsValue::from(&content),
        schema: JsValue::from(&schema),
    }
}
