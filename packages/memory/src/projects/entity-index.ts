import { NATIVE_EMBEDDING_MODEL } from "../embedding-model.js"
import type { MemoryStore } from "../store.js"
import { vector as toVector } from "../database.js"
import type { MemoryAI } from "../ai.js"
import type { AIConfig } from "../config.js"
import { MEDIA_EMBEDDING_PENDING, catalogModels } from "../media-embedding.js"

const eligible = `e.data->>'memory_state' IS NOT 'archived' AND e.data->>'merged_into' IS NULL`
const pending = `${eligible} AND NOT EXISTS(SELECT 1 FROM entity_embeddings emb
  WHERE emb.entity_id=e.id AND emb.model=$1 AND emb.content_hash=md5(memory_entity_text(e.title,e.data)))`
const RECONCILE_BATCH = 250
const INDEX_RETRY_MS = 5 * 60_000

/** Distinct indexed models via index seeks, not a periodic scan of every embedding row. */
export const indexedModels = (table: "embeddings" | "entity_embeddings") => `(WITH RECURSIVE model_list(model) AS (
  SELECT min(model) FROM ${table}
  UNION ALL
  SELECT (SELECT min(e.model) FROM ${table} e WHERE e.model > model_list.model)
  FROM model_list WHERE model_list.model IS NOT NULL
) SELECT model FROM model_list WHERE model IS NOT NULL)`

/** Fan wildcard hints out to every model that has already reconciled or embedded rows. */
async function materializeDirty(store: MemoryStore, model: string) {
  await catalogModels(store, [model])
  const dirty = await store.db.query(`SELECT 1 FROM entity_index_dirty WHERE model='*'
    UNION ALL SELECT 1 FROM version_index_dirty WHERE model='*' LIMIT 1`)
  if (!dirty.length) return
  await store.db.transaction(async sql => {
    await sql.query(`INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at)
      SELECT d.entity_id,m.model,d.generation,d.changed_at FROM entity_index_dirty d
      JOIN (SELECT $1 AS model
      UNION ALL SELECT model FROM index_models WHERE model<>$1) m
      WHERE d.model='*'
      ON CONFLICT(entity_id,model) DO UPDATE SET generation=MAX(entity_index_dirty.generation,excluded.generation),changed_at=excluded.changed_at`, [model])
    await sql.query(`INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
      SELECT d.version_id,m.model,d.generation,d.changed_at FROM version_index_dirty d
      JOIN (SELECT $1 AS model
      UNION ALL SELECT model FROM index_models WHERE model<>$1) m
      WHERE d.model='*'
      ON CONFLICT(version_id,model) DO UPDATE SET generation=MAX(version_index_dirty.generation,excluded.generation),changed_at=excluded.changed_at`, [model])
    await sql.query("DELETE FROM entity_index_dirty WHERE model='*'")
    await sql.query("DELETE FROM version_index_dirty WHERE model='*'")
  })
}

// Triggers record writes as hints. A model's first reconciliation is persisted; after that,
// discovery reads only the hints instead of hashing the whole memory on every start.
/** One-time scan for versions that predate the dirty triggers; marked per model after completion. */
async function reconcileVersions(store: MemoryStore, model: string) {
  let versionCursor = ""
  for (;;) {
    const rows = await store.db.query<{ id: string }>(`SELECT DISTINCT s.current_version_id AS id FROM sources s
      WHERE s.current_version_id>$2 AND s.status='active' AND s.current_version_id IS NOT NULL
        AND EXISTS(SELECT 1 FROM fragments f WHERE f.version_id=s.current_version_id
          AND ${MEDIA_EMBEDDING_PENDING}
          AND NOT EXISTS(SELECT 1 FROM embeddings emb WHERE emb.fragment_id=f.id AND emb.model=$1))
      ORDER BY s.current_version_id LIMIT ${RECONCILE_BATCH}`, [model, versionCursor])
    if (!rows.length) break
    await store.db.query(`INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
      SELECT value,$1,COALESCE((SELECT generation FROM version_index_generation WHERE version_id=value),0),now()
      FROM json_each($2) WHERE true
      ON CONFLICT(version_id,model) DO UPDATE SET generation=MAX(version_index_dirty.generation,excluded.generation),changed_at=excluded.changed_at`,
    [model, JSON.stringify(rows.map(row => row.id))])
    versionCursor = rows.at(-1)!.id
    if (rows.length < RECONCILE_BATCH) break
    await store.db.shrinkMemory()
  }
  await store.db.shrinkMemory()
}

