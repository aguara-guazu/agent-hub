import { DatabaseSync } from "node:sqlite"
import { join } from "node:path"
import type { Vault } from "../config.js"
import type { TransactionSql } from "../database.js"

type Log = "shared_events" | "interhub_events"
type Counters = Partial<Record<Log, number>>
export interface SequenceFloor { local_seq?: Counters; shared_events?: number; interhub_events?: number }
interface SequenceEvent { kind: Log; signer: string; at: string; id: string; origin_seq?: number | null }

const logs = ["shared_events", "interhub_events"] as const

/** Outside the restore set. No signer or event identity ever leaves the event database. */
function reservations<T>(directory: string, action: (db: DatabaseSync) => T): T {
  const db = new DatabaseSync(join(directory, "p2p-reservations.sqlite"), { timeout: 5000 })
  try {
    db.exec(`PRAGMA synchronous=FULL;
      CREATE TABLE IF NOT EXISTS floors(kind TEXT PRIMARY KEY,seq INTEGER NOT NULL);
      CREATE TABLE IF NOT EXISTS pending(kind TEXT,seq INTEGER,PRIMARY KEY(kind,seq));
      CREATE TABLE IF NOT EXISTS voided(kind TEXT,seq INTEGER,PRIMARY KEY(kind,seq));`)
    db.exec("BEGIN IMMEDIATE")
    const result = action(db)
    db.exec("COMMIT")
    return result
  } finally { db.close() }
}

function advance(db: DatabaseSync, kind: Log, seq: number) {
  if (!Number.isSafeInteger(seq) || seq < 0) throw new Error("invalid_sequence_floor")
  db.prepare("INSERT INTO floors VALUES(?,?) ON CONFLICT(kind) DO UPDATE SET seq=max(seq,excluded.seq) WHERE seq<excluded.seq").run(kind, seq)
  return Number(db.prepare("SELECT seq FROM floors WHERE kind=?").get(kind)!.seq)
}

export function sequenceFloor(vault: Vault): SequenceFloor {
  const legacy = vault.read<SequenceFloor>("p2p-sequence-floor")?.local_seq
  const local_seq: Counters = {}
  reservations(vault.directory, db => {
    for (const kind of logs) local_seq[kind] = advance(db, kind, legacy?.[kind] ?? 0)
  })
  return { local_seq }
}

/** The main BEGIN IMMEDIATE serializes reservations, detection of aborted writes and allocation. */
export async function prepareSequence(sql: TransactionSql, directory: string, kind: Log, initial = 0) {
  const [row] = await sql.query(`SELECT max(coalesce((SELECT seq FROM sqlite_sequence WHERE name=$1),0),
    coalesce((SELECT max(seq) FROM ${kind}),0),coalesce((SELECT ${kind}_seq FROM p2p_sequence_state WHERE id=1),0)) AS seq`, [kind])
  const { floor, pending } = reservations(directory, db => ({
    floor: advance(db, kind, Math.max(initial, Number(row!.seq))),
    pending: db.prepare("SELECT seq FROM pending WHERE kind=?").all(kind).map(item => Number(item.seq)),
  }))
  for (const seq of pending) {
    if ((await sql.query(`SELECT 1 FROM ${kind} WHERE seq=$1`, [seq])).length) {
      sql.afterCommit(() => {
        reservations(directory, db => { db.prepare("DELETE FROM pending WHERE kind=? AND seq=?").run(kind, seq) })
      })
      continue
    }
    reservations(directory, db => {
      db.prepare("INSERT OR IGNORE INTO voided VALUES(?,?)").run(kind, seq)
      db.prepare("DELETE FROM pending WHERE kind=? AND seq=?").run(kind, seq)
    })
    await sql.query("INSERT OR IGNORE INTO p2p_voided VALUES($1,$2)", [kind, seq])
  }
  if (floor > 0) {
    await sql.query("INSERT INTO sqlite_sequence(name,seq) SELECT $1,$2 WHERE NOT EXISTS(SELECT 1 FROM sqlite_sequence WHERE name=$1)", [kind, floor])
    await sql.query("UPDATE sqlite_sequence SET seq=$2 WHERE name=$1 AND seq<$2", [kind, floor])
    await sql.query(`UPDATE p2p_sequence_state SET ${kind}_seq=$1,updated_at=now() WHERE id=1 AND ${kind}_seq<$1`, [floor])
  }
}

export async function resumeSequences(sql: TransactionSql, vault: Vault) {
  const floor = sequenceFloor(vault)
  for (const kind of logs) {
    await prepareSequence(sql, vault.directory, kind, floor.local_seq?.[kind])
    await sql.query(`DELETE FROM p2p_signer_positions WHERE kind=$1 AND NOT EXISTS(SELECT 1 FROM ${kind} WHERE id=event_id)`, [kind])
  }
  const voided = reservations(vault.directory, db => db.prepare("SELECT kind,seq FROM voided").all())
  if (voided.length) await sql.many("INSERT OR IGNORE INTO p2p_voided VALUES($1,$2)", voided.map(row => [row.kind, row.seq]))
}

export async function recordSequenceFloorFrom(sql: TransactionSql, vault: Vault, event: SequenceEvent) {
  const { kind, signer, at, id } = event
  const [row] = await sql.query(`SELECT seq FROM ${kind} WHERE id=$1`, [id])
  if (!row) throw new Error("missing_sequence_event")
  const seq = Number(row.seq)
  reservations(vault.directory, db => {
    if (advance(db, kind, seq) !== seq) throw new Error("sequence_reused")
    db.prepare("INSERT INTO pending VALUES(?,?)").run(kind, seq)
  })
  sql.afterCommit(() => {
    reservations(vault.directory, db => { db.prepare("DELETE FROM pending WHERE kind=? AND seq=?").run(kind, seq) })
  })
  await sql.query(`UPDATE p2p_sequence_state SET ${kind}_seq=max(${kind}_seq,$1),updated_at=now() WHERE id=1`, [seq])
  await sql.query(`INSERT INTO p2p_signer_positions(signer,kind,origin_seq,at,event_id,updated_at)
    VALUES($1,$2,$3,$4,$5,now()) ON CONFLICT(signer,kind) DO UPDATE SET
    origin_seq=excluded.origin_seq,at=excluded.at,event_id=excluded.event_id,updated_at=excluded.updated_at
    WHERE CASE WHEN origin_seq IS NOT NULL AND excluded.origin_seq IS NOT NULL AND origin_seq<>excluded.origin_seq
    THEN excluded.origin_seq>origin_seq ELSE (excluded.at,excluded.event_id)>(at,event_id) END`,
  [signer, kind, event.origin_seq ?? null, at, id])
}
