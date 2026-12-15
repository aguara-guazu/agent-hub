import { projectReadEntities, visibleEntity, visibleFragment, visibleProject, type ProjectState } from './projects/archive.js'
import { createHash, randomUUID } from 'node:crypto'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { join } from 'node:path'
import { z } from 'zod'
import { MemoryDatabase, type Sql } from './database.js'
import { check, parse, id, instant, entityInput, entityPatch, fieldsSchema, importInput, linkInput, recordInput,
  type Entity, type EntityKind, type Fragment, type ImportInput, type CollectionField } from './contracts.js'
import { parseTranscript, splitText } from './transcriptions/transcript.js'
import { isPlaceholderName, unifyByEmail } from './projects/people.js'
import { effectiveJiraSite, jiraSiteUrl } from './connectors/jira-settings.js'
import { ENTITY_SUMMARY_PEOPLE, type EntityListInclude, type EntityRef, type EntitySummary, type FactSummary, type ProjectSummary } from "@agenthub/shared"

export function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(',')}]`
  if (value !== null && typeof value === 'object') return `{${Object.entries(value).sort(([a], [b]) => a.localeCompare(b)).map(([k, v]) => `${JSON.stringify(k)}:${canonical(v)}`).join(',')}}`
  return JSON.stringify(value) ?? 'null'
}
export function hash(value: unknown): string { return createHash('sha256').update(canonical(value)).digest('hex') }
/** Version identity of an import: its kind and fragments. Provider payloads (Docs revision IDs, Calendar etags, participant enrichment) change between reads of the same content. */
function contentKey(input: { kind: string; fragments: unknown[] }): string { return hash({ kind: input.kind, fragments: input.fragments }) }
export async function requireEntity(sql: Sql, entityId: string, kind?: EntityKind): Promise<Entity> {
  parse(id, entityId)
  const row = (await sql.query<Entity>('SELECT * FROM entities WHERE id=$1', [entityId]))[0]
  check(row && (!kind || row.kind === kind), 'Entidad inexistente o de otro tipo', 404)
  return row
}
export async function requireWritableEntity(sql: Sql, entityId: string, kind?: EntityKind): Promise<Entity> {
  const row = await requireEntity(sql, entityId, kind)
  check(!row.data.merged_into, `La entidad fue unificada; escribe en into_id=${row.data.merged_into}`, 409)
  return row
}

/** Reject explicit writes to consolidated identities even when a tool validates through its own SQL. */
export async function assertWritableEntityTargets(sql: Sql, raw: unknown): Promise<void> {
  const targets = new Set<string>()
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return
  const input = raw as Record<string, unknown>
  for (const key of ["id", "entity_id", "project_id", "project_ids", "from_id", "to_id"]) {
    const values = Array.isArray(input[key]) ? input[key] : [input[key]]
    for (const value of values) if (typeof value === "string" && id.safeParse(value).success) targets.add(value)
  }
  if (!targets.size) return
  const merged = (await sql.query("SELECT id,data->>'merged_into' AS into_id FROM entities WHERE id IN (SELECT value FROM json_each($1)) AND data->>'merged_into' IS NOT NULL LIMIT 1", [[...targets]]))[0]
  check(!merged, `La entidad ${merged?.id} fue unificada; escribe en into_id=${merged?.into_id}`, 409)
}

export async function uniqueProjectTitle(sql: Sql, title: string, projectId: string | null = null) {
  const normalized = (value: string) => value.normalize("NFKC").toLowerCase().replace(/\s+/gu, " ").trim()
  const projects = await sql.query<Entity & { archived: boolean }>("SELECT e.*,EXISTS(SELECT 1 FROM archived_projects a WHERE a.project_id=e.id) AS archived FROM entities e WHERE kind='project' AND data->>'merged_into' IS NULL AND ($1 IS NULL OR id<>$1)", [projectId])
  const matches = projects.filter(project => normalized(project.title) === normalized(title))
  const active = matches.filter(project => !project.archived)
  check(!matches.length || active.length, 'Hay un proyecto archivado con ese título. Podés buscarlo en Archivados o crear otro con allow_duplicate:true.', 409)
  check(!active.length, `Ya existe un proyecto con título equivalente: ${active.map(project => `${project.title} (${project.id})`).join(", ")}. Reutiliza su id; para asociar la carpeta usa memory_update_entity con data.folders (rutas absolutas, conservando las existentes). Si es otro proyecto, usa allow_duplicate:true.`, 409)
}

export async function validateProjects(sql: Sql, ids: string[], access: "read" | "write" = "write"): Promise<void> {
  for (const project of new Set(ids)) {
    if (access === "write") await requireWritableEntity(sql, project, "project")
    else await requireEntity(sql, project, "project")
  }
}
export async function audit(sql: Sql, entityId: string, action: string, actor: string, before: unknown, after: unknown) {
  await sql.query('INSERT INTO changes(entity_id,action,actor,before_value,after_value) VALUES($1,$2,$3,$4,$5)',
    [entityId, action, actor, JSON.stringify(before), JSON.stringify(after)])
}
export async function validateEvidence(sql: Sql, ids: string[]): Promise<void> {
  if (!ids.length) return
  const rows = await sql.query('SELECT id FROM fragments WHERE id IN (SELECT value FROM json_each($1))', [ids])
  check(rows.length === new Set(ids).size, 'La evidencia debe referenciar fragmentos existentes')
}
async function attachProjects(sql: Sql, entityId: string, projects: string[], access: "read" | "write" = "write") {
  await validateProjects(sql, projects, access)
  for (const project of new Set(projects)) {
    if (entityId === project) continue
    await sql.query("INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'project') ON CONFLICT(from_id,to_id,type) DO NOTHING", [randomUUID(), entityId, project])
  }
}
export const jiraProjectKey = z.string().regex(/^[A-Z][A-Z0-9_]{0,19}$/, 'La clave de Jira usa mayúsculas, números o _, por ejemplo POC')
export const workFolder = z.string().trim().min(2).max(1000).refine(v => v.startsWith('/') || /^[A-Za-z]:[\\/]/.test(v) || /^\\\\[^\\/]+[\\/][^\\/]/.test(v), 'Cada carpeta debe ser una ruta absoluta')
function validateData(data: Record<string, any>) {
  if (data.occurred_at != null) parse(instant, data.occurred_at)
  if (data.email != null && data.email !== '') parse(z.email(), data.email)
  if (data.remote_processing !== undefined) parse(z.boolean(), data.remote_processing)
  if (data.jira_project_key != null && data.jira_project_key !== '') data.jira_project_key = parse(jiraProjectKey, String(data.jira_project_key).trim().toUpperCase())
  if (data.jira_site_url != null && data.jira_site_url !== '') {
    data.jira_site_url = parse(jiraSiteUrl, data.jira_site_url)
  }
  if (data.folders != null) data.folders = [...new Set(parse(z.array(workFolder).max(20), data.folders).map(f => f.replace(/[\\/]+$/, '') || '/'))]
}

export async function uniqueJiraKey(sql: Sql, projectId: string | null, key: unknown, site: unknown) {
  if (!key) return
  const defaultSite = await effectiveJiraSite(sql,null)
  const other = (await sql.query(`SELECT title FROM entities WHERE kind='project' AND data->>'merged_into' IS NULL AND data->>'jira_project_key'=$1 AND ($2 IS NULL OR id<>$2)
    AND ($3 IS NULL OR COALESCE(NULLIF(data->>'jira_site_url',''),$4) IS NULL
      OR COALESCE(NULLIF(data->>'jira_site_url',''),$4)=$3)`, [key, projectId, site || defaultSite,defaultSite]))[0]
  check(!other, `La clave de Jira ${key} ya está asignada al proyecto «${other?.title}»`, 409)
}
const PROPOSAL_CATEGORIES = ['identity_match', 'person_duplicate', 'project_match']
/** Facts extracted from a source follow the source into its project; the link records where it came from so unlinking the source removes it. */
export async function inheritFactProjects(sql: Sql, sourceEntityId: string, projectId: string) {
  await sql.query(`INSERT INTO links(id,from_id,to_id,type,data) SELECT gen_random_uuid(),d.from_id,$2,'project',json_object('inherited_from',$1)
    FROM links d JOIN entities fact ON fact.id=d.from_id AND fact.kind='fact' AND COALESCE(fact.data->>'category','') NOT IN (SELECT value FROM json_each($3))
    WHERE d.to_id=$1 AND d.type='derived_from'
      AND EXISTS(SELECT 1 FROM evidence ev JOIN fragment_projects fp ON fp.fragment_id=ev.fragment_id
        WHERE ev.entity_id=fact.id AND fp.project_id=$2)
    ON CONFLICT(from_id,to_id,type) DO NOTHING`, [sourceEntityId, projectId, PROPOSAL_CATEGORIES])
}

export class MemoryStore {
  constructor(readonly db: MemoryDatabase, readonly directory: string, private readonly onChange?: (resource?: string | string[]) => void) {}

  changed(resource?: string | string[]) { this.onChange?.(resource) }

  async create(raw: unknown, actor = 'user', transaction?: Sql): Promise<Entity> {
    const input = parse(entityInput, raw)
    const run = async (sql: Sql) => {
      const data = { ...input.data }
      validateData(data)
      if (input.kind === 'collection') { data.fields = parse(fieldsSchema, data.fields ?? []); data.schema_version = 1 }
      if (input.kind === 'project' && data.company_id) await requireEntity(sql, String(data.company_id), 'company')
      if (input.kind === "project" && !input.allow_duplicate) await uniqueProjectTitle(sql, input.title)
      if (input.kind === 'project') await uniqueJiraKey(sql, null, data.jira_project_key, data.jira_site_url)
      const row = (await sql.query<Entity>('INSERT INTO entities(id,kind,title,data) VALUES($1,$2,$3,$4) RETURNING *',
        [randomUUID(), input.kind, input.title, JSON.stringify(data)]))[0]!
      await attachProjects(sql, row.id, input.project_ids)
      if (input.kind === 'project' && data.company_id) await sql.query("INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'company')", [randomUUID(), row.id, data.company_id])
      await audit(sql, row.id, "created", actor, null, input.assigned_project_override ? { ...row, assigned_project_override: input.assigned_project_override } : row)
      return row
    }
    const write = async (sql: Sql) => {
      const row = await run(sql)
      if (sql.afterCommit) sql.afterCommit(() => this.changed())
      else this.db.afterCommit(() => this.changed())
      return row
    }
    return transaction ? write(transaction) : this.db.transaction(write)
  }

  async update(entityId: string, raw: unknown, actor = 'user'): Promise<Entity> {
    const input = parse(entityPatch, raw)
    if (!input.data || !('text' in input.data)) return this.updateRow(entityId, input, actor)
    return this.db.withOriginals(async () => {
      const source = (await this.db.query("SELECT * FROM sources WHERE entity_id=$1 AND provider='manual'", [parse(id, entityId)]))[0]
      if (!source?.current_version_id) return this.updateRow(entityId, input, actor)
      const original = parse(importInput, await this.original(source.current_version_id))
      const text = parse(z.string().trim().min(1).max(5_000_000), input.data!.text)
      const current = await requireWritableEntity(this.db, entityId)
      const projects = await this.db.query("SELECT to_id FROM links WHERE from_id=$1 AND type='project'", [entityId])
      const next = parse(importInput, { ...original, provider: source.provider, account: source.account, external_id: source.external_id, title: input.title ?? original.title, text, fragments: [], project_ids: projects.map(project => project.to_id),
        metadata: { ...original.metadata, ...current.data, ...input.data } })
      await this.updateRow(entityId, input, actor)
      await this.ingestWithinOriginals(next, actor)
      return requireEntity(this.db, entityId)
    })
  }

  private async updateRow(entityId: string, raw: unknown, actor: string): Promise<Entity> {
    const input = parse(entityPatch, raw)
    return this.db.transaction(async sql => {
      const old = await requireWritableEntity(sql, entityId)
      if (old.kind === "project" && input.title && !input.allow_duplicate) await uniqueProjectTitle(sql, input.title, entityId)
      if (input.expected_updated_at) check(old.updated_at === input.expected_updated_at, 'La entidad cambió; recargá antes de guardar', 409)
      const data = { ...old.data, ...input.data }
      validateData(data)
      if (old.kind === 'collection') {
        const fields = parse(fieldsSchema, data.fields ?? [])
        const existing = parse(fieldsSchema, old.data.fields ?? [])
        // Schema evolution is additive. Existing rows must remain valid.
        for (const field of existing) check(fields.some(f => f.key === field.key && f.type === field.type && f.required === field.required), 'No se pueden quitar o cambiar campos existentes; creá un campo nuevo')
        const hasRows = (await sql.query('SELECT id FROM collection_records WHERE collection_id=$1 LIMIT 1', [entityId])).length > 0
        if (hasRows) check(fields.every(f => !f.required || existing.some(e => e.key === f.key)), 'Los campos nuevos deben ser opcionales cuando hay registros')
        data.fields = fields
        data.schema_version = Number(old.data.schema_version ?? 1) + (hash(fields) === hash(existing) ? 0 : 1)
      }
      if (old.kind === 'project' && data.company_id) await requireEntity(sql, String(data.company_id), 'company')
      if (old.kind === 'project') await uniqueJiraKey(sql, entityId, data.jira_project_key, data.jira_site_url)
      if (input.title) data.manual_title = true
      if (old.kind === 'person' && input.data && 'email' in input.data) {
        data.manual_email = true
        data.email_status = data.email ? 'verified' : 'missing'
        data.email_source = 'manual'
      }
      let row = (await sql.query<Entity>('UPDATE entities SET title=$2,data=$3,updated_at=clock_timestamp() WHERE id=$1 RETURNING *',
        [entityId, input.title ?? old.title, JSON.stringify(data)]))[0]!
      if (old.kind === 'person' && input.data && 'email' in input.data && data.email && data.email !== old.data.email) {
        // Typing an email that already belongs to a compatible profile is a unification; unrelated names become a review conflict.
        const unified = await unifyByEmail(sql, entityId, actor, { reason: 'manual_email' })
        if (unified.person_id !== entityId) row = await requireEntity(sql, unified.person_id)
      }
      if (old.kind === 'project' && input.data && 'company_id' in input.data) {
        await sql.query("DELETE FROM links WHERE from_id=$1 AND type='company'", [entityId])
        if (data.company_id) await sql.query("INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'company')", [randomUUID(), entityId, data.company_id])
      }
      await audit(sql, entityId, 'updated', actor, old, row)
      return row
    }).then(row => { this.changed(); return row })
  }

  /** `unassigned` keeps sources, notes and facts that belong to no project; projects, companies, people and collections are excluded from that scope. `include: ["summary"]` adds `summary` (EntitySummary) to each item. */
  async list(input: { project_state?: ProjectState; kind?: EntityKind; project_id?: string; query?: string; unassigned?: boolean; limit?: number; offset?: number; include?: EntityListInclude[] } = {}) {
    const limit = Math.min(Math.max(input.limit ?? 50, 1), 200), offset = Math.max(input.offset ?? 0, 0)
    if (input.project_id) await requireEntity(this.db, input.project_id, 'project')
    const params: unknown[] = []
    const bind = (value: unknown) => { params.push(value); return `$${params.length}` }
    const visible = input.kind === 'project' && input.project_state === 'archived'
      ? 'e.id IN (SELECT project_id FROM archived_projects)' : visibleEntity('e.id')
    let where = `${visible} AND e.data->>'memory_state' IS NOT 'archived'`
    if (input.kind) where += ` AND e.kind=${bind(input.kind)}`
    if (input.project_id) where += ` AND e.id IN (SELECT l.from_id FROM links l WHERE l.to_id=${bind(input.project_id)} AND l.type='project')`
    if (input.query) {
      const query = bind(input.query)
      where += ` AND (ilike(e.title,'%' || ${query} || '%') OR (e.kind='project' AND EXISTS(
        SELECT 1 FROM entities company WHERE company.id=e.data->>'company_id' AND ilike(company.title,'%' || ${query} || '%'))))`
    }
    if (input.unassigned) where += ` AND e.kind IN ('meeting','document','message','issue','note','fact','event')
      AND NOT EXISTS(SELECT 1 FROM links l WHERE l.from_id=e.id AND l.type='project')`
    const limitParam = bind(limit), offsetParam = bind(offset)
    const rows = await this.db.query<Entity>(`SELECT e.*,coalesce(a.version,0) AS archive_version,a.archived_at FROM entities e
      LEFT JOIN project_archive_state a ON a.project_id=e.id WHERE ${where} ORDER BY COALESCE(e.data->>'occurred_at',e.created_at) DESC,e.id LIMIT ${limitParam} OFFSET ${offsetParam}`, params)
    const count = (await this.db.query(`SELECT count(*) AS total FROM entities e WHERE ${where}`, params.slice(0, -2)))[0]!
    const readable = await projectReadEntities(this.db, rows)
    const items = input.include?.includes("summary") ? await this.withSummaries(readable) : readable
    return { items, total: count.total as number, limit, offset }
  }

  /** `summary` por ítem en un número fijo de consultas para toda la página (≤ 200 ids). */
  private async withSummaries(rows: Entity[]): Promise<Array<Entity & { summary: EntitySummary }>> {
    const projects = rows.filter(row => row.kind === "project").map(row => row.id)
    const facts = rows.filter(row => row.kind === "fact")
    const companyIds = [...new Set(rows.filter(row => row.kind === "project" && typeof row.data.company_id === "string" && row.data.company_id).map(row => String(row.data.company_id)))]
    const [companies, content, people, derived, declared] = await Promise.all([
      companyIds.length ? this.db.query("SELECT id,title FROM entities WHERE kind='company' AND id IN (SELECT value FROM json_each($1))", [companyIds]) : [],
      projects.length ? this.db.query(`SELECT l.to_id AS project_id,e.kind,count(DISTINCT e.id) AS n FROM links l JOIN entities e ON e.id=l.from_id
        WHERE l.type='project' AND l.to_id IN (SELECT value FROM json_each($1)) AND e.data->>'memory_state' IS NOT 'archived' GROUP BY l.to_id,e.kind`, [projects]) : [],
      projects.length ? this.db.query(`WITH member AS (
          SELECT l.to_id AS project_id,l.from_id AS person_id,l.from_id AS via FROM links l JOIN entities p ON p.id=l.from_id AND p.kind='person'
            WHERE l.type='project' AND l.to_id IN (SELECT value FROM json_each($1))
          UNION ALL
          SELECT pl.to_id,pa.to_id,pa.from_id FROM links pl JOIN entities s ON s.id=pl.from_id AND s.data->>'memory_state' IS NOT 'archived'
            JOIN links pa ON pa.from_id=pl.from_id AND pa.type='participant' JOIN entities p ON p.id=pa.to_id AND p.kind='person'
            WHERE pl.type='project' AND pl.to_id IN (SELECT value FROM json_each($1)))
        SELECT m.project_id,m.person_id,p.title,count(DISTINCT m.via) AS shared FROM member m JOIN entities p ON p.id=m.person_id
        GROUP BY m.project_id,m.person_id,p.title ORDER BY m.project_id,shared DESC,p.title,m.person_id`, [projects]) : [],
      facts.length ? this.db.query(`SELECT l.from_id AS fact_id,e.id,e.kind,e.title FROM links l JOIN entities e ON e.id=l.to_id
        WHERE l.type='derived_from' AND ${visibleEntity('e.id')} AND l.from_id IN (SELECT value FROM json_each($1)) ORDER BY l.created_at,l.id`, [facts.map(row => row.id)]) : [],
      facts.some(row => row.data.source_entity_id) ? this.db.query(`SELECT id,kind,title FROM entities e WHERE e.id IN (SELECT value FROM json_each($1)) AND ${visibleEntity('e.id')}`,
        [[...new Set(facts.map(row => row.data.source_entity_id).filter((value): value is string => typeof value === "string" && value !== ""))]]) : [],
    ])
    const companyById = new Map(companies.map(row => [row.id as string, { id: row.id as string, title: row.title as string }]))
    const contentBy = new Map<string, Record<string, number>>()
    for (const row of content) (contentBy.get(row.project_id) ?? contentBy.set(row.project_id, {}).get(row.project_id)!)[row.kind] = Number(row.n)
    const peopleBy = new Map<string, Array<{ id: string; title: string }>>()
    for (const row of people) (peopleBy.get(row.project_id) ?? peopleBy.set(row.project_id, []).get(row.project_id)!).push({ id: row.person_id, title: row.title })
    const sourceBy = new Map<string, EntityRef>()
    for (const row of derived) if (!sourceBy.has(row.fact_id)) sourceBy.set(row.fact_id, { id: row.id, kind: row.kind, title: row.title })
    const declaredById = new Map(declared.map(row => [row.id as string, { id: row.id as string, kind: row.kind as string, title: row.title as string }]))
    return rows.map(row => {
      if (row.kind === "project") {
        const byKind = contentBy.get(row.id) ?? {}
        const members = peopleBy.get(row.id) ?? []
        const project: ProjectSummary = {
          company: companyById.get(String(row.data.company_id ?? "")) ?? null,
          content_by_kind: byKind,
          content_total: Object.values(byKind).reduce((total, n) => total + n, 0),
          people: members.slice(0, ENTITY_SUMMARY_PEOPLE),
          people_count: members.length,
        }
        return { ...row, summary: { project } }
      }
      if (row.kind === "fact") {
        const fact: FactSummary = { source: sourceBy.get(row.id) ?? declaredById.get(String(row.data.source_entity_id ?? "")) ?? null }
        return { ...row, summary: { fact } }
      }
      return { ...row, summary: {} }
    })
  }

  async detail(entityId: string, publicRead = false) {
    const entity = await requireEntity(this.db, entityId)
    const [links, sources, evidence, changes, archive] = await Promise.all([
      this.db.query(`SELECT l.*,json_object('id',e.id,'kind',e.kind,'title',e.title,'data',json(e.data),'created_at',e.created_at,'updated_at',e.updated_at) AS "entity:json" FROM links l JOIN entities e ON e.id=CASE WHEN l.from_id=$1 THEN l.to_id ELSE l.from_id END WHERE (l.from_id=$1 OR l.to_id=$1) AND ${publicRead ? visibleEntity("e.id") : "1"} ORDER BY l.created_at DESC LIMIT 300`, [entityId]),
      this.db.query('SELECT s.*,(SELECT count(*) FROM versions v WHERE v.source_id=s.id) AS version_count FROM sources s WHERE entity_id=$1', [entityId]),
      this.db.query(`SELECT f.*,s.entity_id,s.url,s.current_version_id,(s.current_version_id=f.version_id) AS "current:bool" FROM evidence ev JOIN fragments f ON f.id=ev.fragment_id JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE ev.entity_id=$1 AND ${publicRead ? visibleFragment("f.id") : "1"} ORDER BY f.ordinal`, [entityId]),
      this.db.query('SELECT id,action,actor,created_at FROM changes WHERE entity_id=$1 ORDER BY id DESC LIMIT 30', [entityId]),
      entity.kind === 'project' ? this.db.query('SELECT version,archived_at FROM project_archive_state WHERE project_id=$1',[entityId]) : [],
    ])
    const [current, ...related] = publicRead ? await projectReadEntities(this.db, [entity, ...links.map(l => l.entity)]) : [entity]
    return { entity: archive[0] ? { ...current, archive_version: archive[0].version, archived_at: archive[0].archived_at } : current,
      links: publicRead ? links.map((link,i) => ({ ...link, entity: related[i] })) : links, sources, evidence, changes }

  }

  async link(raw: unknown, actor = 'user', transaction?: Sql) {
    const input = parse(linkInput, raw)
    const run = async (sql: Sql) => {
      await requireWritableEntity(sql, input.from_id); await requireWritableEntity(sql, input.to_id)
      if (input.type === 'project') await requireEntity(sql, input.to_id, 'project')
      await validateEvidence(sql, input.evidence_ids)
      const row = (await sql.query('INSERT INTO links(id,from_id,to_id,type,data) VALUES($1,$2,$3,$4,$5) ON CONFLICT(from_id,to_id,type) DO UPDATE SET data=excluded.data RETURNING *',
        [randomUUID(), input.from_id, input.to_id, input.type, JSON.stringify(input.data)]))[0]!
      for (const fragment of input.evidence_ids) await sql.query('INSERT INTO link_evidence VALUES($1,$2) ON CONFLICT DO NOTHING', [row.id, fragment])
      // A document-level assignment includes previously unassigned fragments only. Explicit segment assignments stay intact.
      if (input.type === 'project') {
        await sql.query(`INSERT INTO fragment_projects(fragment_id,project_id)
          SELECT f.id,$2 FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id
          WHERE s.entity_id=$1 AND NOT COALESCE((f.metadata->>'explicit_projects') IN (1,'true'),0)
          ON CONFLICT DO NOTHING`, [input.from_id, input.to_id])
        await inheritFactProjects(sql, input.from_id, input.to_id)
        await sql.query(`UPDATE entities SET data=jsonb_merge(data,'{"review_state":"superseded"}'),updated_at=now()
          WHERE kind='fact' AND data->>'category'='project_match' AND data->>'source_entity_id'=$1 AND data->>'review_state'='pending'`, [input.from_id])
      }
      await audit(sql, input.from_id, 'linked', actor, null, input)
      return row
    }
    const write = async (sql: Sql) => {
      const row = await run(sql)
      if (sql.afterCommit) sql.afterCommit(() => this.changed())
      else this.db.afterCommit(() => this.changed())
      return row
    }
    return transaction ? write(transaction) : this.db.transaction(write)
  }

  async unlink(linkId: string, actor = 'user') {
    return this.db.transaction(async sql => {
      const row = (await sql.query('DELETE FROM links WHERE id=$1 RETURNING *', [parse(id, linkId)]))[0]
      check(row, 'Relación inexistente', 404)
      if (row.type === 'project') {
        await sql.query(`DELETE FROM fragment_projects WHERE project_id=$2 AND fragment_id IN
          (SELECT f.id FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE s.entity_id=$1)`, [row.from_id, row.to_id])
        await sql.query("DELETE FROM links WHERE to_id=$2 AND type='project' AND data->>'inherited_from'=$1", [row.from_id, row.to_id])
      }
      await audit(sql, row.from_id, 'unlinked', actor, row, null)
      return { deleted: true }
    })
  }

  async assignFragment(fragmentId: string, projects: string[], personId?: string | null, actor = 'user') {
    return this.db.transaction(async sql => {
      const before = (await sql.query<Fragment>('SELECT * FROM fragments WHERE id=$1', [parse(id, fragmentId)]))[0]
      check(before, 'Fragmento inexistente', 404)
      await validateProjects(sql, projects)
      if (personId) await requireWritableEntity(sql, personId, "person")
      await sql.query('DELETE FROM fragment_projects WHERE fragment_id=$1', [fragmentId])
      for (const project of new Set(projects)) await sql.query('INSERT INTO fragment_projects VALUES($1,$2)', [fragmentId, project])
      await sql.query(`UPDATE fragments SET speaker_id=$2,metadata=jsonb_merge(metadata,'{"explicit_projects":true,"manual_assignment":true}') WHERE id=$1`, [fragmentId, personId === undefined ? before.speaker_id : personId])
      const source = (await sql.query('SELECT s.entity_id FROM sources s JOIN versions v ON v.source_id=s.id WHERE v.id=$1', [before.version_id]))[0]!
      await attachProjects(sql, source.entity_id, projects)
      await audit(sql, source.entity_id, 'fragment.assigned', actor, before, { fragment_id: fragmentId, projects, person_id: personId })
      await sql.query('DELETE FROM rule_runs WHERE version_id=$1', [before.version_id])
      await this.enqueue('process', { version_id: before.version_id }, `process:${before.version_id}`, sql)
      return { updated: true }
    })
  }

  async ingest(raw: unknown, actor = 'user', indexOnly = false) {
    return this.db.withOriginals(() => this.ingestWithinOriginals(raw, actor, indexOnly))
  }

  /** Internal ingestion preserves historical project scope, including merged private donors; callers must hold db.withOriginals. */
  async ingestWithinOriginals(raw: unknown, actor: string, indexOnly = false) {
    const input = parse(importInput, raw)
    const parts = input.fragments.length ? input.fragments : input.kind === 'meeting' ? parseTranscript(input.text) : splitText(input.text)
    check(parts.length > 0 || input.kind === 'event', 'El contenido está vacío')
    const normalized = { ...input, fragments: parts }
    const digest = hash(normalized), key = contentKey(normalized)
    const directory = join(this.directory, 'originals')
    const originalPath = `${digest}.json`
    return this.db.transaction(async sql => {
      await validateProjects(sql, input.project_ids, "read")
      let source = (await sql.query('SELECT * FROM sources WHERE provider=$1 AND account=$2 AND external_id=$3', [input.provider, input.account, input.external_id]))[0]
      const entityData = { ...input.metadata, occurred_at: input.occurred_at ?? null, timezone: input.timezone ?? null, provider: input.provider }
      if (!source) {
        const entityId = randomUUID(), sourceId = randomUUID()
        await sql.query('INSERT INTO entities(id,kind,title,data) VALUES($1,$2,$3,$4)', [entityId, input.kind, input.title, JSON.stringify(entityData)])
        source = (await sql.query('INSERT INTO sources(id,entity_id,provider,account,external_id,url,connector_id) VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING *',
          [sourceId, entityId, input.provider, input.account, input.external_id, input.url ?? null, input.connector_id ?? null]))[0]!
      } else {
        const entity = await requireWritableEntity(sql, source.entity_id)
        check(entity.kind === input.kind, 'El ID externo ya pertenece a otro tipo de fuente', 409)
        await sql.query(`UPDATE entities SET title=CASE WHEN (data->>'manual_title') IN (1,'true') THEN title ELSE $2 END,
          data=jsonb_merge(data,$3),updated_at=clock_timestamp() WHERE id=$1`, [source.entity_id, input.title, JSON.stringify(entityData)])
      }
      await attachProjects(sql, source.entity_id, input.project_ids, "read")
      const inheritedProjects = (await sql.query("SELECT to_id FROM links WHERE from_id=$1 AND type='project'", [source.entity_id])).map(row => row.to_id as string)
      // Identity enrichment must run even when the source text is unchanged.
      const participants = new Map<string, string>()
      for (const person of input.participants) participants.set(person.external_id, await this.resolveParticipant(sql, input, person))
      // The current version is compared first: older versions with the same content (from provider payload changes) must not become current again.
      const existing = await this.matchCurrentVersion(sql, source.current_version_id, key)
        ?? (await sql.query<{ id: string }>(`SELECT id FROM versions WHERE source_id=$1 AND (content_hash=$2 OR metadata->>'content_key'=$3)
          ORDER BY created_at DESC LIMIT 1`, [source.id, digest, key]))[0]
      if (existing && existing.id === source.current_version_id) {
        await sql.query("UPDATE sources SET synced_at=now(),status='active' WHERE id=$1", [source.id])
        return { entity_id: source.entity_id as string, source_id: source.id as string, version_id: existing.id as string, duplicate: true, fragments: parts.length }
      }
      const versionId: string = existing?.id ?? randomUUID()
      if (!existing) {
        await mkdir(directory, { recursive: true, mode: 0o700 })
        // Content-addressed immutable file, written only for a new version; orphan files from failed transactions are collected on explicit maintenance.
        await writeFile(join(directory, originalPath), canonical(normalized), { mode: 0o600, flag: 'wx' }).catch(error => { if ((error as NodeJS.ErrnoException).code !== 'EEXIST') throw error })
        await sql.query('INSERT INTO versions(id,source_id,content_hash,original_path,metadata) VALUES($1,$2,$3,$4,$5)',
          [versionId, source.id, digest, originalPath, JSON.stringify({ ...input.metadata, content_key: key })])
        const corrections = source.current_version_id ? await sql.query(`SELECT f.*,COALESCE((SELECT json_group_array(fp.project_id) FROM fragment_projects fp WHERE fp.fragment_id=f.id),'[]') AS "project_ids:json"
          FROM fragments f WHERE f.version_id=$1 AND (f.metadata->>'manual_assignment') IN (1,'true')`, [source.current_version_id]) : []
        for (const [ordinal, part] of parts.entries()) {
          let speakerId = part.speaker ? participants.get(part.speaker) : undefined
          if (part.speaker && !speakerId) {
            // Text-only speaker labels are scoped to this source; never merge names across meetings.
            speakerId = await this.resolveParticipant(sql, input, { external_id: `${input.external_id}:speaker:${part.speaker}`, name: part.speaker, identity_verified: false })
            participants.set(part.speaker, speakerId)
          }
          const fragmentId = randomUUID()
          const uniqueExternal = part.external_id && parts.filter(p => p.external_id === part.external_id).length === 1
          const matches = corrections.filter(f => (uniqueExternal && f.metadata.external_id === part.external_id)
            || (!part.external_id && f.text === part.text && f.metadata.speaker_label === (part.speaker ?? null))
            || (input.provider === 'google' && part.metadata.original_text && !f.metadata.external_id && f.metadata.tab === part.metadata.tab
              && f.text === part.metadata.original_text && parts.filter(p => p.metadata.original_text === part.metadata.original_text && p.metadata.tab === part.metadata.tab).length === 1))
          const correction = matches.length === 1 ? matches[0] : undefined
          if (correction) speakerId = correction.speaker_id ?? undefined
          const explicit = Boolean(correction) || part.project_ids !== undefined
          const projects: string[] = correction?.project_ids ?? part.project_ids ?? inheritedProjects
          await validateProjects(sql, projects, "read")
          await sql.query('INSERT INTO fragments(id,version_id,ordinal,text,speaker_id,start_time,end_time,offset_ms,metadata) VALUES($1,$2,$3,$4,$5,ts($6),ts($7),$8,$9)',
            [fragmentId, versionId, ordinal, part.text, speakerId ?? null, part.start_time ?? null, part.end_time ?? null, part.offset_ms ?? null,
              JSON.stringify({ ...part.metadata, external_id: part.external_id ?? null, explicit_projects: explicit, speaker_label: part.speaker ?? null, ...(correction ? { manual_assignment: true, corrected_from: correction.id } : {}) })])
          for (const project of new Set(projects)) await sql.query('INSERT INTO fragment_projects VALUES($1,$2)', [fragmentId, project])
          await attachProjects(sql, source.entity_id, projects, "read")
          if (speakerId) await sql.query("INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'participant') ON CONFLICT DO NOTHING", [randomUUID(), source.entity_id, speakerId])
        }
      }
      await sql.query("UPDATE sources SET current_version_id=$2,url=COALESCE($3,url),status='active',synced_at=now() WHERE id=$1", [source.id, versionId, input.url ?? null])
      if (source.current_version_id && source.current_version_id !== versionId) {
        await sql.query(`UPDATE entities SET data=jsonb_merge(data,'{"stale":true}') WHERE id IN
          (SELECT ev.entity_id FROM evidence ev JOIN fragments f ON f.id=ev.fragment_id WHERE f.version_id=$1)`, [source.current_version_id])
        // A version that becomes current again keeps its extraction key, so its facts are not re-extracted: they must stop being stale.
        if (existing) await sql.query(`UPDATE entities SET data=jsonb_merge(data,'{"stale":false}') WHERE id IN
          (SELECT ev.entity_id FROM evidence ev JOIN fragments f ON f.id=ev.fragment_id WHERE f.version_id=$1)`, [versionId])
      }
      await audit(sql, source.entity_id, 'imported', actor, { previous_version: source.current_version_id }, { version_id: versionId, fragments: parts.length })
      await this.enqueue("process", { version_id: versionId, ...(indexOnly ? { index_only: true } : {}) }, `process:${versionId}`, sql)
      // Metadata inference needs readable content: a binary attachment only qualifies once OCR, PDF text or transcription added it.
      if (input.metadata.infer_metadata === true && parts.some(part => part.metadata?.annotation !== true)
        && (await sql.query("SELECT 1 FROM entities WHERE id=$1 AND (data->>'inferred_metadata') IS NULL", [source.entity_id])).length) {
        await this.enqueue('describe_source', { version_id: versionId }, `describe:${versionId}`, sql)
      }
      return { entity_id: source.entity_id as string, source_id: source.id as string, version_id: versionId, duplicate: false, fragments: parts.length }
    }).then(result => { this.changed(); return result })
  }

  /** Versions stored before content keys get theirs from the original on first comparison, so an unchanged source does not get a new version. */
  private async matchCurrentVersion(sql: Sql, versionId: string | null, key: string): Promise<{ id: string } | undefined> {
    if (!versionId) return undefined
    const row = (await sql.query("SELECT original_path,metadata->>'content_key' AS content_key FROM versions WHERE id=$1", [versionId]))[0]
    if (!row) return undefined
    let storedKey: string | undefined = row.content_key ?? undefined
    if (!storedKey && /^[a-f0-9]{64}\.json$/.test(row.original_path)) {
      const original = await readFile(join(this.directory, 'originals', row.original_path), 'utf8').catch(error => {
        if ((error as NodeJS.ErrnoException).code === 'ENOENT') return undefined
        throw error
      })
      if (original !== undefined) {
        storedKey = contentKey(JSON.parse(original))
        await sql.query("UPDATE versions SET metadata=json_set(metadata,'$.content_key',$2) WHERE id=$1", [versionId, storedKey])
      }
    }
    return storedKey === key ? { id: versionId } : undefined
  }

  async refreshParticipants(input: Pick<ImportInput, 'provider' | 'account'>, participants: ImportInput['participants']) {
    return this.db.transaction(async sql => {
      for (const person of participants) await this.resolveParticipant(sql, input, person)
    })
  }

  private async resolveParticipant(sql: Sql, input: Pick<ImportInput, 'provider' | 'account'>, person: ImportInput['participants'][number]): Promise<string> {
    const existing = (await sql.query('SELECT * FROM identities WHERE provider=$1 AND account=$2 AND external_id=$3', [input.provider, input.account, person.external_id]))[0]
    const emailData = { email: person.email?.toLowerCase() ?? null, email_status: person.email ? 'verified' : person.email_status ?? 'missing',
      email_source: person.email_source ?? null, email_candidates: person.email_candidates ?? [] }
    if (existing) {
      const entity = await requireEntity(sql, existing.person_id, 'person')
      const data = { ...entity.data }
      // A provider-verified email replaces an AI inference, never a human correction.
      if (!data.manual_email && (!data.email || data.email === person.email?.toLowerCase() || (data.email_source === 'ai_auto_confirmed' && person.email))) Object.assign(data, emailData)
      if (person.identity_verified) { data.identity_verified = true; data.identity_status = 'verified' }
      // A provider read without a display name ("Sin identificar") must not rename a profile that already has one.
      const name = isPlaceholderName(person.name) && !isPlaceholderName(entity.title) ? entity.title : person.name
      if (canonical(data) !== canonical(entity.data) || (!data.manual_title && name && entity.title !== name)) {
        await sql.query('UPDATE entities SET title=$2,data=$3,updated_at=now() WHERE id=$1', [entity.id, data.manual_title ? entity.title : name || entity.title, JSON.stringify(data)])
        await audit(sql, entity.id, 'identity.refreshed', `connector:${input.provider}`, entity.data, data)
      }
      await sql.query('UPDATE identities SET display_name=$4,email=COALESCE($5,email),verified=(verified OR $6) WHERE provider=$1 AND account=$2 AND external_id=$3',
        [input.provider, input.account, person.external_id, isPlaceholderName(person.name) ? existing.display_name : person.name, person.email ?? null, person.identity_verified])
      if (data.email && data.email !== entity.data.email) return (await unifyByEmail(sql, entity.id, `connector:${input.provider}`, { reason: 'provider_email' })).person_id
      return existing.person_id as string
    }
    if (person.person_id) await requireEntity(sql, person.person_id, 'person')
    const personId = person.person_id ?? randomUUID()
    if (!person.person_id) await sql.query('INSERT INTO entities(id,kind,title,data) VALUES($1,\'person\',$2,$3)',
      [personId, person.name || 'Participante sin identificar', JSON.stringify({ ...emailData, identity_verified: person.identity_verified, identity_status: person.identity_verified ? 'verified' : 'unresolved' })])
    await sql.query('INSERT INTO identities(provider,account,external_id,person_id,display_name,email,verified) VALUES($1,$2,$3,$4,$5,$6,$7)',
      [input.provider, input.account, person.external_id, personId, person.name, person.email ?? null, person.identity_verified])
    // The same verified email arriving under a new external ID (a second account, a document label) joins the existing profile.
    if (emailData.email) return (await unifyByEmail(sql, personId, `connector:${input.provider}`, { reason: 'provider_email' })).person_id
    return personId
  }

  async fragments(entityId: string, opts: { version_id?: string; person_id?: string; project_id?: string; limit?: number; offset?: number } = {}) {
    await requireEntity(this.db, entityId)
    const limit = Math.min(Math.max(opts.limit ?? 100, 1), 200), offset = Math.max(opts.offset ?? 0, 0)
    const where = `${visibleFragment("f.id")} AND s.entity_id=$1 AND f.version_id=COALESCE($2,s.current_version_id)
      AND ($3 IS NULL OR f.speaker_id=$3)
      AND ($4 IS NULL OR EXISTS(SELECT 1 FROM fragment_projects fp WHERE fp.fragment_id=f.id AND fp.project_id=$4))`
    const params = [entityId, opts.version_id ?? null, opts.person_id ?? null, opts.project_id ?? null]
    const items = await this.db.query(`SELECT f.*,p.title AS speaker_name,p.data->>'email' AS speaker_email,p.data->>'email_status' AS speaker_email_status,
      COALESCE((SELECT json_group_array(fp.project_id) FROM fragment_projects fp WHERE fp.fragment_id=f.id AND ${visibleProject("fp.project_id")}),'[]') AS "project_ids:json",
      s.entity_id,s.url,(s.current_version_id=f.version_id) AS "current:bool" FROM fragments f JOIN versions v ON v.id=f.version_id
      JOIN sources s ON s.id=v.source_id LEFT JOIN entities p ON p.id=f.speaker_id WHERE ${where} ORDER BY f.ordinal LIMIT $5 OFFSET $6`, [...params, limit, offset])
    const total = (await this.db.query(`SELECT count(*) AS total FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE ${where}`, params))[0]!.total
    const speakers = await this.db.query(`SELECT p.id,p.title,p.data->>'email' AS email,p.data->>'email_status' AS email_status,count(*) AS fragments
      FROM fragments f JOIN sources s ON s.entity_id=$1 AND f.version_id=COALESCE($2,s.current_version_id)
      JOIN entities p ON p.id=f.speaker_id GROUP BY p.id ORDER BY p.title`, [entityId, opts.version_id ?? null])
    return { items, total, limit, offset, speakers }
  }

  async original(versionId: string): Promise<unknown> {
    const row = (await this.db.query('SELECT original_path FROM versions WHERE id=$1', [parse(id, versionId)]))[0]
    check(row, 'Versión inexistente', 404)
    check(/^[a-f0-9]{64}\.json$/.test(row.original_path), 'Ruta de original inválida')
    return JSON.parse(await readFile(join(this.directory, 'originals', row.original_path), 'utf8'))
  }

  async addRecord(collectionId: string, raw: unknown, origin = 'manual') {
    const input = parse(recordInput, raw)
    return this.db.transaction(async sql => {
      const collection = await requireWritableEntity(sql, collectionId, "collection")
      const fields = parse(fieldsSchema, collection.data.fields)
      await this.validateValues(sql, fields, input.values)
      await validateEvidence(sql, input.evidence_ids)
      const row = (await sql.query(`INSERT INTO collection_records(id,collection_id,"values",schema_version,idempotency_key,origin)
        VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(collection_id,idempotency_key) DO UPDATE SET idempotency_key=excluded.idempotency_key RETURNING *`,
        [randomUUID(), collectionId, JSON.stringify(input.values), collection.data.schema_version ?? 1, input.idempotency_key ?? null, origin]))[0]!
      for (const ev of new Set(input.evidence_ids)) await sql.query('INSERT INTO record_evidence VALUES($1,$2) ON CONFLICT DO NOTHING', [row.id, ev])
      await audit(sql, collectionId, 'record.added', origin, null, { record_id: row.id })
      return row
    })
  }

  /** `evidence_ids` omitted keeps the stored evidence; an explicit list (even empty) replaces it. */
  async updateRecord(recordId: string, raw: unknown, origin = 'user') {
    const input = parse(recordInput.extend({ evidence_ids: recordInput.shape.evidence_ids.unwrap().optional() }), raw)
    return this.db.transaction(async sql => {
      const row = (await sql.query('SELECT * FROM collection_records WHERE id=$1', [parse(id, recordId)]))[0]
      check(row, 'Registro inexistente', 404)
      const collection = await requireWritableEntity(sql, row.collection_id, "collection")
      await this.validateValues(sql, parse(fieldsSchema, collection.data.fields), input.values)
      if (input.evidence_ids) {
        await validateEvidence(sql, input.evidence_ids)
        await sql.query('DELETE FROM record_evidence WHERE record_id=$1', [recordId])
        for (const ev of new Set(input.evidence_ids)) await sql.query('INSERT INTO record_evidence VALUES($1,$2)', [recordId, ev])
      }
      await audit(sql, collection.id, 'record.updated', origin, row.values, input.values)
      return (await sql.query(`UPDATE collection_records SET "values"=$2,origin='manual',updated_at=clock_timestamp() WHERE id=$1 RETURNING *`, [recordId, JSON.stringify(input.values)]))[0]
    })
  }

  private async validateValues(sql: Sql, fields: CollectionField[], values: Record<string, unknown>) {
    check(Object.keys(values).every(key => fields.some(f => f.key === key)), 'El registro contiene campos no definidos')
    for (const field of fields) {
      const value = values[field.key]
      if (value === undefined || value === null || value === '') { check(!field.required, `Falta el campo ${field.label}`); continue }
      if (field.type === 'text') check(typeof value === 'string', `${field.label} requiere texto`)
      if (field.type === 'number') check(typeof value === 'number' && Number.isFinite(value), `${field.label} requiere un número`)
      if (field.type === 'boolean') check(typeof value === 'boolean', `${field.label} requiere verdadero/falso`)
      if (field.type === 'date') parse(z.iso.date(), value)
      if (field.type === 'datetime') parse(z.iso.datetime({ offset: true }), value)
      if (field.type === "entity") await requireWritableEntity(sql, parse(id, value))
    }
  }

  async records(collectionId: string, limit = 100, offset = 0, filter: Record<string, unknown> = {}) {
    await requireEntity(this.db, collectionId, 'collection')
    const params = [collectionId, JSON.stringify(filter)]
    const items = await this.db.query(`SELECT r.*,COALESCE((SELECT json_group_array(re.fragment_id) FROM record_evidence re WHERE re.record_id=r.id),'[]') AS "evidence_ids:json",
      EXISTS(SELECT 1 FROM record_evidence re JOIN fragments f ON f.id=re.fragment_id JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE re.record_id=r.id AND s.current_version_id<>v.id) AS "stale:bool"
      FROM collection_records r WHERE collection_id=$1 AND jsonb_contains(r."values",$2) ORDER BY created_at DESC,id LIMIT $3 OFFSET $4`, [...params, Math.min(limit, 200), offset])
    const total = (await this.db.query(`SELECT count(*) AS total FROM collection_records WHERE collection_id=$1 AND jsonb_contains("values",$2)`, params))[0]!.total
    return { items, total, limit, offset }
  }

  async enqueue(kind: string, payload: unknown, key: string, sql: Sql = this.db) {
    const row = (await sql.query(`INSERT INTO jobs(id,kind,payload,dedupe_key) VALUES($1,$2,$3,$4)
      ON CONFLICT(dedupe_key) WHERE state IN ('queued','running','waiting') DO UPDATE SET dedupe_key=excluded.dedupe_key RETURNING *`, [randomUUID(), kind, JSON.stringify(payload), key]))[0]!
    // Inside an explicit transaction the caller wakes the loop after commit; waking now could be observed before it.
    if (sql === this.db) this.changed()
    return row
  }
}
