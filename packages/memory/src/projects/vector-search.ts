import { accelerator } from "./vector-sidecar.js"
import { setImmediate } from "node:timers/promises"
import { queryVector, type MemoryDatabase, type TransactionSql } from "../database.js"

type Corpus = "embeddings" | "entity_embeddings"
type Index = {
  version: string
  model: string
  width: number
  slots: Map<number, number>
  values: Int8Array
  scales: Float32Array
}
type Cache = { entries: Map<Corpus, Index>; timer?: NodeJS.Timeout; building?: boolean }
const caches = new WeakMap<MemoryDatabase, Cache>()
const capacity = 256 * 1024 ** 2
const limit = 200

function quantize(input: Float32Array, target: Int8Array, offset: number) {
  let peak = 0
  for (let j = 0; j < input.length; j++) peak = Math.max(peak, Math.abs(input[j]!))
  if (!Number.isFinite(peak)) throw new Error("invalid_vector")
  const scale = peak / 127 || 1
  for (let j = 0; j < input.length; j++) target[offset + j] = Math.round(input[j]! / scale)
  return scale
}

// Each mutation changes a token in the same transaction. Never use implicit SQLite rowids across VACUUM.
async function indexFor(db: MemoryDatabase, sql: TransactionSql, corpus: Corpus, model: string, width: number) {
  const cache: Cache = caches.get(db) ?? { entries: new Map() }
  caches.set(db, cache)
  clearTimeout(cache.timer)
  cache.timer = setTimeout(() => cache.entries.clear(), 120_000).unref()
  const version = (await sql.query("SELECT token FROM vector_versions WHERE corpus=$1", [corpus]))[0]?.token
  if (!version || !width || width > 16384) return
  const entry = cache.entries.get(corpus)
  if (entry && entry.version === version && entry.model === model && entry.width === width) return entry
  if (cache.building) return
  cache.building = true
  try {
    const params = [model, width]
    const where = "emb.model=$1 AND emb.dimension=$2"
    const size = Number((await sql.query(`SELECT count(*) AS n FROM ${corpus} emb WHERE ${where}`, params))[0]!.n)
    if (size <= limit || size * (width + 4) > capacity) return
    cache.entries.delete(corpus)
    for (const [key, other] of cache.entries) {
      if (size * (width + 4) + other.scales.length * (other.width + 4) > capacity) cache.entries.delete(key)
    }
    const index: Index = { version, model, width, slots: new Map(), values: new Int8Array(size * width), scales: new Float32Array(size) }
    const join = corpus === "embeddings" ? "fragments r ON r.id=emb.fragment_id" : "entities r ON r.id=emb.entity_id"
    const rows = sql.batches<{ rid: number; embedding: Uint8Array }>(
      `SELECT r.rid+0 AS rid,emb.embedding FROM ${corpus} emb JOIN ${join} WHERE ${where}`, params, 512)
    for await (const batch of rows) {
      for (const { rid, embedding } of batch) {
        const slot = index.slots.size
        if (!Number.isSafeInteger(rid) || embedding.byteLength !== width * 4) throw new Error("invalid_embedding")
        const data = embedding.byteOffset % 4 ? Uint8Array.from(embedding) : embedding
        const input = new Float32Array(data.buffer, data.byteOffset, width)
        index.slots.set(rid, slot)
        index.scales[slot] = quantize(input, index.values, slot * width)
      }
    }
    if (index.slots.size !== size) return
    cache.entries.set(corpus, index)
    return index
  } finally { cache.building = false }
}

async function scoreJS(index: Index, query: Int8Array, eligible: Uint32Array) {
  const { values, width, scales } = index
  const scores = new Float32Array(eligible.length)
  for (let i = 0; i < eligible.length; i++) {
    const slot = eligible[i]!, start = slot * width
    let dot = 0
    for (let j = 0; j < width; j++) dot += query[j]! * values[start + j]!
    scores[i] = dot * scales[slot]!
    if ((i & 8191) === 8191) await setImmediate()
  }
  return scores
}

// Keep ties at the cutoff for the exact SQL order. An unselective tie falls back to the full query.
function shortlist(scores: Float32Array, ids: Float64Array) {
  const top: number[] = []
  for (const score of scores) {
    if (top.length === limit && score <= top[limit - 1]!) continue
    let i = top.length
    while (i && top[i - 1]! < score) i--
    top.splice(i, 0, score)
    if (top.length > limit) top.pop()
  }
  const selected: number[] = []
  for (let i = 0; i < scores.length; i++) {
    if (scores[i]! >= top[limit - 1]!) selected.push(ids[i]!)
    if (selected.length > 4 * limit) return
  }
  return selected
}

export async function vectorCandidates(db: MemoryDatabase, sql: TransactionSql, corpus: Corpus,
  query: readonly number[], model: string, scope: string, params: unknown[]) {
  const index = await indexFor(db, sql, corpus, model, query.length)
  if (!index) return
  const slots = new Uint32Array(index.slots.size), ids = new Float64Array(slots.length)
  let count = 0
  for await (const batch of sql.batches<{ rid: number }>(scope, params, 4096)) {
    for (const { rid } of batch) {
      const slot = index.slots.get(rid)
      if (slot === undefined || count >= slots.length) return
      slots[count] = slot
      ids[count++] = rid
    }
  }
  if (count <= limit) return
  const needle = new Int8Array(query.length)
  quantize(queryVector(query).$vector, needle, 0)
  const eligible = slots.subarray(0, count)
  const scores = await accelerator(db).score(corpus === "embeddings" ? 0 : 1, index, needle, eligible)
  if (scores) return shortlist(scores, ids)
  let local = index
  if (!local.values.length) {
    // The child holding the index exited. Rebuild on the same snapshot and rebind every slot.
    caches.get(db)?.entries.delete(corpus)
    const rebuilt = await indexFor(db, sql, corpus, model, query.length)
    if (!rebuilt?.values.length) return
    local = rebuilt
    for (let i = 0; i < count; i++) {
      const slot = local.slots.get(ids[i]!)
      if (slot === undefined) return
      eligible[i] = slot
    }
  }
  return shortlist(await scoreJS(local, needle, eligible), ids)
}
