import { createHash, randomUUID } from "node:crypto"
import { z } from 'zod'
import type { MemoryStore } from '../store.js'
import { vector as toVector } from '../database.js'
import { hash, requireEntity, validateEvidence, validateProjects } from '../store.js'
import { fieldsSchema, parse, check, MemoryError } from '../contracts.js'
import { lenientItems, type MemoryAI } from '../ai.js'
import { usesRemoteExtraction, type AIConfig } from '../config.js'
import { inferIdentities } from './identity-inference.js'
import { extractionHash, inferProject } from './project-inference.js'
import { MEDIA_EMBEDDING_PENDING, catalogModels, hasMediaEmbedding } from "../media-embedding.js"

const factSchema = z.object({ category: z.enum(['summary', 'decision', 'commitment', 'finding', 'risk']),
  text: z.string().min(1).max(3000), evidence_ids: z.array(z.string().uuid()).min(1).max(30),
  project_ids: z.array(z.string().uuid()).max(20).default([]),
}).strict()
const extractionSchema = z.object({ facts: z.array(factSchema).max(50) }).strict()
const ruleResult = z.object({ records: z.array(z.object({ values: z.record(z.string(), z.json()),
  evidence_ids: z.array(z.string().uuid()).min(1).max(30),
}).strict()).max(100) }).strict()

export interface ProcessOptions {
  /** Identifies one run so its retries resume from the last completed batch; forced runs never resume another run's progress. */
  runKey?: string
  /** Only infer the project of a source that has none (backfill), without re-extracting facts. */
  projectsOnly?: boolean
}

const fragmentQuery = `SELECT f.id,f.text,f.speaker_id,f.start_time,f.end_time,f.offset_ms,f.ordinal,f.metadata,
  COALESCE((SELECT json_group_array(fp.project_id ORDER BY fp.project_id) FROM fragment_projects fp WHERE fp.fragment_id=f.id),'[]') AS "project_ids:json",
  p.title AS speaker_name,p.data->>'email' AS speaker_email FROM fragments f LEFT JOIN entities p ON p.id=f.speaker_id WHERE version_id=$1 ORDER BY ordinal`

