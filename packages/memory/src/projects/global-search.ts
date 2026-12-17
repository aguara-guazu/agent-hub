import { vectorCandidates } from "./vector-search.js"
import { containsHiddenFragments, visibleEntity, visibleFragment, visibleProject } from './archive.js'
import { fullTextMatches, substringMatch } from "../full-text.js"
import { z } from 'zod'
import { id, instant, kindSchema, MemoryError, parse } from '../contracts.js'
import { queryVector, type MemoryDatabase, type Sql } from '../database.js'
import type { MemoryAI } from '../ai.js'
import { requireEntity } from '../store.js'

export const globalSearchInput = z.object({ query: z.string().trim().max(2000).default(''), kind: kindSchema.optional(),
  project_id: id.optional(), from: instant.optional(), limit: z.number().int().min(1).max(50).default(20),
  offset: z.number().int().min(0).max(1000).default(0) }).strict()

// Each search path starts from its own selective candidates instead of materializing the entire visible corpus.
// The predicates below are the same visibility, archive and project-isolation rules used by the corpus query.
const entityScope = (e: string) => `${visibleEntity(`${e}.id`)} AND ${e}.data->>'merged_into' IS NULL AND ${e}.data->>'review_state' IS NOT 'rejected'
  AND NOT EXISTS(SELECT 1 FROM sources s WHERE s.entity_id=${e}.id AND s.status<>'active')
  AND NOT EXISTS(SELECT 1 FROM sources s WHERE s.entity_id=${e}.id AND ${containsHiddenFragments("s.current_version_id")})
  AND ($1 IS NULL OR ${e}.kind=$1) AND ($3 IS NULL OR ${e}.updated_at>=ts($3))
  AND ($2 IS NULL OR (${e}.kind='project' AND ${e}.id=$2) OR EXISTS(SELECT 1 FROM links l WHERE l.from_id=${e}.id AND l.type='project' AND l.to_id=$2))`
const fragmentScope = (f: string, e: string) => `${visibleEntity(`${e}.id`)} AND ${visibleFragment(`${f}.id`)}
  AND ($1 IS NULL OR ${e}.kind=$1) AND ($3 IS NULL OR ${e}.updated_at>=ts($3))
  AND ($2 IS NULL OR EXISTS(SELECT 1 FROM fragment_projects fp WHERE fp.fragment_id=${f}.id AND fp.project_id=$2))`

