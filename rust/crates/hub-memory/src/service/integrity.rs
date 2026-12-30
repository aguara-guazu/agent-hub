//! The check of the whole file that follows a migration, once the hub has nothing else to do.

use std::sync::Arc;
use std::time::{Duration, Instant};

use hub_js::JsValue;
use hub_store::{Error, database_files};

use super::Open;
use crate::cancel::Cancel;
use crate::data::{js, truthy};
use crate::error::Result;
use crate::sql::one;

const FIRST: Duration = Duration::from_secs(120);
const WHILE_BUSY: Duration = Duration::from_secs(5);
/// Counted before each one: a file that brings the process down is not read forever.
const ATTEMPTS: f64 = 3.0;
pub(super) const SETTING: &str = "migration_quick_check_pending";
pub(super) const CODE: &str = "memory_quick_check_failed";

/// Returns when there is nothing left to check.
pub(super) async fn watch(open: Arc<Open>, stopping: Cancel) {
    let mut wait = FIRST;
    while stopping.or(tokio::time::sleep(wait)).await.is_some() {
        match check(&open, &stopping).await {
            Ok(Some(next)) => wait = next,
            // The row stays for the next start.
            Ok(None) | Err(_) => return,
        }
    }
}

/// How long until the next attempt, if there has to be one.
async fn check(open: &Arc<Open>, stopping: &Cancel) -> Result<Option<Duration>> {
    let store = &open.store;
    let query = "SELECT value FROM settings WHERE key=$1";
    let row = store.read(|sql| one(sql, query, &[SETTING.into()])).await?;
    let Some(row) = row else { return Ok(None) };
    let pending = row.json("value")?.cloned().unwrap_or(JsValue::Null);
    if pending.get("state") == Some(&js("failed")) {
        return Ok(None);
    }
    let idle = !open.admission.is_closed() && open.backups.busy(None).await?.work == 0;
    if !idle {
        return Ok(Some(WHILE_BUSY));
    }
    let previous = match pending.get("attempts") {
        Some(JsValue::Number(attempts)) => *attempts,
        _ => 0.0,
    };
    let attempt = previous + 1.0;
    if attempt > ATTEMPTS {
        settle(open, "failed", previous, None).await?;
        return Ok(None);
    }
    settle(open, "claimed", attempt, None).await?;

    let started = Instant::now();
    let (file, cancelled) = (store.context.db.file().to_owned(), stopping.clone());
    let read = move || database_files::quick_check(&file, &|| cancelled.is_cancelled());
    let read = tokio::task::spawn_blocking(read).await;
    let read = read.unwrap_or_else(|_| Err(Error::rejected("worker_lost")));
    if stopping.is_cancelled() {
        settle(open, "pending", previous, None).await?;
        return Ok(None);
    }
    let intact = matches!(&read, Ok(rows) if *rows == ["ok"]);
    let detail = match &read {
        Ok(rows) => rows.join("; "),
        Err(error) => error.to_string(),
    };
    let detail: String = detail.chars().take(500).collect();
    // A check that could not end says nothing about the file.
    let again = read.is_err() && attempt < ATTEMPTS;
    if intact {
        let query = "DELETE FROM settings WHERE key=$1";
        let done = store.context.db.query(query, vec![SETTING.into()]);
        done.await?;
    } else {
        let state = if again { "pending" } else { "failed" };
        settle(open, state, attempt, Some(detail.clone())).await?;
        store.context.signals.changed("memory-status");
    }
    let mut fields = vec![
        ("state", js(if intact { "ok" } else { "failed" })),
        ("result", js(detail)),
        (
            "duration_ms",
            JsValue::Number(started.elapsed().as_millis() as f64),
        ),
    ];
    if !intact {
        fields.extend([("error_code", js(CODE)), ("reason", js("post_migration"))]);
    }
    let log = &store.context.log;
    log.event("database", "quick_check", &fields);
    Ok(again.then_some(FIRST))
}

async fn settle(open: &Open, state: &str, attempts: f64, detail: Option<String>) -> Result<()> {
    let error = truthy(detail.as_ref().map(|text| js(text.as_str())).as_ref()) || state == "failed";
    let query = "UPDATE settings SET value=json_set(json_remove(value,'$.owner','$.started',\
                 '$.claim','$.until'),'$.state',$2,'$.attempts',$3,'$.error',$4,'$.detail',$5) \
                 WHERE key=$1";
    let params = vec![
        SETTING.into(),
        state.into(),
        hub_store::Param::Number(attempts),
        error.then_some(CODE).into(),
        detail.as_deref().into(),
    ];
    open.store.context.db.query(query, params).await?;
    Ok(())
}