/** Discovers writes through dirty hints, without a periodic scan of entities, sources or fragments. */
export async function scheduleEntityIndex(store: MemoryStore, config: AIConfig): Promise<number | null> {
  if (!config.embeddings_enabled) return null
  await materializeDirty(store, config.embedding_model)
  const needsEntityScan = !(await store.db.query("SELECT 1 FROM entity_index_reconcile WHERE model=$1 LIMIT 1", [config.embedding_model])).length
  const versionsReconciled = await store.db.query("SELECT 1 FROM version_index_reconcile WHERE model=$1 LIMIT 1", [config.embedding_model])
  if (!versionsReconciled.length) {
    await reconcileVersions(store, config.embedding_model)
    await store.db.query("INSERT INTO version_index_reconcile(model) VALUES($1) ON CONFLICT(model) DO NOTHING", [config.embedding_model])
  }
  let retryAt: number | null = null
  const key = `entity-index:${config.embedding_model}`
  const recent = await store.db.query<{ state: string; updated_at: string }>(`SELECT state,updated_at FROM jobs WHERE dedupe_key=$1 AND
    (state IN ('queued','running','waiting') OR (state IN ('failed','cancelled') AND updated_at>strftime('%Y-%m-%dT%H:%M:%fZ','now','-5 minutes'))) LIMIT 1`, [key])
  if (recent.length) {
    if (["failed", "cancelled"].includes(recent[0]!.state)) retryAt = Date.parse(recent[0]!.updated_at) + INDEX_RETRY_MS
  } else if (needsEntityScan || (await store.db.query("SELECT 1 FROM entity_index_dirty WHERE model=$1 LIMIT 1", [config.embedding_model])).length) {
    await store.enqueue("index_entities", {}, key)
  }
  const sources = await store.db.query(`SELECT q.version_id AS id FROM version_index_dirty q
    JOIN sources s ON s.current_version_id=q.version_id AND s.status='active'
    WHERE q.model=$1
      AND EXISTS(SELECT 1 FROM fragments f WHERE f.version_id=q.version_id
        AND ${MEDIA_EMBEDDING_PENDING}
        AND NOT EXISTS(SELECT 1 FROM embeddings emb WHERE emb.fragment_id=f.id AND emb.model=$1))
      AND NOT EXISTS(SELECT 1 FROM jobs j WHERE j.payload->>'version_id'=q.version_id
        AND (j.state IN ('queued','running','waiting') OR (j.state IN ('failed','cancelled') AND j.updated_at>strftime('%Y-%m-%dT%H:%M:%fZ','now','-5 minutes'))))
    ORDER BY q.changed_at LIMIT 8`, [config.embedding_model])
  for (const source of sources) {
    await store.enqueue("process", { version_id: source.id, index_only: true }, `process:${source.id}`)
  }
  const failed = await store.db.query<{ at: string | null }>(`SELECT MIN(j.updated_at) AS at FROM jobs j
    JOIN version_index_dirty q ON q.version_id=j.payload->>'version_id'
    WHERE q.model=$1 AND j.kind='process' AND j.state IN ('failed','cancelled')
      AND j.updated_at>strftime('%Y-%m-%dT%H:%M:%fZ','now','-5 minutes')`, [config.embedding_model])
  if (failed[0]?.at) {
    const at = Date.parse(failed[0].at) + INDEX_RETRY_MS
    retryAt = retryAt === null ? at : Math.min(retryAt, at)
  }
  return retryAt
}