export async function globalSearch(db: MemoryDatabase, ai: MemoryAI, raw: unknown, signal?: AbortSignal) {
  const input = parse(globalSearchInput, raw)
  if (input.project_id) await requireEntity(db, input.project_id, 'project')
  const params = [input.kind ?? null, input.project_id ?? null, input.from ?? null]
  let status = 'not_requested', coverage: Record<string, any> | null | undefined = null
  const scores = new Map<string, number>()
  const add = (rows: Record<string, any>[]) => rows.forEach((row, rank) => scores.set(row.key, (scores.get(row.key) ?? 0) + 1 / (60 + rank + 1)))
  if (!input.query) {
    const rows = await db.query(`SELECT 'entity:'||e.id AS key FROM entities e WHERE ${entityScope("e")}
      ORDER BY e.updated_at DESC,e.id LIMIT 200`, params)
    add(rows)
  } else {
    // Lexical, semantic and coverage queries are independent and run on separate reader connections.
    const lexicalParams = [...params, input.query]
    const entityMatches = fullTextMatches('entities', input.query, lexicalParams)
    const fragmentMatches = fullTextMatches('fragments', input.query, lexicalParams)
    const substring = !entityMatches.operators ? substringMatch(input.query) : null
    const substringParam = substring ? (lexicalParams.push(substring), `$${lexicalParams.length}`) : null
    const pattern = `'%'||$4||'%'`
    const candidates = [
      `SELECT 'entity:'||e.id AS key,e.title,em.rank AS rank FROM entity_matches em
        CROSS JOIN entities e ON e.rid=em.rid WHERE ${entityScope("e")}`,
      `SELECT 'fragment:'||f.id AS key,e.title,fm.rank AS rank FROM fragment_matches fm
        CROSS JOIN fragments f ON f.rid=fm.rid
        CROSS JOIN sources s ON s.current_version_id=f.version_id AND s.status='active'
        JOIN entities e ON e.id=s.entity_id WHERE ${fragmentScope("f", "e")}`,
    ]
    if (!entityMatches.operators) {
      // Trigram candidates are a superset; the original ILIKE residual keeps substring semantics exact.
      candidates.push(substringParam ? `SELECT 'entity:'||e.id AS key,e.title,NULL AS rank FROM entities_substrings
        CROSS JOIN entities e ON e.rid=entities_substrings.rowid
        WHERE entities_substrings MATCH ${substringParam} AND ${entityScope("e")}
          AND (ilike(memory_entity_text(e.title,e.data),${pattern}) OR ilike(e.title,${pattern}))`
        : `SELECT 'entity:'||e.id AS key,e.title,NULL AS rank FROM entities e WHERE ${entityScope("e")}
          AND (ilike(memory_entity_text(e.title,e.data),${pattern}) OR ilike(e.title,${pattern}))`)
      candidates.push(substringParam ? `SELECT 'fragment:'||f.id AS key,e.title,NULL AS rank FROM fragments_substrings
        CROSS JOIN fragments f ON f.rid=fragments_substrings.rowid
        CROSS JOIN sources s ON s.current_version_id=f.version_id AND s.status='active'
        JOIN entities e ON e.id=s.entity_id
        WHERE fragments_substrings MATCH ${substringParam} AND ${fragmentScope("f", "e")} AND ilike(f.text,${pattern})`
        : `SELECT 'fragment:'||f.id AS key,e.title,NULL AS rank FROM sources s
        CROSS JOIN fragments f ON f.version_id=s.current_version_id AND s.status='active'
        JOIN entities e ON e.id=s.entity_id WHERE ${fragmentScope("f", "e")} AND ilike(f.text,${pattern})`)
      candidates.push(substringParam ? `SELECT 'fragment:'||f.id AS key,e.title,NULL AS rank FROM entities_substrings
        CROSS JOIN entities e ON e.rid=entities_substrings.rowid
        CROSS JOIN sources s ON s.entity_id=e.id AND s.status='active'
        CROSS JOIN fragments f ON f.version_id=s.current_version_id
        WHERE entities_substrings MATCH ${substringParam} AND ${fragmentScope("f", "e")} AND ilike(e.title,${pattern})`
        : `SELECT 'fragment:'||f.id AS key,e.title,NULL AS rank FROM entities e
        CROSS JOIN sources s ON s.entity_id=e.id AND s.status='active'
        CROSS JOIN fragments f ON f.version_id=s.current_version_id
        WHERE ${fragmentScope("f", "e")} AND ilike(e.title,${pattern})`)
    }
    const lexical = db.query(`WITH entity_matches AS MATERIALIZED (${entityMatches.sql}),
      fragment_matches AS MATERIALIZED (${fragmentMatches.sql}),
      candidates AS (${candidates.join(" UNION ALL ")}),
      deduped AS (
        SELECT key,title,COALESCE(max(rank),0) AS rank FROM candidates GROUP BY key,title
      )
      SELECT key FROM deduped
      ORDER BY (lower(title)=lower($4)) DESC,ilike(title,${pattern}) DESC,rank DESC,key LIMIT 200`, lexicalParams)
    lexical.catch(() => undefined)
    try {
      const { model, vectors } = await ai.embedQuery(input.query, AbortSignal.any([AbortSignal.timeout(8000), ...(signal ? [signal] : [])]))
      signal?.throwIfAborted()
      // Candidates are restricted to the visible/current corpus before any vector distance is evaluated.
      const vector = vectors[0]!
      const semanticParams = [...params, queryVector(vector), model, vector.length]
      const entities = `FROM entities e CROSS JOIN entity_embeddings emb
        ON emb.entity_id=e.id AND emb.model=$5 AND emb.dimension=$6
        LEFT JOIN search_entity_hashes h ON h.entity_id=e.id
        WHERE ${entityScope("e")} AND emb.content_hash=COALESCE(h.content_hash,md5(memory_entity_text(e.title,e.data)))`
      const fragments = `FROM sources s JOIN entities e ON e.id=s.entity_id
        CROSS JOIN fragments f ON f.version_id=s.current_version_id
        CROSS JOIN embeddings emb ON emb.fragment_id=f.id AND emb.model=$5 AND emb.dimension=$6
        WHERE s.status='active' AND ${fragmentScope("f", "e")}`
      const rank = (sql: Sql, entityIds?: number[], fragmentIds?: number[]) => sql.query(`
        WITH scored AS MATERIALIZED (
          SELECT 'entity:'||e.id AS key,vec_distance(emb.embedding,$4) AS distance ${entityIds
            ? `FROM entities e CROSS JOIN entity_embeddings emb ON emb.entity_id=e.id AND emb.model=$5
              AND emb.dimension=$6 WHERE e.rid IN (SELECT value FROM json_each($7))` : entities}
          UNION ALL
          SELECT 'fragment:'||f.id AS key,vec_distance(emb.embedding,$4) AS distance ${fragmentIds
            ? `FROM fragments f CROSS JOIN embeddings emb ON emb.fragment_id=f.id AND emb.model=$5
              AND emb.dimension=$6 WHERE f.rid IN (SELECT value FROM json_each($8))` : fragments}
        ) SELECT key FROM scored WHERE distance < 0.85 ORDER BY distance,key LIMIT 200`,
        [...semanticParams, entityIds ?? null, fragmentIds ?? null])
      const semanticQuery = db.inTransaction() ? rank(db) : db.transaction(async sql => {
        const entityIds = await vectorCandidates(db, sql, "entity_embeddings", vector, model, `SELECT e.rid+0 AS rid ${entities}`, semanticParams)
        const fragmentIds = await vectorCandidates(db, sql, "embeddings", vector, model, `SELECT f.rid+0 AS rid ${fragments}`, semanticParams)
        signal?.throwIfAborted()
        return rank(sql, entityIds, fragmentIds)
      }, "read").catch(error => {
        if (signal?.aborted) throw error
        return rank(db)
      })
      const coverageQuery = db.query(`SELECT (SELECT count(*) FROM search_entity_hashes) AS entities,
        (SELECT count(*) FROM entity_embeddings emb JOIN search_entity_hashes h
          ON h.entity_id=emb.entity_id AND h.content_hash=emb.content_hash WHERE emb.model=$1) AS indexed_entities,
        (SELECT count(*) FROM fragments f JOIN sources s ON s.current_version_id=f.version_id AND s.status='active') AS fragments,
        (SELECT count(*) FROM sources s CROSS JOIN fragments f ON f.version_id=s.current_version_id
          CROSS JOIN embeddings emb ON emb.fragment_id=f.id WHERE s.status='active' AND emb.model=$1) AS indexed_fragments`, [model])
      const [semantic, coverageRows] = await Promise.all([semanticQuery, coverageQuery])
      add(semantic)
      coverage = coverageRows[0]
      status = coverage && (coverage.indexed_entities < coverage.entities || coverage.indexed_fragments < coverage.fragments) ? 'indexing' : 'ready'
    } catch (error) {
      signal?.throwIfAborted()
      status = error instanceof MemoryError && error.statusCode === 409 ? 'not_configured' : 'unavailable'
    }
    add(await lexical)
  }
  const ranked = [...scores.entries()].sort((a,b) => b[1]-a[1] || a[0].localeCompare(b[0]))
  const entityIds = ranked.flatMap(([key]) => key.startsWith("entity:") ? [key.slice("entity:".length)] : [])
  const fragmentIds = ranked.flatMap(([key]) => key.startsWith("fragment:") ? [key.slice("fragment:".length)] : [])
  const rows = ranked.length ? await db.query(`SELECT c.key,c.entity_id,c.fragment_id,c.version_id,c.title,c.kind,c.preview,
    c.category,c.review_state,c.stale,c.updated_at,c.speaker_name,
    (SELECT COALESCE(json_group_array(json_object('id',p.id,'title',p.title) ORDER BY p.title),'[]') FROM entities p WHERE ${visibleProject("p.id")} AND p.id IN (
      SELECT fp.project_id FROM fragment_projects fp WHERE c.fragment_id IS NOT NULL AND fp.fragment_id=c.fragment_id
      UNION SELECT l.to_id FROM links l WHERE c.fragment_id IS NULL AND l.from_id=c.entity_id AND l.type='project'
      UNION SELECT c.entity_id WHERE c.fragment_id IS NULL AND c.kind='project')) AS "projects:json"
    FROM (
      SELECT 'entity:'||e.id AS key,e.id AS entity_id,NULL AS fragment_id,NULL AS version_id,e.title,e.kind,
        substr(COALESCE(NULLIF(e.data->>'text',''),NULLIF(e.data->>'description',''),e.data->>'email',''),1,1200) AS preview,
        e.data->>'category' AS category,e.data->>'review_state' AS review_state,
        CASE WHEN (e.data->>'stale') IN (1,'true') THEN 'true' WHEN (e.data->>'stale') IN (0,'false') THEN 'false' END AS stale,
        e.updated_at,NULL AS speaker_name
      FROM entities e WHERE e.id IN (SELECT value FROM json_each($4)) AND ${entityScope("e")}
      UNION ALL
      SELECT 'fragment:'||f.id,e.id,f.id,f.version_id,e.title,e.kind,substr(f.text,1,1200),
        e.data->>'category',e.data->>'review_state',
        CASE WHEN (e.data->>'stale') IN (1,'true') THEN 'true' WHEN (e.data->>'stale') IN (0,'false') THEN 'false' END,
        e.updated_at,p.title
      FROM fragments f
        CROSS JOIN sources s ON s.current_version_id=f.version_id AND s.status='active'
        JOIN entities e ON e.id=s.entity_id LEFT JOIN entities p ON p.id=f.speaker_id
      WHERE f.id IN (SELECT value FROM json_each($5)) AND ${fragmentScope("f", "e")}
    ) c`, [...params,entityIds,fragmentIds]) : []
  const byKey = new Map(rows.map(r => [r.key,r])), seen = new Set<string>(), items: Record<string, any>[] = []
  for (const [key] of ranked) {
    const row = byKey.get(key)
    if (!row || seen.has(row.entity_id)) continue
    seen.add(row.entity_id)
    items.push({ ...row, href: row.kind === 'project' ? `/projects/${row.entity_id}` : `/memory/entities/${row.entity_id}${row.fragment_id ? `?version=${row.version_id}&fragment=${row.fragment_id}` : ''}` })
  }
  return { items: items.slice(input.offset,input.offset+input.limit), total: items.length, limit: input.limit, offset: input.offset,
    semantic_status: status, coverage, has_more: input.offset + input.limit < items.length }
}