//! Which job may run next to the ones that already run.

use hub_js::{JsValue, parse_date};
use hub_store::{Param, Row, Transaction};

use crate::data::list;
use crate::error::Result;
use crate::module::Job;
use crate::sql::{exists, one, text};

/// They rewrite people, identities or vectors of the whole memory: they start alone and nothing
/// starts next to them. Once one is the oldest of the queue the newer jobs wait, so that it is not
/// postponed forever.
const EXCLUSIVE: [&str; 3] = ["dedupe_people", "google_repair", "tidy_memory"];
/// The imports, which also start next to [`ALONGSIDE`]: mail keeps arriving during a long pass.
/// `google_repair` rewrites the source of Google itself and keeps running alone.
const IMPORTS: [&str; 2] = ["sync", "gmail"];
const ALONGSIDE: [&str; 2] = ["dedupe_people", "tidy_memory"];
/// One at a time: a global pass, or engines that every job shares.
const SINGLE: [&str; 3] = ["index_entities", "media", "recording"];
/// More of them than local engines would only wait in the engines, holding slots of the others.
const MAX_EMBEDDING_ONLY: f64 = 1.0;

/// Parameters: kinds that stay in the queue, the five above and the instant of reference.
const CLAIMABLE: &str = "j.state IN ('queued','waiting') AND j.available_at<=$7
  AND j.kind NOT IN (SELECT value FROM json_each($1))
  AND NOT EXISTS(SELECT 1 FROM jobs r WHERE r.state='running' AND (
    ((r.kind IN (SELECT value FROM json_each($2)) OR j.kind IN (SELECT value FROM json_each($2)))
      AND NOT ((j.kind IN (SELECT value FROM json_each($5)) AND r.kind IN (SELECT value FROM json_each($6)))
        OR (r.kind IN (SELECT value FROM json_each($5)) AND j.kind IN (SELECT value FROM json_each($6)))))
    OR (r.kind=j.kind AND j.kind IN (SELECT value FROM json_each($3)))
    OR (r.payload->>'version_id' IS NOT NULL AND r.payload->>'version_id'=j.payload->>'version_id')
    OR (j.kind IN ('sync','gmail') AND r.kind IN ('sync','gmail') AND r.payload->>'connector_id'=j.payload->>'connector_id'
      AND NOT ((j.kind='gmail' AND r.payload->>'since' IS NOT NULL) OR (r.kind='gmail' AND j.payload->>'since' IS NOT NULL)))))
  AND NOT (COALESCE(j.payload->>'index_only',0) IN (1,'true') AND (SELECT count(*) FROM jobs r WHERE r.state='running'
    AND COALESCE(r.payload->>'index_only',0) IN (1,'true'))>=$4)
  AND NOT EXISTS(SELECT 1 FROM jobs x WHERE x.kind IN (SELECT value FROM json_each($2)) AND x.state IN ('queued','waiting')
    AND x.kind NOT IN (SELECT value FROM json_each($1)) AND x.available_at<=$7 AND x.created_at<j.created_at
    AND NOT (j.kind IN (SELECT value FROM json_each($5)) AND x.kind IN (SELECT value FROM json_each($6)))
    AND NOT EXISTS(SELECT 1 FROM jobs y WHERE y.state IN ('queued','waiting') AND y.kind NOT IN (SELECT value FROM json_each($1)) AND y.available_at<=$7 AND y.created_at<x.created_at))";

/// The update closed the queue. It is read in the same statement that would change a job.
const CLOSED: &str = "EXISTS(SELECT 1 FROM settings g WHERE g.key='update_admission' AND \
                      CAST(g.value->>'until' AS INTEGER)>(CAST(strftime('%s','now') AS \
                      INTEGER)*1000 + CAST(substr(strftime('%f','now'),4) AS INTEGER)))";

fn params(blocked: &[&str], cut: &str) -> Vec<Param> {
    vec![
        list(blocked),
        list(EXCLUSIVE),
        list(SINGLE),
        MAX_EMBEDDING_ONLY.into(),
        list(IMPORTS),
        list(ALONGSIDE),
        cut.into(),
    ]
}

