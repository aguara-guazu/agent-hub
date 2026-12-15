import { z } from "zod"
import type { Sql } from "../database.js"
import { digest } from "./crypto.js"

// Signed v1 hellos have a strict schema. A reserved v8 UUID is ignored by peers with only v4 projects.
export const POSITIONS_V1 = "b7484ec2-1a7b-8bdf-bae8-f4489fb4a019"
export const positionsSchema = z.array(z.object({
  signer: z.string().max(200), count: z.number().int().positive(), head: z.string().max(128),
  origin_seq: z.number().int().positive().nullable(), hash: z.string().length(64),
}).strict()).max(128)
type Positions = z.infer<typeof positionsSchema>
type Kind = "shared_events" | "interhub_events"

/** Positions are scoped to a project or channel. Equal heads alone cannot rule out a hole in the middle. */
export async function positions(db: Sql, kind: Kind, scope: string): Promise<Positions> {
  const shared = kind === "shared_events"
  const json = shared ? "document" : "envelope"
  const rows = await db.query(`SELECT id,${shared ? "document->>'author'" : "origin_hub_id"} AS signer,
    ${json}->>'origin_seq' AS origin_seq FROM ${kind} WHERE ${shared ? "project_id" : "channel_id"}=$1 ORDER BY signer,id`, [scope])
  const groups = new Map<string, { ids: string[]; seq: number | null }>()
  for (const row of rows) {
    const group = groups.get(row.signer) ?? { ids: [], seq: null }
    group.ids.push(row.id)
    if (Number.isSafeInteger(row.origin_seq) && row.origin_seq > 0) group.seq = Math.max(group.seq ?? 0, row.origin_seq)
    groups.set(row.signer, group)
  }
  return Array.from(groups, ([signer, group]) => ({ signer, count: group.ids.length, head: group.ids.at(-1)!,
    origin_seq: group.seq, hash: digest(group.ids) })).slice(0, 128)
}

export function missing(local: Positions, remote: Positions) {
  return remote.some(position => !local.some(item => item.signer === position.signer && item.hash === position.hash))
}

export async function sequenceReply(db: Sql, kind: Kind, after: number) {
  const [voided] = await db.query("SELECT seq FROM p2p_voided WHERE kind=$1 AND seq=$2", [kind, after + 1])
  return voided ? { voided: voided.seq } : {}
}
