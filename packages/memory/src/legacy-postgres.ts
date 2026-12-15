// One-way import of a PostgreSQL memory (schema versions 1–4) into the SQLite file.
// The PostgreSQL cluster, its data directory and the `database` credential are never modified;
// the SQLite file only appears at its final path after every table count and foreign key verifies.
import { createHash, randomUUID } from "node:crypto"
import { closeSync, constants as fsConstants, copyFileSync, createReadStream, existsSync, fstatSync, fsyncSync, linkSync, openSync, readFileSync, readSync, readdirSync, realpathSync, rmSync, statSync, unlinkSync, writeFileSync } from "node:fs"
import { open, stat } from "node:fs/promises"
import { dirname, join } from "node:path"
import pg from 'pg'
import { MemoryDatabase, storageConverter } from './database.js'
import { acquireDataOpenPermit, acquireFileLocks, acquireSharedLocks } from "./file-lock.js"
import { restoreStateBlock } from "./restore-state.js"
import { fsyncDirectorySync, renameWithRetrySync } from "./durable-fs.js"
import type { Vault } from './config.js'
import { startManagedDatabase, stopManagedDatabase } from './runtime.js'

export const DATABASE_FILE = 'memory.sqlite'
const MIGRATING_FILE = 'memory.sqlite.migrating'
const STATE_FILE = 'migration.json'
const SIDECAR_SUFFIXES = ["-wal", "-shm", "-journal"] as const
/** Insertion order satisfies foreign keys; checks are also deferred and verified at the end. */
const TABLES = ['entities', 'connectors', 'sources', 'versions', 'identities', 'fragments', 'fragment_projects', 'links', 'evidence', 'link_evidence',
  'embeddings', 'entity_embeddings', 'collection_records', 'record_evidence', 'rules', 'rule_runs', 'jobs', 'settings', 'changes',
  'tasks', 'task_evidence', 'task_events', 'agent_sessions', 'agent_notes'] as const
const BATCH = 2000
/** Columnas agregadas en SQLite después de retirar PostgreSQL: el origen nunca las tuvo y quedan en NULL. */
const SQLITE_ONLY_COLUMNS: Readonly<Record<string, readonly string[]>> = { tasks: ['assignee_account_id', 'due_at'] }
const introducedIn = (table: string) => table === 'entity_embeddings' ? 2
  : ['tasks', 'task_evidence', 'task_events', 'agent_sessions', 'agent_notes'].includes(table) ? 3 : 1

export interface PendingVerification {
  path: string
  dev?: number
  ino?: number
  sha256?: string
  verify_sha?: boolean
}

export interface MigrationState {
  state: 'running' | 'failed' | 'completed'
  started_at: string; updated_at: string; attempts: number
  table?: string; copied: number; total: number
  tables: Record<string, number>
  error?: string; detail?: string; next_attempt_at?: string
  /** SQLite is published but migration.json could not be synced yet. */
  state_sync_pending?: boolean
  /** physical identity published for the first-open verification. */
  published_dev?: number
  published_ino?: number
  /** Durable first-open verification; survives the publishing process. */
  pending_verification?: PendingVerification
}

export function databaseFile(directory: string): string { return join(directory, DATABASE_FILE) }
export function legacyDatabaseUrl(vault: Vault): string | null {
  return process.env.AGENTHUB_MEMORY_DATABASE_URL || vault.read<{ url: string }>('database')?.url || null
}

interface FileEvidence {
  exists: boolean
  size: number
  sha256?: string
}

interface DestinationEvidence extends FileEvidence {
  sidecars: Record<string, FileEvidence>
}

async function fileEvidence(path: string): Promise<FileEvidence> {
  try {
    const info = await stat(path)
    const hash = createHash("sha256")
    for await (const chunk of createReadStream(path)) hash.update(chunk as Buffer)
    return { exists: true, size: info.size, sha256: hash.digest("hex") }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return { exists: false, size: 0 }
    throw error
  }
}

