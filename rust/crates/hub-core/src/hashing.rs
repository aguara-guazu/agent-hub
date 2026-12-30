//! Hashes that identify a definition: they do not change with the order of the keys.

use hub_contracts::core::{canonical_js, sha256};
use hub_js::JsValue;
use hub_memory::data::{hash, js, object};

/// Of what the model reads to decide whether to call a tool and with what. The title is not part.
pub fn definition(name: &str, description: &str, input_schema: &JsValue) -> String {
    hash(&object([
        ("name", js(name)),
        ("description", js(description)),
        ("input_schema", input_schema.clone()),
    ]))
}

/// Of the set of tools of a server, in any order.
pub fn tools(mut definitions: Vec<String>) -> String {
    definitions.sort_unstable();
    definitions.dedup();
    let definitions = definitions.into_iter().map(js).collect();
    sha256(canonical_js(&JsValue::Array(definitions)).as_bytes())
}

/// Of what the agent reads of a skill.
pub fn skill(display_name: &str, description: &str, body: &str) -> String {
    hash(&object([
        ("display_name", js(display_name)),
        ("description", js(description)),
        ("body", js(body)),
    ]))
}