export async function indexEntities(store: MemoryStore, ai: MemoryAI, config: AIConfig, signal: AbortSignal,
  progress: (value: Record<string, unknown>) => Promise<void>) {
  if (!config.embeddings_enabled) return { stage: "complete", embeddings: 0 }
  let indexed = 0
  const processBatch = async (batch: Record<string, any>[]) => {
    signal.throwIfAborted()
    const result = await ai.embed(batch.map(r => r.text), signal)
    signal.throwIfAborted()
    let written = 0
    await store.db.transaction(async sql => {
      for (const [i, row] of batch.entries()) {
        const vector = result.vectors[i]!
        if (result.model !== config.embedding_model) {
          await sql.query(`INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at)
            SELECT id,$2,COALESCE((SELECT generation FROM entity_index_generation WHERE entity_id=id),0),now()
            FROM entities WHERE id=$1
            ON CONFLICT(entity_id,model) DO UPDATE SET generation=MAX(entity_index_dirty.generation,excluded.generation),changed_at=excluded.changed_at`,
          [row.id, config.embedding_model])
          continue
        }
        // An edit/deletion or a model change during inference cannot mark the new content as indexed.
        const current = (await sql.query<{ hash: string; generation: number; eligible: boolean }>(`SELECT md5(memory_entity_text(e.title,e.data)) AS hash,
          COALESCE((SELECT generation FROM entity_index_generation WHERE entity_id=e.id),0) AS generation,
          (${eligible}) AS eligible FROM entities e WHERE e.id=$1`, [row.id]))[0]
        const valid = current && current.eligible && current.hash === row.hash && Number(current.generation) === Number(row.dirty_generation)
        if (valid) {
          await sql.query(`INSERT INTO entity_embeddings(entity_id,model,dimension,embedding,content_hash) VALUES($1,$2,$3,$4,$5)
            ON CONFLICT(entity_id,model) DO UPDATE SET dimension=excluded.dimension,embedding=excluded.embedding,
              content_hash=excluded.content_hash,created_at=now()`, [row.id, result.model, vector.length, toVector(vector), row.hash])
          await sql.query("DELETE FROM entity_index_dirty WHERE entity_id=$1 AND model=$2 AND generation=$3",
            [row.id, result.model, row.dirty_generation])
          written++
        } else if (current) {
          await sql.query(`INSERT INTO entity_index_dirty(entity_id,model,generation,changed_at)
            VALUES($1,$2,$3,now()) ON CONFLICT(entity_id,model) DO UPDATE SET
              generation=MAX(entity_index_dirty.generation,excluded.generation),changed_at=excluded.changed_at`,
          [row.id, config.embedding_model, Number(current.generation)])
        }
      }
      return written
    })
    if (written) await catalogModels(store, [result.model])
    indexed += written
    await progress({ embeddings: indexed })
  }
  const generation = `COALESCE((SELECT generation FROM entity_index_generation WHERE entity_id=e.id),0)`
  const needsEntityScan = !(await store.db.query("SELECT 1 FROM entity_index_reconcile WHERE model=$1 LIMIT 1", [config.embedding_model])).length
  if (needsEntityScan) {
    const pendingRows = await store.db.query(`SELECT e.id,substr(memory_entity_text(e.title,e.data),1,6000) AS text,
      md5(memory_entity_text(e.title,e.data)) AS hash,${generation} AS dirty_generation FROM entities e
      WHERE ${pending} ORDER BY e.updated_at,e.id LIMIT 64`, [config.embedding_model])
    if (!pendingRows.length) {
      await store.db.query("INSERT INTO entity_index_reconcile(model) VALUES($1) ON CONFLICT(model) DO NOTHING", [config.embedding_model])
      return { stage: "complete", embeddings: indexed }
    }
    await progress({ source_title: "Índice de búsqueda local", provider: config.embedding_model === NATIVE_EMBEDDING_MODEL ? "EmbeddingGemma 2" : "ollama",
      model: config.embedding_model, stage: "embeddings", embedding_total: pendingRows.length })
    for (let offset = 0; offset < pendingRows.length; offset += 8) await processBatch(pendingRows.slice(offset, offset + 8))
    return { stage: "complete", embeddings: indexed }
  }
  // Bounded batches let newly arrived transcripts and explicit user work advance through the queue.
  const rows = await store.db.query(`SELECT e.id,substr(memory_entity_text(e.title,e.data),1,6000) AS text,
    md5(memory_entity_text(e.title,e.data)) AS hash,q.generation AS dirty_generation FROM entity_index_dirty q JOIN entities e ON e.id=q.entity_id
    WHERE q.model=$1 AND ${eligible} ORDER BY q.changed_at,e.id LIMIT 64`, [config.embedding_model])
  await progress({ source_title: "Índice de búsqueda local", provider: config.embedding_model === NATIVE_EMBEDDING_MODEL ? "EmbeddingGemma 2" : "ollama",
    model: config.embedding_model, stage: "embeddings", embedding_total: rows.length })
  for (let offset = 0; offset < rows.length; offset += 8) await processBatch(rows.slice(offset, offset + 8))
  return { stage: "complete", embeddings: indexed }
}