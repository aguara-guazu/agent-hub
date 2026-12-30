//! Work on the memory database. Every function that reads or writes takes the transaction it runs
//! in, so that they combine without waiting for anything else.

use std::sync::{Arc, Mutex};

use hub_js::{JsString, JsValue};
use hub_store::{Cell, Database, Param, Row, Transaction};

use crate::error::{Error, Result};

/// Runs `work` in a write transaction, undone when it fails for any reason.
pub async fn write<T: Send + 'static>(
    db: &Database,
    work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (work, refused) = carried(work);
    let done = db.write(work).await;
    settle(done, &refused)
}

/// [`write`] for a thread that may block.
pub fn write_blocking<T: Send + 'static>(
    db: &Database,
    work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (work, refused) = carried(work);
    let done = db.write(work).wait();
    settle(done, &refused)
}

/// Runs `work` over one snapshot of the database.
pub async fn read<T: Send + 'static>(
    db: &Database,
    work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (work, refused) = carried(work);
    let done = db.read(work).await;
    settle(done, &refused)
}

/// [`read`] for a thread that may block.
pub fn read_blocking<T: Send + 'static>(
    db: &Database,
    work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (work, refused) = carried(work);
    let done = db.read(work).wait();
    settle(done, &refused)
}

type Refused = Arc<Mutex<Option<Error>>>;

/// A part of a transaction whose failure undoes only what it wrote.
pub fn savepoint<T>(
    sql: &Transaction<'_>,
    work: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let (work, refused) = carried(work);
    settle(sql.savepoint(work), &refused)
}

/// The database only knows its own errors: the others travel beside it.
fn carried<T, W: FnOnce(&Transaction<'_>) -> Result<T>>(
    work: W,
) -> (
    impl FnOnce(&Transaction<'_>) -> hub_store::Result<T> + use<T, W>,
    Refused,
) {
    let refused = Refused::default();
    let slot = refused.clone();
    let work = move |sql: &Transaction<'_>| {
        work(sql).map_err(|error| match error {
            Error::Store(error) => error,
            refusal => {
                if let Ok(mut slot) = slot.lock() {
                    *slot = Some(refusal);
                }
                hub_store::Error::rejected("refused")
            }
        })
    };
    (work, refused)
}

fn settle<T>(done: hub_store::Result<T>, refused: &Refused) -> Result<T> {
    let refusal = refused.lock().ok().and_then(|mut slot| slot.take());
    done.map_err(|error| refusal.unwrap_or(Error::Store(error)))
}

pub fn one(sql: &Transaction<'_>, query: &str, params: &[Param]) -> Result<Option<Row>> {
    Ok(sql.query(query, params)?.into_iter().next())
}

pub fn exists(sql: &Transaction<'_>, query: &str, params: &[Param]) -> Result<bool> {
    Ok(!sql.query(query, params)?.is_empty())
}

/// `bindValue` of an argument that was not validated.
pub fn param(value: Option<&JsValue>) -> Param {
    match value {
        None | Some(JsValue::Null) => Param::Null,
        Some(JsValue::Bool(flag)) => Param::Bool(*flag),
        Some(JsValue::Number(number)) => Param::Number(*number),
        Some(JsValue::String(text)) => Param::Text(text.to_string_lossy()),
        Some(other) => Param::Json(other.clone()),
    }
}

/// The text of `name`, empty when it is null.
pub fn text(row: &Row, name: &str) -> String {
    row.text(name).unwrap_or_default().to_owned()
}

/// Text column of every row.
pub fn texts(rows: &[Row], name: &str) -> Vec<String> {
    rows.iter().map(|row| text(row, name)).collect()
}

pub fn count(row: Option<&Row>, name: &str) -> f64 {
    row.and_then(|row| row.number(name)).unwrap_or_default()
}

/// Truth value of a column, whether or not it was declared `BOOLEAN`.
pub fn flag(row: &Row, name: &str) -> bool {
    match row.get(name) {
        Some(Cell::Bool(flag)) => *flag,
        Some(Cell::Number(number)) => *number != 0.0,
        Some(Cell::Text(text)) => !text.is_empty(),
        _ => false,
    }
}

/// The row as the routes send it.
pub fn json(row: &Row) -> Result<JsValue> {
    let mut entries: Vec<(JsString, JsValue)> = Vec::with_capacity(row.names().len());
    for (name, cell) in row.names().iter().zip(row.cells()) {
        let value = match cell {
            Cell::Null | Cell::Blob(_) => JsValue::Null,
            Cell::Number(number) => JsValue::Number(*number),
            Cell::Text(text) => JsValue::String(text.as_str().into()),
            Cell::Bool(flag) => JsValue::Bool(*flag),
            Cell::Json(value) => value.clone(),
            Cell::Unreadable(error) => return Err(error.clone().into()),
        };
        entries.push((name.as_str().into(), value));
    }
    Ok(JsValue::Object(entries))
}

pub fn jsons(rows: &[Row]) -> Result<JsValue> {
    Ok(JsValue::Array(
        rows.iter().map(json).collect::<Result<_>>()?,
    ))
}
