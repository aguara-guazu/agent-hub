import type { MemoryDatabase } from "../database.js"

const BATCH = 500

/** Keep scheduler evidence for the last ordinary sync and the last Gmail sync of each connector. */
export async function retainCompletedJobs(db: MemoryDatabase): Promise<number> {
  return db.transaction(async sql => {
    const jobs = await sql.query<{ kind: string; input_tokens: number; output_tokens: number }>(`DELETE FROM jobs WHERE id IN (
      SELECT j.id FROM jobs j WHERE j.state='completed' AND j.updated_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 days')
      AND (j.kind NOT IN ('sync','gmail') OR (j.kind='sync' AND j.payload->>'since' IS NOT NULL)
        OR EXISTS (SELECT 1 FROM jobs s WHERE s.kind IN ('sync','gmail') AND s.kind=j.kind AND s.payload->>'connector_id'=j.payload->>'connector_id'
          AND (s.kind='gmail' OR s.payload->>'since' IS NULL) AND s.updated_at>j.updated_at))
      ORDER BY j.updated_at LIMIT ${BATCH})
      RETURNING kind,CAST(coalesce(progress->>'input_tokens',0) AS INTEGER) AS input_tokens,
        CAST(coalesce(progress->>'output_tokens',0) AS INTEGER) AS output_tokens`)
    const totals = new Map<string, [number, number, number]>()
    for (const job of jobs) {
      const sum = totals.get(job.kind) ?? [0, 0, 0]
      sum[0]++
      sum[1] += job.input_tokens
      sum[2] += job.output_tokens
      totals.set(job.kind, sum)
    }
    for (const [kind, sums] of totals) await sql.query(`INSERT INTO job_history(kind,completed,input_tokens,output_tokens)
      VALUES($1,$2,$3,$4) ON CONFLICT(kind) DO UPDATE SET completed=completed+excluded.completed,
      input_tokens=input_tokens+excluded.input_tokens,output_tokens=output_tokens+excluded.output_tokens`, [kind, ...sums])
    return Date.now() + (jobs.length === BATCH ? 1000 : 86_400_000)
  })
}
