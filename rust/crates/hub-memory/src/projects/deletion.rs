//! Deletion of an entity with everything that only existed because of it.

use hub_contracts::error::check;
use hub_store::Transaction;

use crate::error::Result;
use crate::module::Reply;
use crate::projects::entities::check_id;
use crate::projects::sources::is_original;
use crate::sql::{exists, one, texts};

/// What the other modules do when an entity goes away.
pub trait Farewell: Send + Sync {
    /// Before the transaction: lets the work on the entity finish.
    fn before(&self, entity: &str) -> Reply<'_, ()>;
    /// Within the transaction that deletes a project.
    fn release(&self, sql: &Transaction<'_>, project: &str) -> Result<()>;
}

/// Deletes the rows and returns the names of the originals nobody else uses.
pub fn delete(sql: &Transaction<'_>, entity: &str, others: &dyn Farewell) -> Result<Vec<String>> {
    check_id(entity)?;
    let own = [entity.into()];
    let before = one(sql, "SELECT * FROM entities WHERE id=$1", &own)?;
    check(before.is_some(), "Entidad inexistente", 404)?;
    let kind = before.as_ref().and_then(|row| row.text("kind"));
    if kind == Some("project") {
        others.release(sql, entity)?;
    }
    // A fact that loses part of its evidence goes too: what stays would not be backed.
    sql.query(
        "DELETE FROM entities WHERE kind='fact' AND id IN(SELECT ev.entity_id FROM evidence ev \
         JOIN fragments f ON f.id=ev.fragment_id JOIN versions v ON v.id=f.version_id JOIN sources \
         s ON s.id=v.source_id WHERE s.entity_id=$1)",
        &own,
    )?;
    sql.query(
        "DELETE FROM collection_records WHERE id IN(SELECT re.record_id FROM record_evidence re \
         JOIN fragments f ON f.id=re.fragment_id JOIN versions v ON v.id=f.version_id JOIN sources \
         s ON s.id=v.source_id WHERE s.entity_id=$1)",
        &own,
    )?;
    let originals = sql.query(
        "SELECT v.original_path FROM versions v JOIN sources s ON s.id=v.source_id WHERE \
         s.entity_id=$1",
        &own,
    )?;
    // The proposals name people inside their data, where no cascade reaches them.
    if kind == Some("person") {
        sql.query(
            "DELETE FROM entities WHERE kind='fact' AND ((data->>'category'='person_duplicate' AND \
             $1 IN (data->>'from_id',data->>'into_id')) OR (data->>'category'='identity_match' AND \
             data->>'speaker_id'=$1))",
            &own,
        )?;
    }
    sql.query("DELETE FROM entities WHERE id=$1", &own)?;
    sql.query(
        "UPDATE entities SET data=json_remove(data,'$.company_id') WHERE data->>'company_id'=$1",
        &own,
    )?;
    sql.query("DELETE FROM changes WHERE entity_id=$1", &own)?;
    let mut unused = Vec::new();
    for name in texts(&originals, "original_path") {
        let query = "SELECT id FROM versions WHERE original_path=$1 LIMIT 1";
        if !exists(sql, query, &[name.as_str().into()])? && is_original(&name) {
            unused.push(name);
        }
    }
    Ok(unused)
}