export async function processVersion(store: MemoryStore, ai: MemoryAI, versionId: string, config: AIConfig,
  progress: (value: Record<string, unknown>) => Promise<void>, signal: AbortSignal, force = false, identityOnly = false, options: ProcessOptions = {}) {
  const source = (await store.db.query(`SELECT s.*,e.title,e.kind,e.data FROM sources s JOIN entities e ON e.id=s.entity_id WHERE s.current_version_id=$1 AND s.status='active'`, [versionId]))[0]
  if (!source) return { skipped: 'historical_version' }
  const indexGeneration = (await store.db.query<{ generation: number }>("SELECT COALESCE((SELECT generation FROM version_index_generation WHERE version_id=$1),0) AS generation", [versionId]))[0]?.generation ?? 0
  let fragments = await store.db.query(fragmentQuery, [versionId])
  const protectedProjects = await store.db.query(`SELECT id FROM entities WHERE kind='project' AND (data->>'remote_processing') IN (0,'false')
    AND (id IN(SELECT to_id FROM links WHERE from_id=$1 AND type='project')
      OR id IN(SELECT fp.project_id FROM fragment_projects fp JOIN fragments f ON f.id=fp.fragment_id WHERE f.version_id=$2))`, [source.entity_id, versionId])
  const allowedRemote = source.data.remote_processing !== false && protectedProjects.length === 0
  await progress({ entity_id: source.entity_id, source_title: source.title, version_id: versionId, provider: config.extraction,
    model: config.extraction_model, total_fragments: fragments.length, stage: 'preparing' })
  let embeddings = 0, extracted = 0, inputTokens = 0, outputTokens = 0, extractionRejected = 0, dedupeNeeded = false
  const extractionAllowed = !!config.extraction_model && config.extraction !== 'disabled' && (!usesRemoteExtraction(config) || (config.remote_processing_enabled && allowedRemote))
  const extractionState = !config.extraction_model || config.extraction === 'disabled' ? 'not_configured' : extractionAllowed ? 'processed' : 'disabled_for_source'
  if (options.projectsOnly) {
    const inferred = extractionAllowed ? await inferProject(store, ai, source, fragments, config, usesRemoteExtraction(config), progress, signal) : { project_inference: extractionState }
    return { stage: 'complete', ...inferred, extraction: extractionState }
  }
  if (config.embeddings_enabled && !identityOnly) {
    // Text changes delete the embedding in the same statement. Recheck the snapshot used for this batch.
    const existing = new Map((await store.db.query(`SELECT emb.fragment_id,md5(f.text) AS content_hash
      FROM embeddings emb JOIN fragments f ON f.id=emb.fragment_id
      WHERE emb.model=$1 AND f.version_id=$2
      AND COALESCE((SELECT generation FROM version_index_generation WHERE version_id=$2),0)=$3`,
    [config.embedding_model, versionId, indexGeneration])).map(row => [row.fragment_id, row.content_hash]))
    const pending = fragments.filter(f => !hasMediaEmbedding(f.metadata?.media_embedding) && (force || existing.get(f.id) !== createHash("md5").update(f.text).digest("hex")))
    let rejected = false
    for (let offset = 0; offset < pending.length; offset += 8) {
      signal.throwIfAborted()
      const batch = pending.slice(offset, offset + 8)
      await progress({ stage: 'embeddings', embeddings, embedding_total: pending.length })
      const result = await ai.embed(batch.map(f => f.text))
      signal.throwIfAborted()
      const written = await store.db.transaction(async sql => {
        const current = (await sql.query<{ current_version_id: string | null; status: string; generation: number }>(`SELECT s.current_version_id,s.status,
          COALESCE((SELECT generation FROM version_index_generation WHERE version_id=s.current_version_id),0) AS generation
          FROM sources s WHERE s.id=$1`, [source.id]))[0]
        let valid = result.model === config.embedding_model && current?.current_version_id === versionId
          && current.status === "active" && Number(current.generation) === Number(indexGeneration)
        if (valid) {
          const rows = await sql.query<{ id: string; text: string; version_id: string }>(`SELECT id,text,version_id FROM fragments
            WHERE id IN (SELECT value FROM json_each($1))`, [JSON.stringify(batch.map(f => f.id))])
          const byId = new Map(rows.map(row => [row.id, row]))
          for (const fragment of batch) {
            const row = byId.get(fragment.id)
            if (!row || row.version_id !== versionId || row.text !== fragment.text) { valid = false; break }
          }
        }
        if (valid) {
          for (const [index, vector] of result.vectors.entries()) await sql.query(`INSERT INTO embeddings(fragment_id,model,dimension,embedding) VALUES($1,$2,$3,$4)
            ON CONFLICT(fragment_id,model) DO UPDATE SET dimension=excluded.dimension,embedding=excluded.embedding,created_at=now()`, [batch[index]!.id, result.model, vector.length, toVector(vector)])
          return batch.length
        }
        if (current?.current_version_id) {
          await sql.query(`INSERT INTO version_index_dirty(version_id,model,generation,changed_at)
            VALUES($1,$2,COALESCE((SELECT generation FROM version_index_generation WHERE version_id=$1),0),now())
            ON CONFLICT(version_id,model) DO UPDATE SET generation=MAX(version_index_dirty.generation,excluded.generation),changed_at=excluded.changed_at`,
          [current.current_version_id, config.embedding_model])
        }
        return 0
      })
      if (written) {
        await catalogModels(store, [result.model])
        embeddings += written
      } else rejected = true
      await progress({ stage: 'embeddings', embeddings, total_fragments: fragments.length })
    }
    if (!rejected) {
      await store.db.query(`DELETE FROM version_index_dirty WHERE version_id=$1 AND model=$2 AND generation=$3
        AND NOT EXISTS(SELECT 1 FROM fragments f WHERE f.version_id=$1
          AND ${MEDIA_EMBEDDING_PENDING}
          AND NOT EXISTS(SELECT 1 FROM embeddings emb WHERE emb.fragment_id=f.id AND emb.model=$2))`,
        [versionId, config.embedding_model, indexGeneration])
    }
  }
  if (extractionAllowed) {
    const identities = await inferIdentities(store, ai, source, usesRemoteExtraction(config), config.extraction_model, async p => {
      await progress({ ...p, ...(typeof p.identity_input_tokens === 'number' ? { input_tokens: inputTokens + p.identity_input_tokens, output_tokens: outputTokens + Number(p.identity_output_tokens ?? 0) } : {}) })
    }, signal, config.identity_auto_merge)
    inputTokens += identities.identity_input_tokens; outputTokens += identities.identity_output_tokens; extracted += identities.identity_suggestions
    dedupeNeeded ||= identities.identity_suggestions > 0 || identities.identity_auto_applied > 0
    await progress({ ...identities, extracted, input_tokens: inputTokens, output_tokens: outputTokens })
  }
  if (identityOnly) {
    if (dedupeNeeded) await store.enqueue('dedupe_people', {}, 'dedupe:people')
    return { stage: 'complete', input_tokens: inputTokens, output_tokens: outputTokens, extracted,
      extraction: extractionAllowed ? 'identities_processed' : extractionState }
  }
  if (extractionAllowed) {
    // Before fact extraction: facts inherit the project of their fragments, so a source assigned here yields project-scoped facts.
    // Project inference is an enrichment: a model that cannot answer it must not cost the source its facts. Its key is not stored, so a later run retries it.
    const inferred = await inferProject(store, ai, source, fragments, config, usesRemoteExtraction(config), progress, signal).catch(error => {
      if (signal.aborted || !(error instanceof MemoryError)) throw error
      return { project_inference: 'failed', project_error: error.message, project_input_tokens: 0, project_output_tokens: 0 }
    })
    inputTokens += inferred.project_input_tokens; outputTokens += inferred.project_output_tokens
    await progress({ ...inferred, input_tokens: inputTokens, output_tokens: outputTokens })
    if (inferred.project_inference === 'auto_assigned') fragments = await store.db.query(fragmentQuery, [versionId])
  }
  const processingKey = `${config.extraction}:${config.extraction_model}:v1:${extractionHash(fragments)}`
  const processed = (await store.db.query(`SELECT metadata->>'extraction_key' AS key,metadata->'extraction_progress' AS "progress:json" FROM versions WHERE id=$1`, [versionId]))[0]
  if (extractionAllowed && (force || processed?.key !== processingKey)) {
    dedupeNeeded = true
    const projects = await store.db.query("SELECT id,title FROM entities WHERE kind='project' AND data->>'merged_into' IS NULL AND ($1=0 OR COALESCE(data->>'remote_processing','true') NOT IN (0,'false')) ORDER BY title LIMIT 500", [usesRemoteExtraction(config)])
    const planned = batches(fragments)
    // A retry of the same run skips batches already committed instead of extracting (and duplicating) them again.
    const progressKey = force ? `${processingKey}:${options.runKey ?? 'forced'}` : processingKey
    const completed = new Set<string>(processed?.progress?.key === progressKey ? processed.progress.batches ?? [] : [])
    let processedFragments = 0
    await progress({ stage: 'extraction', total_batches: planned.length, batch: 0, processed_fragments: 0, resumed_batches: completed.size, extracted, input_tokens: inputTokens, output_tokens: outputTokens })
    for (const [batchNumber, batch] of planned.entries()) {
      signal.throwIfAborted()
      const batchKey = hash(batch.map(f => f.id))
      if (completed.has(batchKey)) { processedFragments += batch.length; continue }
      await progress({ stage: 'extraction', current_batch: batchNumber + 1, request_started_at: new Date().toISOString() })
      let malformed = 0
      const result = await ai.extract('Extract facts and brief summaries. Link projects only on identifying evidence. Proposals are reviewable. Exact evidence IDs; schema categories only.',
        { title: source.title, projects, fragments: batch.map(({ ordinal: _ordinal, ...fragment }) => fragment) }, extractionSchema, raw => raw as z.infer<typeof extractionSchema>)
      signal.throwIfAborted()
      const facts = lenientItems(result.value, 'facts', factSchema, () => { malformed++ })
      inputTokens += result.usage.input_tokens; outputTokens += result.usage.output_tokens; extractionRejected += malformed
      const allowed = new Set(batch.map(f => f.id))
      await store.db.transaction(async sql => {
        for (const fact of facts) {
          // A single hallucinated citation discards that fact, not the whole source.
          if (!fact.evidence_ids.every(e => allowed.has(e))) { extractionRejected++; continue }
          await validateEvidence(sql, fact.evidence_ids); await validateProjects(sql, fact.project_ids, "read")
          const key = hash({ versionId, processingKey, category: fact.category, evidence: [...fact.evidence_ids].sort(), text: fact.text })
          const old = await sql.query("SELECT id FROM entities WHERE kind='fact' AND data->>'dedupe_key'=$1", [key])
          if (old.length) continue
          const factId = randomUUID()
          await sql.query("INSERT INTO entities(id,kind,title,data) VALUES($1,'fact',$2,$3)", [factId, fact.text.slice(0, 180), JSON.stringify({ text: fact.text,
            category: fact.category, review_state: 'pending', dedupe_key: key, source_version: versionId, model: result.usage.model,
            prompt_version: 'v1', occurred_at: source.data.occurred_at ?? null, stale: false })])
          for (const fragmentId of new Set(fact.evidence_ids)) await sql.query('INSERT INTO evidence VALUES($1,$2)', [factId, fragmentId])
          await sql.query("INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'derived_from')", [randomUUID(), factId, source.entity_id])
          // The fact belongs to the projects of its evidence; the model's own associations stay proposals and never reassign fragments.
          await sql.query(`INSERT INTO links(id,from_id,to_id,type,data) SELECT gen_random_uuid(),$1,fp.project_id,'project',json_object('inherited_from',$2)
            FROM (SELECT DISTINCT project_id FROM fragment_projects WHERE fragment_id IN (SELECT value FROM json_each($3))) fp WHERE true ON CONFLICT(from_id,to_id,type) DO NOTHING`, [factId, source.entity_id, fact.evidence_ids])
          for (const project of new Set(fact.project_ids)) await sql.query("INSERT INTO links(id,from_id,to_id,type,data) VALUES($1,$2,$3,'project','{\"proposed\":true}') ON CONFLICT(from_id,to_id,type) DO NOTHING", [randomUUID(), factId, project])
          extracted++
        }
        await sql.query(`UPDATE versions SET metadata=json_set(metadata,'$.extraction_progress',json_object('key',$2,'batches',
          json_insert(COALESCE(CASE WHEN metadata->'extraction_progress'->>'key'=$2 THEN metadata->'extraction_progress'->'batches' END,'[]'),'$[#]',$3))) WHERE id=$1`, [versionId, progressKey, batchKey])
      })
      processedFragments += batch.length
      await progress({ stage: 'extraction', batch: batchNumber + 1, processed_fragments: processedFragments, extracted, extraction_rejected: extractionRejected, embeddings, input_tokens: inputTokens, output_tokens: outputTokens, model: result.usage.model })
    }
    await store.db.query("UPDATE versions SET metadata=json_set(json_remove(metadata,'$.extraction_progress'),'$.extraction_key',$2) WHERE id=$1", [versionId, processingKey])
  }
  if (extractionAllowed) {
    const rules = await store.db.query('SELECT * FROM rules WHERE enabled=1 ORDER BY created_at')
    for (const rule of rules) await runRule(store, ai, rule, versionId, fragments, signal)
  }
  // New speakers or fresh identity results can create duplicates across sources; one queued pass covers every version processed since.
  if (dedupeNeeded) await store.enqueue('dedupe_people', {}, 'dedupe:people')
  return { stage: 'complete', embeddings, extracted, extraction_rejected: extractionRejected, input_tokens: inputTokens, output_tokens: outputTokens, extraction: extractionState }
}

