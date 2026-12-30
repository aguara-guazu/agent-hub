//! What the assistant may send to a model.

use hub_store::Transaction;

use crate::error::Result;
use crate::sql::exists;

/// A conversation can quote older turns, including material whose sharing preference changed.
pub fn history_allows_remote(sql: &Transaction<'_>, project: &str) -> Result<bool> {
    let query = "SELECT 1 WHERE EXISTS(SELECT 1 FROM entities WHERE id=$1 AND data->>'remote_processing' IN (0,'false'))
    OR EXISTS(SELECT 1 FROM entities e JOIN links l ON l.from_id=e.id
    WHERE l.to_id=$1 AND l.type='project' AND (e.data->>'remote_processing' IN (0,'false') OR EXISTS(
      SELECT 1 FROM links d JOIN entities other ON other.id=d.to_id WHERE d.from_id=e.id AND d.type IN ('project','derived_from') AND other.data->>'remote_processing' IN (0,'false'))))
    OR EXISTS(SELECT 1 FROM connectors c,json_each(c.project_ids) p WHERE p.value=$1 AND c.config->>'remote_processing' IN (0,'false'))
    OR EXISTS(SELECT 1 FROM assistant_cases c WHERE c.project_id=$1 AND (c.source->>'remote'=0 OR EXISTS(SELECT 1 FROM json_each(c.evidence) ev WHERE ev.value->>'remote'=0)))
    OR EXISTS(SELECT 1 FROM assistant_messages m,json_each(m.evidence) ev WHERE m.project_id=$1 AND ev.value->>'remote'=0)";
    Ok(!exists(sql, query, &[project.into()])?)
}
