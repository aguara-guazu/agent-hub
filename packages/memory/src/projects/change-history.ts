import { deflateSync, inflateSync } from "node:zlib"
import type { MemoryDatabase } from "../database.js"
import type { SqliteEngine } from "../database-engine.js"

const READ = `SELECT id,CAST(before_value AS BLOB) AS b,CAST(after_value AS BLOB) AS a
  FROM changes WHERE values_z IS NULL AND created_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 days')
  ORDER BY created_at LIMIT 256`
const SAVE = "UPDATE changes SET before_value=NULL,after_value=NULL,values_z=$1,values_version=1 WHERE id=$2 AND values_z IS NULL"
const NULL_LENGTH = 0xffffffff

function pack(row: Record<string, unknown>) {
  const before = row.b as Uint8Array | null, after = row.a as Uint8Array | null
  const header = Buffer.allocUnsafe(8)
  header.writeUInt32BE(before?.length ?? NULL_LENGTH)
  header.writeUInt32BE(after?.length ?? NULL_LENGTH, 4)
  return [deflateSync(Buffer.concat([header, before ?? Buffer.alloc(0), after ?? Buffer.alloc(0)]), { level: 6 }), row.id]
}

export function portableChange(row: Record<string, unknown>) {
  if (row.values_z != null) {
    if (row.values_version !== 1 || !(row.values_z instanceof Uint8Array)) throw new Error("change_format")
    const frame = inflateSync(row.values_z)
    let offset = 8
    const read = (size: number) => {
      if (size === NULL_LENGTH) return null
      const start = offset
      offset += size
      if (offset > frame.length) throw new Error("change_length")
      return JSON.parse(frame.toString("utf8", start, offset))
    }
    row.before_value = read(frame.readUInt32BE(0))
    row.after_value = read(frame.readUInt32BE(4))
    if (offset !== frame.length) throw new Error("change_length")
  }
  delete row.values_z
  delete row.values_version
}

/** The schema is durable before the first batch. The next version stays pending until all batches commit. */
export function compactMigration(engine: SqliteEngine, checkpoint: () => void) {
  for (;;) {
    checkpoint()
    engine.exec("COMMIT")
    engine.exec("BEGIN IMMEDIATE")
    const rows = engine.query(READ)
    if (!rows.length) break
    engine.many(SAVE, rows.map(pack))
  }
}

export async function compactChanges(db: MemoryDatabase) {
  return db.transaction(async sql => {
    const rows = await sql.query(READ)
    if (rows.length) await sql.many(SAVE, rows.map(pack))
    return Date.now() + (rows.length === 256 ? 1000 : 86_400_000)
  })
}
