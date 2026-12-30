//! Tombstones of the control messages of the hub, which no connector reads or indexes.

use std::sync::LazyLock;

use hub_store::{Database, Param, Transaction};
use regress::Regex;

use crate::data::list;
use crate::decisions::contract::{DecisionError, Exclusion, ExclusionSink};
use crate::error::Result;
use crate::module::Reply;
use crate::sql::{exists, write};

/// Header of the control messages: a message with it is never ingested, even without its tombstone.
pub const CONTROL_HEADER: &str = "x-agent-hub-control";

static MESSAGE_ID: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"<[^<>\s]{1,998}>").ok());

/// The RFC 5322 identifiers cited in headers such as `In-Reply-To` and `References`, without
/// repeats.
pub fn referenced_message_ids(headers: impl IntoIterator<Item = Option<String>>) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let Some(pattern) = MESSAGE_ID.as_ref() else {
        return ids;
    };
    for header in headers.into_iter().flatten() {
        for found in pattern.find_iter(&header) {
            let id = &header[found.range()];
            if !ids.iter().any(|one| one == id) {
                ids.push(id.to_owned());
            }
        }
    }
    ids
}

/// Tombstones in `decision_exclusions` of the memory database, so that they are part of its copies.
pub struct MemoryExclusionSink {
    pub db: Database,
}

impl ExclusionSink for MemoryExclusionSink {
    fn add(&self, entries: Vec<Exclusion>) -> Reply<'_, (), DecisionError> {
        Box::pin(async move {
            for entry in entries {
                write(&self.db, move |sql| {
                    sql.query(
                        "INSERT INTO decision_exclusions(integration, account, kind, native_id) \
                         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                        &[
                            entry.integration.into(),
                            hub_js::lower(&entry.account).into_owned().into(),
                            entry.kind.into(),
                            entry.native_id.into(),
                        ],
                    )?;
                    Ok(())
                })
                .await?;
            }
            Ok(())
        })
    }
}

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
