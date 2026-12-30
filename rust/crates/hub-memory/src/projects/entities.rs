//! Entities, whatever their kind.

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_js::JsValue;
use hub_store::Database;

use crate::sql::{failure, is_id, list, string, text};

/// Arguments that name the entity a write works on.
const TARGETS: [&str; 6] = [
    "id",
    "entity_id",
    "project_id",
    "project_ids",
    "from_id",
    "to_id",
];

/// Refuses a write that names an entity merged into another one, even in an operation that checks
/// its arguments with a query of its own.
pub async fn check_targets(db: &Database, raw: Option<&JsValue>) -> Result<(), ContractError> {
    let mut targets: Vec<String> = Vec::new();
    for key in TARGETS {
        let values = match raw.and_then(|raw| raw.get(key)) {
            Some(JsValue::Array(items)) => items.iter().collect(),
            Some(value) => vec![value],
            None => Vec::new(),
        };
        for id in values.into_iter().filter_map(|value| string(Some(value))) {
            if is_id(&id) && !targets.contains(&id) {
                targets.push(id);
            }
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let merged = db
        .query(
            "SELECT id,data->>'merged_into' AS into_id FROM entities WHERE id IN (SELECT value \
             FROM json_each($1)) AND data->>'merged_into' IS NOT NULL LIMIT 1",
            vec![list(&targets)],
        )
        .await
        .map_err(failure)?;
    let Some(row) = merged.first() else {
        return Ok(());
    };
    let (id, into) = (text(row, "id"), text(row, "into_id"));
    let message = format!("La entidad {id} fue unificada; escribe en into_id={into}");
    check(false, &message, 409)
}