async function destinationEvidence(directory: string): Promise<DestinationEvidence> {
  const file = databaseFile(directory)
  const base = await fileEvidence(file)
  const sidecars: Record<string, FileEvidence> = {}
  for (const suffix of SIDECAR_SUFFIXES) sidecars[suffix] = await fileEvidence(`${file}${suffix}`)
  return { ...base, sidecars }
}

function sameFileEvidence(left: FileEvidence, right: FileEvidence): boolean {
  return left.exists === right.exists && (!left.exists || (left.size === right.size && left.sha256 === right.sha256))
}

function sameDestination(left: DestinationEvidence, right: DestinationEvidence): boolean {
  return sameFileEvidence(left, right) && SIDECAR_SUFFIXES.every(suffix => sameFileEvidence(left.sidecars[suffix]!, right.sidecars[suffix]!))
}

function sidecarsPresent(evidence: DestinationEvidence): boolean {
  return SIDECAR_SUFFIXES.some(suffix => evidence.sidecars[suffix]?.exists)
}

function migrationKey(directory: string): string {
  try { return realpathSync(directory) } catch { return directory }
}

/** The SQLite file only reaches its final path after a verified import; an empty file (opened too early) does not count. */
function hasDatabase(directory: string): boolean {
  try { return statSync(databaseFile(directory)).size > 0 } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return false
    throw error
  }
}

/** absent, or an empty file with no sidecar, is the only migratable destination. */
function destinationIsEmptyOrAbsent(directory: string): boolean {
  const file = databaseFile(directory)
  let size: number
  try { size = statSync(file).size } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return true
    throw error
  }
  if (size !== 0) return false
  return SIDECAR_SUFFIXES.every(suffix => !existsSync(`${file}${suffix}`))
}

/** empty destinations are preserved, never deleted, before migration. */
function quarantineEmptyDestination(directory: string): string | null {
  const file = databaseFile(directory)
  if (!existsSync(file)) return null
  const quarantined = `${file}.empty-${Date.now()}`
  renameWithRetrySync(file, quarantined)
  fsyncDirectorySync(directory)
  return quarantined
}

/** a normal SQLite install has neither a legacy source nor migration state. */
export function hasLegacyMigrationEvidence(directory: string, vault: Vault): boolean {
  return existsSync(join(directory, STATE_FILE)) || Boolean(process.env.AGENTHUB_MEMORY_DATABASE_URL) || vault.has("database")
}

export function needsMigration(directory: string, vault: Vault): boolean {
  const release = acquireDataOpenPermit(databaseFile(directory))
  try {
    // do not open SQLite just to reconcile a migration that never happened.
    if (!hasLegacyMigrationEvidence(directory, vault)) return false
    if (hasDatabase(directory)) return false
    return destinationIsEmptyOrAbsent(directory) && Boolean(legacyDatabaseUrl(vault))
  } finally {
    release()
  }
}

export function migrationState(directory: string): MigrationState | null {
  try { return JSON.parse(readFileSync(join(directory, STATE_FILE), 'utf8')) as MigrationState } catch { return null }
}

type SqlQuery = (sql: string, params?: unknown[]) => Promise<Record<string, unknown>[]>

async function readPublishedLegacyMarker(query: SqlQuery): Promise<Record<string, unknown> | null> {
  try {
    const rows = await query("SELECT value FROM settings WHERE key='legacy_postgres'")
    const value = rows[0]?.value
    if (typeof value === "string") {
      const parsed = JSON.parse(value)
      return parsed && typeof parsed === "object" ? parsed as Record<string, unknown> : null
    }
    return value && typeof value === "object" ? value as Record<string, unknown> : null
  } catch {
    return null
  }
}

/**
 * the published database is the source of truth. The caller passes
 * the already admitted writer so reconciliation never opens a second database.
 */
