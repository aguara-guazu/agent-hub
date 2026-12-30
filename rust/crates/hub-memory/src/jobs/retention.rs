//! What stays of the finished jobs.

use hub_store::Transaction;

use crate::error::Result;
use crate::sql::{count, text};

const BATCH: usize = 500;
const DAY: i64 = 86_400_000;

/// Milliseconds until the next batch.
pub fn until_next(done: usize, batch: usize) -> i64 {
    if done == batch { 1_000 } else { DAY }
}

/// Deletes one batch of the jobs that ended a month ago, adding them to the totals. The last sync
/// and the last mail import of each connector stay: the scheduler counts from them.
pub fn retain(sql: &Transaction<'_>) -> Result<i64> {
    let query = format!(
        "DELETE FROM jobs WHERE id IN (
      SELECT j.id FROM jobs j WHERE j.state='completed' AND j.updated_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 days')
      AND (j.kind NOT IN ('sync','gmail') OR (j.kind='sync' AND j.payload->>'since' IS NOT NULL)
        OR EXISTS (SELECT 1 FROM jobs s WHERE s.kind IN ('sync','gmail') AND s.kind=j.kind AND s.payload->>'connector_id'=j.payload->>'connector_id'
          AND (s.kind='gmail' OR s.payload->>'since' IS NULL) AND s.updated_at>j.updated_at))
      ORDER BY j.updated_at LIMIT {BATCH})
      RETURNING kind,CAST(coalesce(progress->>'input_tokens',0) AS INTEGER) AS input_tokens,
        CAST(coalesce(progress->>'output_tokens',0) AS INTEGER) AS output_tokens"
    );
    let jobs = sql.query(&query, &[])?;
    let mut totals: Vec<(String, [f64; 3])> = Vec::new();
    for job in &jobs {
        let kind = text(job, "kind");
        let at = totals.iter().position(|(other, _)| *other == kind);
        let at = at.unwrap_or_else(|| {
            totals.push((kind, [0.0; 3]));
            totals.len() - 1
        });
        let sums = &mut totals[at].1;
        sums[0] += 1.0;
        sums[1] += count(Some(job), "input_tokens");
        sums[2] += count(Some(job), "output_tokens");
    }
    for (kind, [completed, input, output]) in totals {
        sql.query(
            "INSERT INTO job_history(kind,completed,input_tokens,output_tokens) \
             VALUES($1,$2,$3,$4) ON CONFLICT(kind) DO UPDATE SET \
             completed=completed+excluded.completed,input_tokens=input_tokens+excluded.input_tokens,\
             output_tokens=output_tokens+excluded.output_tokens",
            &[kind.into(), completed.into(), input.into(), output.into()],
        )?;
    }
    Ok(until_next(jobs.len(), BATCH))
}
