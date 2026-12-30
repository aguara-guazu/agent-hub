//! Work left for the job queue.

use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};

use crate::data::new_id;
use crate::error::Result;
use crate::sql::one;

/// Adds a job unless one with the same key is waiting or running, and returns the one that stays.
/// Whoever commits the transaction wakes the queue.
pub fn enqueue(sql: &Transaction<'_>, kind: &str, payload: JsValue, key: &str) -> Result<Row> {
    let row = one(
        sql,
        "INSERT INTO jobs(id,kind,payload,dedupe_key) VALUES($1,$2,$3,$4) ON CONFLICT(dedupe_key) \
         WHERE state IN ('queued','running','waiting') DO UPDATE SET \
         dedupe_key=excluded.dedupe_key RETURNING *",
        &[
            new_id().into(),
            kind.into(),
            Param::Json(payload),
            key.into(),
        ],
    )?;
    Ok(row.ok_or_else(|| hub_store::Error::rejected("empty_returning"))?)
}