export async function reconcilePublishedMigration(directory: string, db: MemoryDatabase): Promise<MigrationState | null> {
  const current = migrationState(directory)
  if (current?.state === "completed" && !current.state_sync_pending) return current
  if (!hasDatabase(directory)) return current
  const marker = await readPublishedLegacyMarker((sql, params) => db.queryWriter(sql, params))
  if (!marker) return current
  const completed: MigrationState = {
    state: "completed",
    started_at: current?.started_at ?? new Date().toISOString(),
    updated_at: new Date().toISOString(),
    attempts: current?.attempts ?? 0,
    copied: current?.copied ?? 0,
    total: current?.total ?? 0,
    tables: (marker.tables && typeof marker.tables === "object" ? marker.tables : current?.tables ?? {}) as Record<string, number>,
    ...(typeof current?.published_dev === "number" ? { published_dev: current.published_dev } : {}),
    ...(typeof current?.published_ino === "number" ? { published_ino: current.published_ino } : {}),
    ...(current?.pending_verification ? { pending_verification: current.pending_verification } : {}),
  }
  try {
    saveState(directory, completed)
    return migrationState(directory) ?? completed
  } catch {
    return current
  }
}

/** First-open verification from durable state; a missing destination never creates an empty database. */
export function verifyPublishedMigration(directory: string): void {
  const pending = migrationState(directory)?.pending_verification
  if (!pending) return
  const file = databaseFile(directory)
  if (pending.path !== file) {
    throw Object.assign(new Error("legacy_import_conflict: la ruta de publicación no coincide con el estado pendiente"), {
      code: "legacy_import_conflict", detail: `${pending.path} != ${file}`,
    })
  }
  if (!existsSync(file)) {
    throw Object.assign(new Error("legacy_migration_published_missing"), {
      code: "legacy_migration_published_missing", detail: file,
    })
  }
  const sidecar = SIDECAR_SUFFIXES.find(suffix => existsSync(`${file}${suffix}`))
  if (sidecar) {
    throw Object.assign(new Error("legacy_import_conflict: apareció un archivo lateral antes de abrir la memoria migrada"), {
      code: "legacy_import_conflict", detail: `${file}${sidecar}`,
    })
  }
  if (typeof pending.dev !== "number" || typeof pending.ino !== "number") {
    throw Object.assign(new Error("legacy_import_conflict: la publicación quedó sin identidad durable"), {
      code: "legacy_import_conflict", detail: pending.path,
    })
  }
  const info = statSync(file)
  if (info.dev !== pending.dev || info.ino !== pending.ino) {
    throw Object.assign(new Error("legacy_import_conflict: la memoria migrada cambió antes de abrirse"), {
      code: "legacy_import_conflict", detail: `dev+ino ${info.dev}:${info.ino} != ${pending.dev}:${pending.ino}`,
    })
  }
  if (pending.verify_sha) {
    if (!pending.sha256) {
      throw Object.assign(new Error("legacy_import_conflict: falta el SHA durable de la copia publicada"), {
        code: "legacy_import_conflict", detail: pending.path,
      })
    }
    const sha256 = sha256File(file)
    if (sha256 !== pending.sha256) {
      throw Object.assign(new Error("legacy_import_conflict: la memoria migrada cambió antes de abrirse"), {
        code: "legacy_import_conflict", detail: `sha256 ${sha256} != ${pending.sha256}`,
      })
    }
  }
}

/** Consume the durable first-open proof only after the service opened successfully. */
export function consumePublishedMigration(directory: string): void {
  const current = migrationState(directory)
  if (!current?.pending_verification) return
  const next = { ...current }
  delete next.pending_verification
  try { saveState(directory, next) } catch { /* a failed consume only repeats the verification */ }
}

