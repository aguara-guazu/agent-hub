//! Fragments as quotes, and the versions they come from.

use hub_contracts::error::check;
use hub_js::JsValue;
use hub_store::Transaction;

use crate::Scope;
use crate::data::{Data, object, string};
use crate::error::Result;
use crate::sql::{flag, json, jsons, one, param};

/// A fragment with its link in the interface and, for a file, where to get it.
pub fn citation(row: &JsValue) -> Data {
    let mut quote = Data::new(Some(row));
    let part = |key: &str| string(row.get(key)).unwrap_or_default();
    let version = part("version_id");
    let metadata = Data::new(row.get("metadata"));
    if metadata.truthy("attachment") {
        let mut attachment = Data::new(metadata.get("attachment"));
        attachment.set("download_url", format!("/api/memory/files/{version}"));
        quote.put("attachment".into(), attachment.into_value());
        let mut position = Data::default();
        let offset = row.get("offset_ms").cloned();
        position.put("offset_ms".into(), offset.unwrap_or(JsValue::Null));
        for key in ["end_offset_ms", "page", "region"] {
            if let Some(value) = metadata.get(key) {
                position.put(key.into(), value.clone());
            }
        }
        quote.put("media_position".into(), position.into_value());
    }
    let (entity, id) = (part("entity_id"), part("id"));
    let url = format!("/#/memory/entities/{entity}?version={version}&fragment={id}");
    quote.set("local_url", url);
    quote
}

/// A fragment with its neighbours in the same version.
pub fn evidence(sql: &Transaction<'_>, fragment: &str, scope: &Scope) -> Result<JsValue> {
    let query = format!(
        "SELECT f.*,s.entity_id,s.url,s.current_version_id,e.title FROM fragments f JOIN versions v \
         ON v.id=f.version_id JOIN sources s ON s.id=v.source_id JOIN entities e ON \
         e.id=s.entity_id WHERE f.id=$1 AND {} AND {}",
        scope.fragment("f.id"),
        scope.entity("e.id")
    );
    let row = one(sql, &query, &[fragment.into()])?;
    check(row.is_some(), "Evidencia inexistente", 404)?;
    let row = row.as_ref().map(json).transpose()?.unwrap_or(JsValue::Null);
    let ordinal = match row.get("ordinal") {
        Some(JsValue::Number(ordinal)) => *ordinal,
        _ => 0.0,
    };
    let query = format!(
        "SELECT f.*,p.title AS speaker_name FROM fragments f LEFT JOIN entities p ON \
         p.id=f.speaker_id WHERE version_id=$1 AND {} AND ordinal BETWEEN $2 AND $3 ORDER BY \
         ordinal",
        scope.fragment("f.id")
    );
    let around = [
        param(row.get("version_id")),
        (ordinal - 2.0).into(),
        (ordinal + 2.0).into(),
    ];
    let context = jsons(&sql.query(&query, &around)?)?;
    let mut quote = citation(&row);
    let current = row.get("current_version_id") == row.get("version_id");
    quote.set("current", current);
    quote.put("context".into(), context);
    Ok(quote.into_value())
}

/// A version with hidden fragments only shows that it exists.
pub fn versions(
    sql: &Transaction<'_>,
    entity: &str,
    limit: i64,
    offset: i64,
    scope: &Scope,
) -> Result<JsValue> {
    let query = format!(
        "SELECT v.*,{} AS \"mixed:bool\" FROM versions v JOIN sources s ON s.id=v.source_id WHERE \
         s.entity_id=$1 ORDER BY v.created_at DESC LIMIT $2 OFFSET $3",
        scope.hides_part_of("v.id")
    );
    let page = [entity.into(), (limit as f64).into(), (offset as f64).into()];
    let version = |row: &hub_store::Row| {
        let version = json(row)?;
        if flag(row, "mixed") {
            let part = |key: &str| version.get(key).cloned().unwrap_or(JsValue::Null);
            return Ok(object([
                ("id", part("id")),
                ("source_id", part("source_id")),
                ("created_at", part("created_at")),
                ("metadata", object([])),
            ]));
        }
        let JsValue::Object(mut entries) = version else {
            return Ok(version);
        };
        entries.retain(|(key, _)| *key != "mixed".into());
        Ok(JsValue::Object(entries))
    };
    let rows = sql.query(&query, &page)?;
    Ok(JsValue::Array(
        rows.iter().map(version).collect::<Result<_>>()?,
    ))
}
