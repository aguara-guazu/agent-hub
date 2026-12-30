//! Tombstones of the control messages of the hub, which no connector reads or indexes.

use hub_store::{Param, Transaction};

use crate::data::list;
use crate::error::Result;
use crate::sql::exists;

/// Whether any of the references, as `(kind, native_id)`, belongs to a control message. A failed
/// query is an error, so that nothing is imported unclassified. `account` is needed where the ids
/// belong to a mailbox.
pub fn is_excluded_any(
    sql: &Transaction<'_>,
    integration: &str,
    account: Option<&str>,
    refs: &[(&str, &str)],
) -> Result<bool> {
    if refs.is_empty() {
        return Ok(false);
    }
    let keys: Vec<String> = refs
        .iter()
        .map(|(kind, id)| format!("{kind}:{id}"))
        .collect();
    let account = account.map_or(Param::Null, |account| {
        Param::Text(hub_js::lower(account).into_owned())
    });
    exists(
        sql,
        "SELECT 1 AS hit FROM decision_exclusions WHERE integration = $1 AND ($2 IS NULL OR \
         account = $2) AND (kind || ':' || native_id) IN (SELECT value FROM json_each($3)) LIMIT 1",
        &[integration.into(), account, list(&keys)],
    )
}