/// Until when an update keeps the queue closed, if it does at `now`.
pub fn closed_until(sql: &Transaction<'_>, now: i64) -> Result<Option<i64>> {
    let row = one(
        sql,
        "SELECT value FROM settings WHERE key='update_admission'",
        &[],
    )?;
    let gate = row.as_ref().map_or(Ok(None), |row| row.json("value"))?;
    Ok(match gate.and_then(|gate| gate.get("until")) {
        Some(JsValue::Number(until)) if *until > now as f64 => Some(*until as i64),
        _ => None,
    })
}

/// Takes the oldest job that can run now for `worker`. The imports go first: they are short, and
/// behind a long queue a new mail would wait for every older source.
pub fn claim(
    sql: &Transaction<'_>,
    worker: &str,
    blocked: &[&str],
    cut: &str,
) -> Result<Option<Job>> {
    let mut params = params(blocked, cut);
    params.push(worker.into());
    let query = format!(
        "UPDATE jobs SET state='running',lease_owner=$8,\
         lease_until=strftime('%Y-%m-%dT%H:%M:%fZ','now','+3 minutes'),attempts=attempts+1,\
         updated_at=now() WHERE NOT {CLOSED} AND id=(SELECT j.id FROM jobs j WHERE {CLAIMABLE} \
         ORDER BY CASE WHEN j.kind IN ('gmail','sync') THEN 0 ELSE 1 END,j.created_at LIMIT 1) \
         RETURNING *"
    );
    one(sql, &query, &params)?.as_ref().map(job).transpose()
}

fn job(row: &Row) -> Result<Job> {
    let number = |name: &str| row.number(name).unwrap_or_default() as u32;
    Ok(Job {
        id: text(row, "id"),
        kind: text(row, "kind"),
        payload: row.json("payload")?.cloned().unwrap_or(JsValue::Null),
        attempts: number("attempts"),
        max_attempts: number("max_attempts"),
    })
}

/// A job of a process that is gone.
pub struct Orphan {
    pub job: Job,
    pub failed: bool,
}

/// Puts back what others than `worker` left running past their lease.
pub fn recover(sql: &Transaction<'_>, worker: &str) -> Result<Vec<Orphan>> {
    let query = format!(
        "UPDATE jobs SET state=CASE WHEN attempts>=max_attempts THEN 'failed' ELSE 'queued' END,\
         error=CASE WHEN attempts>=max_attempts THEN 'El proceso de trabajos se cerró \
         inesperadamente en cada intento de este trabajo' ELSE error END,lease_until=NULL,\
         lease_owner=NULL,available_at=now(),updated_at=now() WHERE state='running' AND \
         lease_until<now() AND lease_owner IS NOT $1 AND NOT {CLOSED} RETURNING *"
    );
    let rows = sql.query(&query, &[worker.into()])?;
    let orphan = |row: &Row| {
        Ok(Orphan {
            job: job(row)?,
            failed: row.text("state") == Some("failed"),
        })
    };
    rows.iter().map(orphan).collect()
}

/// When a job of the queue can be claimed: 0 is now. A job that waits for another one has no
/// instant of its own, because the end of the other wakes the queue.
pub fn next_job_at(
    sql: &Transaction<'_>,
    blocked: &[&str],
    cut: &str,
    now: i64,
) -> Result<Option<i64>> {
    if let Some(until) = closed_until(sql, now)? {
        return Ok(Some(until));
    }
    let query = format!("SELECT 1 FROM jobs j WHERE {CLAIMABLE} LIMIT 1");
    if exists(sql, &query, &params(blocked, cut))? {
        return Ok(Some(0));
    }
    let row = one(
        sql,
        "SELECT MIN(j.available_at) AS at FROM jobs j WHERE j.state IN ('queued','waiting') AND \
         j.available_at>$2 AND j.kind NOT IN (SELECT value FROM json_each($1))",
        &[list(blocked), cut.into()],
    )?;
    Ok(instant(row.as_ref()))
}

/// When the lease of another process expires, even while other jobs keep running.
pub fn next_lease_at(sql: &Transaction<'_>, worker: &str, now: i64) -> Result<Option<i64>> {
    if let Some(until) = closed_until(sql, now)? {
        return Ok(Some(until));
    }
    let row = one(
        sql,
        "SELECT MIN(lease_until) AS at FROM jobs WHERE state='running' AND lease_until IS NOT \
         NULL AND (lease_owner IS NULL OR lease_owner<>$1)",
        &[worker.into()],
    )?;
    Ok(instant(row.as_ref()))
}

fn instant(row: Option<&Row>) -> Option<i64> {
    parse_date(row?.text("at")?)
}