/** A legitimate restore publishes a new physical identity for the pending first open. */
export function rebindPublishedMigration(directory: string): void {
  const current = migrationState(directory)
  const pending = current?.pending_verification
  if (!pending) return
  const file = databaseFile(directory)
  const info = statSync(file)
  const rebound: PendingVerification = {
    path: file,
    dev: info.dev,
    ino: info.ino,
    ...(pending.verify_sha ? { verify_sha: true, sha256: sha256File(file) } : {}),
  }
  saveState(directory, { ...current, pending_verification: rebound })
}

function sha256Fd(fd: number): string {
  const hash = createHash("sha256")
  const buffer = Buffer.alloc(1024 * 1024)
  let position = 0
  for (;;) {
    const bytes = readSync(fd, buffer, 0, buffer.length, position)
    if (bytes <= 0) break
    hash.update(buffer.subarray(0, bytes))
    position += bytes
  }
  return hash.digest("hex")
}

function sha256File(path: string): string {
  const fd = openSync(path, "r")
  try { return sha256Fd(fd) } finally { closeSync(fd) }
}

function saveState(directory: string, state: MigrationState): void {
  const path = join(directory, STATE_FILE)
  const temp = `${path}.${process.pid}.${randomUUID()}.tmp`
  const fd = openSync(temp, "wx", 0o600)
  try { writeFileSync(fd, JSON.stringify({ ...state, updated_at: new Date().toISOString() })); fsyncSync(fd) } finally { closeSync(fd) }
  try {
    renameWithRetrySync(temp, path)
    fsyncDirectorySync(directory)
  } catch (error) {
    rmSync(temp, { force: true })
    throw error
  }
}

/** Lets the next worker iteration retry a failed migration immediately. */
export function requestMigrationRetry(directory: string): void {
  const state = migrationState(directory)
  if (state?.state === 'failed') saveState(directory, { ...state, next_attempt_at: new Date().toISOString() })
}

export function migrationDue(directory: string): boolean {
  const state = migrationState(directory)
  return state?.state !== 'failed' || !state.next_attempt_at || Date.parse(state.next_attempt_at) <= Date.now()
}

/** Last FATAL line of the managed cluster log: the actionable reason when PostgreSQL does not start. */
async function postgresFailure(directory: string): Promise<string | undefined> {
  const path = join(directory, 'postgres.log')
  if (!existsSync(path)) return undefined
  const file = await open(path, 'r')
  try {
    const { size } = await file.stat()
    const length = Math.min(size, 16_384), buffer = Buffer.alloc(length)
    await file.read(buffer, 0, length, size - length)
    return buffer.toString('utf8').split('\n').reverse().find(line => line.includes('FATAL:'))?.replace(/^.*FATAL:\s*/, '')
  } finally { await file.close() }
}

const activeMigrations = new Map<string, Promise<MigrationState>>()

/** one migration per process and physical destination; concurrent callers share the result. */
export function migrateLegacyMemory(directory: string, vault: Vault, signal?: AbortSignal): Promise<MigrationState> {
  const key = migrationKey(directory)
  const existing = activeMigrations.get(key)
  if (existing) return existing
  const promise = runLegacyMigration(directory, vault, signal).finally(() => {
    if (activeMigrations.get(key) === promise) activeMigrations.delete(key)
  })
  activeMigrations.set(key, promise)
  return promise
}

function processAlive(pid: number): boolean {
  if (!Number.isSafeInteger(pid) || pid <= 0) return true
  try { process.kill(pid, 0); return true } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH"
  }
}

/** stale temporaries are removed only under the destination exclusive and with a dead owner. */
function cleanupAbandonedMigrationTemps(directory: string, current: string): void {
  const pattern = /^memory\.sqlite\.migrating-(\d+)-[0-9a-f-]+?(?:-(?:wal|shm))?$/
  let entries: string[]
  try { entries = readdirSync(directory) } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return
    throw error
  }
  for (const name of entries) {
    const match = pattern.exec(name)
    if (!match) continue
    const path = join(directory, name)
    if (path === current) continue
    if (processAlive(Number(match[1]))) continue
    rmSync(path, { force: true })
  }
}

