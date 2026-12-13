import { NATIVE_EMBEDDING_MODEL } from '../embedding-model.js'
import type { MemoryStore } from '../store.js'
import { vector as toVector } from '../database.js'
import type { MemoryAI } from '../ai.js'
import type { AIConfig } from '../config.js'

const eligible = `e.data->>'memory_state' IS NOT 'archived' AND e.data->>'merged_into' IS NULL`
const pending = `${eligible} AND NOT EXISTS(SELECT 1 FROM entity_embeddings emb
  WHERE emb.entity_id=e.id AND emb.model=$1 AND emb.content_hash=md5(memory_entity_text(e.title,e.data)))`

// Triggers record writes as hints. A process/model change performs one reconciliation; after that,
// discovery reads only the dirty hints instead of hashing the whole memory.
let reconciledModel: string | null = null

async function reconcile(store: MemoryStore, model: string) {
  await store.db.query(`INSERT INTO entity_index_dirty(entity_id)
    SELECT e.id FROM entities e WHERE ${pending}
    ON CONFLICT(entity_id) DO NOTHING`, [model])
  await store.db.query(`INSERT INTO version_index_dirty(version_id)
    SELECT DISTINCT s.current_version_id FROM sources s
    WHERE s.status='active' AND s.current_version_id IS NOT NULL
      AND EXISTS(SELECT 1 FROM fragments f WHERE f.version_id=s.current_version_id AND NOT EXISTS(
        SELECT 1 FROM embeddings emb WHERE emb.fragment_id=f.id AND emb.model=$1))
    ON CONFLICT(version_id) DO NOTHING`, [model])
}

async function discardIndexedEntityHints(store: MemoryStore, model: string) {
  await store.db.query(`DELETE FROM entity_index_dirty WHERE NOT EXISTS(
    SELECT 1 FROM entities e WHERE e.id=entity_index_dirty.entity_id AND ${eligible}
      AND NOT EXISTS(SELECT 1 FROM entity_embeddings emb WHERE emb.entity_id=e.id AND emb.model=$1
        AND emb.content_hash=md5(memory_entity_text(e.title,e.data))))`, [model])
}

async function discardIndexedVersionHints(store: MemoryStore, model: string) {
  await store.db.query(`DELETE FROM version_index_dirty WHERE NOT EXISTS(
    SELECT 1 FROM sources s WHERE s.current_version_id=version_index_dirty.version_id AND s.status='active')`, [])
  await store.db.query(`DELETE FROM version_index_dirty WHERE NOT EXISTS(
    SELECT 1 FROM fragments f WHERE f.version_id=version_index_dirty.version_id
      AND NOT EXISTS(SELECT 1 FROM embeddings emb WHERE emb.fragment_id=f.id AND emb.model=$1))`, [model])
}

/** Discovers writes through dirty hints, without a periodic scan of entities, sources or fragments. */
export async function scheduleEntityIndex(store: MemoryStore, config: AIConfig): Promise<number | null> {
  if (!config.embeddings_enabled) return null
  if (reconciledModel !== config.embedding_model) {
    await reconcile(store, config.embedding_model)
    reconciledModel = config.embedding_model
  }
  await discardIndexedEntityHints(store, config.embedding_model)
  await discardIndexedVersionHints(store, config.embedding_model)
  const key = `entity-index:${config.embedding_model}`
  const recent = await store.db.query(`SELECT 1 FROM jobs WHERE dedupe_key=$1 AND
    (state IN ('queued','running','waiting') OR (state IN ('failed','cancelled') AND updated_at>strftime('%Y-%m-%dT%H:%M:%fZ','now','-5 minutes'))) LIMIT 1`, [key])
  if (!recent.length && (await store.db.query(`SELECT 1 FROM entity_index_dirty LIMIT 1`)).length) {
    await store.enqueue('index_entities', {}, key)
  }
  const sources = await store.db.query(`SELECT q.version_id AS id FROM version_index_dirty q
    JOIN sources s ON s.current_version_id=q.version_id AND s.status='active'
    WHERE EXISTS(SELECT 1 FROM fragments f WHERE f.version_id=q.version_id AND NOT EXISTS(
      SELECT 1 FROM embeddings emb WHERE emb.fragment_id=f.id AND emb.model=$1))
      AND NOT EXISTS(SELECT 1 FROM jobs j WHERE j.payload->>'version_id'=q.version_id
        AND (j.state IN ('queued','running','waiting') OR (j.state IN ('failed','cancelled') AND j.updated_at>strftime('%Y-%m-%dT%H:%M:%fZ','now','-5 minutes'))))
    ORDER BY q.changed_at LIMIT 8`, [config.embedding_model])
  for (const source of sources) await store.enqueue('process', { version_id: source.id, index_only: true }, `process:${source.id}`)
  return null
}

export async function indexEntities(store: MemoryStore, ai: MemoryAI, config: AIConfig, signal: AbortSignal,
  progress: (value: Record<string, unknown>) => Promise<void>) {
  if (!config.embeddings_enabled) return { stage: 'complete', embeddings: 0 }
  // Bounded batches let newly arrived transcripts and explicit user work advance through the queue.
  const rows = await store.db.query(`SELECT e.id,substr(memory_entity_text(e.title,e.data),1,6000) AS text,
    md5(memory_entity_text(e.title,e.data)) AS hash FROM entity_index_dirty q JOIN entities e ON e.id=q.entity_id
    WHERE ${eligible} ORDER BY q.changed_at,e.id LIMIT 64`)
  let indexed = 0
  await progress({ source_title: 'Índice de búsqueda local', provider: config.embedding_model === NATIVE_EMBEDDING_MODEL ? 'EmbeddingGemma 2' : 'ollama', model: config.embedding_model, stage: 'embeddings', embedding_total: rows.length })
  for (let offset = 0; offset < rows.length; offset += 8) {
    signal.throwIfAborted()
    const batch = rows.slice(offset, offset + 8), result = await ai.embed(batch.map(r => r.text), signal)
    signal.throwIfAborted()
    await store.db.transaction(async sql => {
      for (const [i, row] of batch.entries()) {
        const vector = result.vectors[i]!
        // An edit/deletion during inference cannot mark the new content as indexed.
        await sql.query(`INSERT INTO entity_embeddings(entity_id,model,dimension,embedding,content_hash)
          SELECT id,$2,$3,$4,$5 FROM entities WHERE id=$1 AND md5(memory_entity_text(title,data))=$5
          ON CONFLICT(entity_id,model) DO UPDATE SET dimension=excluded.dimension,embedding=excluded.embedding,
            content_hash=excluded.content_hash,created_at=now()`, [row.id,result.model,vector.length,toVector(vector),row.hash])
        await sql.query(`DELETE FROM entity_index_dirty WHERE entity_id=$1
          AND EXISTS(SELECT 1 FROM entities e WHERE e.id=$1 AND md5(memory_entity_text(e.title,e.data))=$2)`, [row.id, row.hash])
      }
    })
    indexed += batch.length
    await progress({ embeddings: indexed })
  }
  return { stage: 'complete', embeddings: indexed }
}