export async function runRule(store: MemoryStore, ai: MemoryAI, rule: Record<string, any>, versionId: string, fragments: Record<string, any>[], signal: AbortSignal) {
  const done = await store.db.query('SELECT 1 FROM rule_runs WHERE rule_id=$1 AND revision=$2 AND version_id=$3', [rule.id, rule.revision, versionId])
  if (done.length) return
  const selected = fragments.filter(f => (!rule.person_id || f.speaker_id === rule.person_id) && (!rule.project_ids.length || f.project_ids.some((p: string) => rule.project_ids.includes(p))))
  const collection = await requireEntity(store.db, rule.collection_id, 'collection')
  const fields = parse(fieldsSchema, collection.data.fields)
  for (const batch of batches(selected)) {
    signal.throwIfAborted()
    const current = (await store.db.query('SELECT enabled,revision FROM rules WHERE id=$1', [rule.id]))[0]
    if (!current?.enabled || current.revision !== rule.revision) return
    const result = await ai.extract(`Fill collection records. Fields: ${JSON.stringify(fields)}. User rule: ${rule.instructions}`, { fragments: batch }, ruleResult)
    signal.throwIfAborted()
    const allowed = new Set(batch.map(f => f.id))
    for (const record of result.value.records) {
      check(record.evidence_ids.every(e => allowed.has(e)), 'La regla devolvió evidencia ajena al alcance')
      await store.addRecord(rule.collection_id, { ...record, idempotency_key: hash({ rule: rule.id, evidence: [...record.evidence_ids].sort(), values: record.values }) }, `rule:${rule.id}`)
    }
  }
  await store.db.query('INSERT INTO rule_runs(rule_id,revision,version_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING', [rule.id, rule.revision, versionId])
}
function batches(rows: Record<string, any>[]) {
  const out: Record<string, any>[][] = []
  let batch: Record<string, any>[] = [], length = 0
  for (const row of rows) {
    if ((length + row.text.length > 18_000 || batch.length >= 40) && batch.length) { out.push(batch); batch = []; length = 0 }
    batch.push(row); length += row.text.length
  }
  if (batch.length) out.push(batch)
  return out
}