interface PublishedIdentity { dev: number; ino: number; sha256?: string; verifySha: boolean }

function migrationConflict(detail: string): Error {
  return Object.assign(new Error("legacy_import_conflict: la memoria SQLite de destino apareció o cambió durante la migración; se conservan ambas copias"), {
    code: "legacy_import_conflict", detail,
  })
}

/** publish without replacing a destination created by a writer outside the Hub. */
function publishMigratedFile(temp: string, destination: string): PublishedIdentity {
  let linked = false
  try {
    linkSync(temp, destination)
    linked = true
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code
    if (code === "EEXIST") throw migrationConflict("destino existente")
    if (code !== "EPERM" && code !== "ENOTSUP" && code !== "EXDEV") throw error
  }
  let identity: PublishedIdentity
  if (linked) {
    const source = statSync(temp)
    const target = statSync(destination)
    if (source.dev !== target.dev || source.ino !== target.ino) {
      // never unlink a destination that may belong to another writer.
      throw migrationConflict(`identidad de publicación distinta; destino=${destination}`)
    }
    identity = { dev: target.dev, ino: target.ino, verifySha: false }
  } else {
    // Filesystems without hard links: exclusive creation with the same evidence.
    try {
      copyFileSync(temp, destination, fsConstants.COPYFILE_EXCL)
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "EEXIST") throw migrationConflict("destino existente")
      throw error
    }
    const fd = openSync(destination, "r+")
    try {
      fsyncSync(fd)
      const info = fstatSync(fd)
      const sha256 = sha256Fd(fd)
      const tempSha256 = sha256File(temp)
      const byPath = statSync(destination)
      if (sha256 !== tempSha256 || byPath.dev !== info.dev || byPath.ino !== info.ino) {
        // the destination and the temporary are both preserved.
        throw migrationConflict(`la copia publicada no coincide con el temporal; destino=${destination}`)
      }
      identity = { dev: info.dev, ino: info.ino, sha256, verifySha: true }
    } finally {
      closeSync(fd)
    }
  }
  const sidecar = SIDECAR_SUFFIXES.find(suffix => existsSync(`${destination}${suffix}`))
  if (sidecar) {
    let info: ReturnType<typeof statSync> | null = null
    try { info = statSync(destination) } catch { /* absent or replaced */ }
    if (info && info.dev === identity.dev && info.ino === identity.ino) {
      // retire our publication by rename, never by unlink.
      const conflictPath = `${destination}.conflict-${Date.now()}`
      renameWithRetrySync(destination, conflictPath)
      fsyncDirectorySync(dirname(destination))
      let renamed: ReturnType<typeof statSync> | null = null
      try { renamed = statSync(conflictPath) } catch { /* already gone */ }
      if (!renamed || renamed.dev !== identity.dev || renamed.ino !== identity.ino) {
        throw migrationConflict(`apareció ${destination}${sidecar}; publicación retirada=${conflictPath} con identidad no verificada`)
      }
    }
    throw migrationConflict(`apareció ${destination}${sidecar}`)
  }
  return identity
}

async function runLegacyMigration(directory: string, vault: Vault, signal?: AbortSignal): Promise<MigrationState> {
  const previous = migrationState(directory)
  const state: MigrationState = { state: 'running', started_at: new Date().toISOString(), updated_at: '', attempts: (previous?.attempts ?? 0) + 1, copied: 0, total: 0, tables: {} }
  const temp = join(directory, `${MIGRATING_FILE}-${process.pid}-${randomUUID()}`)
  let tempCreated = false
  let target: MemoryDatabase | null = null
  let source: pg.Client | null = null
  let published = false
  let publishAttempted = false
  let publishedIdentity: PublishedIdentity | undefined
  let pendingVerification: PendingVerification | undefined
  try {
    saveState(directory, state)
    const url = legacyDatabaseUrl(vault)
    // the initial fingerprint is taken under the destination shared lock.
    const releaseShared = await acquireSharedLocks([databaseFile(directory)])
    let initialDestination: DestinationEvidence
    try { initialDestination = await destinationEvidence(directory) } finally { await releaseShared() }
    if (!destinationIsEmptyOrAbsent(directory)) {
      throw migrationConflict("destino existente")
    }
    if (initialDestination.exists) {
      // preserve an empty destination under the exclusive before migrating.
      const releaseEmpty = await acquireFileLocks([databaseFile(directory)])
      try {
        if (!destinationIsEmptyOrAbsent(directory)) throw migrationConflict("destino existente")
        const quarantined = quarantineEmptyDestination(directory)
        if (quarantined) {
          // a foreign writer may have filled the empty file before the rename.
          const file = databaseFile(directory)
          let empty = false
          try { empty = statSync(quarantined).size === 0 } catch { /* the conflict below preserves the path */ }
          const sidecar = SIDECAR_SUFFIXES.find(suffix => existsSync(`${file}${suffix}`))
          if (!empty || sidecar) {
            try { linkSync(quarantined, file) } catch { /* EEXIST or no hard links leaves both copies */ }
            fsyncDirectorySync(directory)
            throw Object.assign(new Error("legacy_import_empty_quarantine_not_empty"), {
              code: "legacy_import_empty_quarantine_not_empty",
              detail: `${quarantined}${sidecar ? `; sidecar=${file}${sidecar}` : ""}`,
            })
          }
        }
      } finally {
        await releaseEmpty()
      }
      const recheck = await acquireSharedLocks([databaseFile(directory)])
      try { initialDestination = await destinationEvidence(directory) } finally { await recheck() }
    }
    // Each operation owns its temporary. Never remove another migrator's file.
    closeSync(openSync(temp, "wx", 0o600))
    tempCreated = true
    if (!url) throw new Error('No hay una base PostgreSQL configurada para migrar')
    try { await startManagedDatabase(directory, true) } catch { /* the connection attempt below reports the reason */ }
    source = new pg.Client({ connectionString: url, connectionTimeoutMillis: 5000, options: '-c search_path=agenthub_memory,public', application_name: 'agenthub-memory-migration' })
    source.on('error', () => undefined)
    try { await source.connect() } catch (error) {
      const fatal = await postgresFailure(directory)
      throw Object.assign(new Error('No se pudo iniciar o conectar el PostgreSQL anterior'), { detail: fatal ?? (error instanceof Error ? error.message : String(error)) })
    }
    // timestamptz as ISO-8601 UTC, the format SQLite stores and compares.
    const types = { getTypeParser: (oid: number, format?: any) => oid === 1184 ? (value: string) => new Date(value).toISOString() : pg.types.getTypeParser(oid, format) }
    const query = async <T = Record<string, any>>(text: string, values: unknown[] = []) => (await source!.query({ text, values, types })).rows as T[]
    await query('BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY')
    const present = new Set((await query<{ table_name: string }>("SELECT table_name FROM information_schema.tables WHERE table_schema='agenthub_memory' AND table_type='BASE TABLE'")).map(r => r.table_name))
    if (!present.has('schema_versions')) throw new Error('La base PostgreSQL no contiene el esquema de memoria esperado (agenthub_memory)')
    const versions = await query<{ version: number }>('SELECT version FROM agenthub_memory.schema_versions ORDER BY version')
    const schemaVersion = versions.at(-1)?.version ?? 0
    if (schemaVersion < 1 || schemaVersion > 4 || versions.length !== schemaVersion || versions.some((row, index) => row.version !== index + 1)) {
      throw new Error('La versión del esquema PostgreSQL no es compatible o su historial está incompleto (se admiten versiones 1–4)')
    }
    const tables = TABLES.filter(table => introducedIn(table) <= schemaVersion)
    const missing = tables.filter(table => !present.has(table))
    if (missing.length) throw new Error(`El esquema PostgreSQL está incompleto; faltan tablas: ${missing.join(', ')}`)
    const unexpected = [...present].filter(table => table !== 'schema_versions' && !tables.some(expected => expected === table))
    if (unexpected.length) throw new Error(`El esquema PostgreSQL contiene tablas incompatibles con su versión: ${unexpected.join(', ')}`)
    for (const table of tables) state.tables[table] = (await query<{ n: number }>(`SELECT count(*)::int AS n FROM ${table}`))[0]!.n
    state.total = Object.values(state.tables).reduce((a, b) => a + b, 0)
    saveState(directory, state)

    target = new MemoryDatabase(temp, { readers: 1 })
    await target.migrate()
    await target.execute('PRAGMA foreign_keys=OFF')
    const sourceColumns = await query<{ table_name: string; column_name: string }>(
      "SELECT table_name,column_name FROM information_schema.columns WHERE table_schema='agenthub_memory' AND is_generated='NEVER'")
    for (const table of tables) {
      signal?.throwIfAborted()
      const expected = (await target.query<{ name: string; type: string }>(`SELECT name,type FROM pragma_table_info('${table}') WHERE name<>'rid'`))
        .filter(column => !(table === 'tasks' && column.name === 'external_site' && schemaVersion < 4) && !SQLITE_ONLY_COLUMNS[table]?.includes(column.name))
      const actual = sourceColumns.filter(column => column.table_name === table).map(column => column.column_name)
      const missingColumns = expected.filter(column => !actual.includes(column.name))
      const extraColumns = actual.filter(name => !expected.some(column => column.name === name))
      if (missingColumns.length || extraColumns.length) throw new Error(`Columnas incompatibles en la tabla PostgreSQL ${table}; faltan: ${missingColumns.map(c => c.name).join(', ') || 'ninguna'}; desconocidas: ${extraColumns.join(', ') || 'ninguna'}`)
      const targetColumns = expected
      const names = targetColumns.map(c => c.name), converters = targetColumns.map(c => storageConverter(c.type))
      const insert = `INSERT INTO ${table}(${names.map(n => `"${n}"`).join(',')}) VALUES(${names.map((_, i) => `$${i + 1}`).join(',')})`
      const select = `SELECT ${names.map(n => table.endsWith('embeddings') && n === 'embedding' ? 'embedding::text AS embedding' : `"${n}"`).join(',')} FROM ${table}`
      state.table = table
      await query(`DECLARE migration_rows NO SCROLL CURSOR FOR ${select}`)
      for (;;) {
        signal?.throwIfAborted()
        const rows = await query(`FETCH ${BATCH} FROM migration_rows`)
        if (!rows.length) break
        const values = rows.map(row => names.map((name, i) => converters[i]!(row[name])))
        await target.transaction(sql => sql.many(insert, values))
        state.copied += rows.length
        saveState(directory, state)
      }
      await query('CLOSE migration_rows')
    }
    await query('COMMIT')
    // Leases belonged to the PostgreSQL-era worker; the job runs again under the new one.
    await target.query("UPDATE jobs SET state='queued',lease_until=NULL,lease_owner=NULL,updated_at=now() WHERE state='running'")
    await target.execute('PRAGMA foreign_keys=ON')
    const violations = await target.query('SELECT * FROM pragma_foreign_key_check LIMIT 5')
    if (violations.length) throw Object.assign(new Error('La copia tiene referencias inconsistentes'), { detail: JSON.stringify(violations) })
    for (const table of tables) {
      const copied = (await target.query<{ n: number }>(`SELECT count(*) AS n FROM ${table}`))[0]!.n
      if (copied !== state.tables[table]) throw Object.assign(new Error('La copia no coincide con el origen'), { detail: `${table}: ${copied} de ${state.tables[table]} filas` })
    }
    const check = (await target.query<{ quick_check: string }>('PRAGMA quick_check'))[0]?.quick_check
    if (check !== 'ok') throw Object.assign(new Error('La verificación de integridad falló'), { detail: check })
    await target.query("INSERT INTO settings(key,value) VALUES('legacy_postgres',$1)", [JSON.stringify({ migrated_at: new Date().toISOString(), schema_version: schemaVersion, tables: state.tables })])
    await target.execute('PRAGMA wal_checkpoint(TRUNCATE)')
    await target.close(); target = null
    await source.end().catch(() => undefined); source = null
    for (const suffix of SIDECAR_SUFFIXES) rmSync(`${temp}${suffix}`, { force: true })
    // revalidate the exact initial evidence under the destination exclusive.
    const release = await acquireFileLocks([databaseFile(directory)])
    try {
      const blocked = restoreStateBlock(databaseFile(directory))
      if (blocked) throw new Error(`restore_open_blocked:${blocked}`)
      cleanupAbandonedMigrationTemps(directory, temp)
      const current = await destinationEvidence(directory)
      if (!sameDestination(initialDestination, current) || current.exists || sidecarsPresent(current)) {
        const relation = !initialDestination.exists ? "apareció" : sameDestination(initialDestination, current) ? "ya existía" : "cambió"
        throw migrationConflict(relation)
      }
      const destination = databaseFile(directory)
      const intent: PendingVerification = { path: destination }
      saveState(directory, { ...state, state: "running", pending_verification: intent })
      publishAttempted = true
      publishedIdentity = publishMigratedFile(temp, destination)
      published = true
      pendingVerification = {
        path: destination,
        dev: publishedIdentity.dev,
        ino: publishedIdentity.ino,
        ...(publishedIdentity.verifySha && publishedIdentity.sha256 ? { sha256: publishedIdentity.sha256, verify_sha: true } : {}),
      }
      saveState(directory, { ...state, state: "running", pending_verification: pendingVerification })
      unlinkSync(temp)
      fsyncDirectorySync(directory)
    } finally {
      await release()
    }
    await stopManagedDatabase(directory).catch(() => undefined)
    const completed: MigrationState = {
      ...state,
      state: "completed",
      ...(publishedIdentity ? { published_dev: publishedIdentity.dev, published_ino: publishedIdentity.ino } : {}),
      ...(pendingVerification ? { pending_verification: pendingVerification } : {}),
    }
    delete completed.table
    try {
      saveState(directory, completed)
      return completed
    } catch {
      // the published database is authoritative; sync on the next startup.
      return { ...completed, state_sync_pending: true }
    }
  } catch (error) {
    if (published) {
      const completed: MigrationState = {
        ...state,
        state: "completed",
        ...(publishedIdentity ? { published_dev: publishedIdentity.dev, published_ino: publishedIdentity.ino } : {}),
      ...(pendingVerification ? { pending_verification: pendingVerification } : {}),
        state_sync_pending: true,
      }
      delete completed.table
      return completed
    }
    const failed: MigrationState = { ...state, state: 'failed', error: error instanceof Error ? error.message : String(error),
      next_attempt_at: new Date(Date.now() + 5 * 60_000).toISOString() }
    const pending = pendingVerification ?? (publishAttempted ? { path: databaseFile(directory) } : undefined)
    if (pending) failed.pending_verification = pending
    const detail = (error as { detail?: string }).detail
    // name the temporary at most once and only while it exists.
    const details = [detail, tempCreated && existsSync(temp) ? `temp=${temp}` : null].filter((value): value is string => Boolean(value))
    if (details.length) failed.detail = details.join("; ")
    saveState(directory, failed)
    return failed
  } finally {
    await target?.close().catch(() => undefined)
    if (source) await source.query('ROLLBACK').catch(() => undefined).finally(() => source!.end().catch(() => undefined))
    // A temporary created by this operation is never removed on failure.
  }
}