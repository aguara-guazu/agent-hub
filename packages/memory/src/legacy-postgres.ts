// One-way import of a PostgreSQL memory (schema versions 1–4) into the SQLite file.
// The PostgreSQL cluster, its data directory and the `database` credential are never modified;
// the SQLite file only appears at its final path after every table count and foreign key verifies.
import { createHash, randomUUID } from "node:crypto"
import { closeSync, createReadStream, existsSync, fsyncSync, linkSync, lstatSync, openSync, readFileSync, readSync, readdirSync, realpathSync, rmSync, statSync, unlinkSync, writeFileSync, writeSync, type BigIntStats } from "node:fs"
import { open, stat } from "node:fs/promises"
import { basename, dirname, join, resolve } from "node:path"
import pg from 'pg'
import { MemoryDatabase, storageConverter } from './database.js'
import { acquireDataOpenPermit, acquireFileLock, acquireFileLocks, acquireSharedLocks, dataLockEpochValue, dataLockHeldByCurrentProcess } from "./file-lock.js"
import { restoreStateBlock } from "./restore-state.js"
import { fsyncDirectorySync, renameWithRetrySync } from "./durable-fs.js"
import { fstatFileIdentity, identityFromBigIntStats, lstatFileIdentity, sameDurableIdentity, type DurableFileIdentity } from "./migration-identity.js"
import type { Vault } from './config.js'
import { startManagedDatabase, stopManagedDatabase } from './runtime.js'

export const DATABASE_FILE = 'memory.sqlite'
const MIGRATING_FILE = 'memory.sqlite.migrating'
const STATE_FILE = 'migration.json'
const CONSUMED_STATE_FILE = `${STATE_FILE}.consumed`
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
  attempt_id: string
  dev: string
  ino: string
  sha256?: string
  verify_sha?: boolean
  /** Temporary link created before publication; used only to recover an interrupted link. */
  temp_path?: string
  temp_dev?: string
  temp_ino?: string
}

export interface PublicationIntent {
  attempt_id: string
  temp_path: string
  temp_dev: string
  temp_ino: string
  /** Copy-route staging file in the destination directory. */
  staging_path?: string
  staging_dev?: string
  staging_ino?: string
  sha256?: string
}

export interface MigrationState {
  state: "running" | "failed" | "completed" | "verified"
  started_at: string; updated_at: string; attempts: number
  table?: string; copied: number; total: number
  tables: Record<string, number>
  error?: string; detail?: string; next_attempt_at?: string
  /** Typed error code when the failure has one. */
  error_code?: string
  /** Distinguishes the attempt that owns the final transition. */
  attempt_id?: string
  /** SQLite is published but migration.json could not be synced yet. */
  state_sync_pending?: boolean
  /** physical identity published for the first-open verification. */
  published_dev?: string
  published_ino?: string
  /** SHA-256 of the published copy, kept after the first open. */
  verified_sha256?: string
  /** Pre-publication state for the copy/link protocol. Never a public identity. */
  publication_intent?: PublicationIntent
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

const TEMP_NAME = /^memory\.sqlite\.migrating-\d+-(.+)$/
const STAGING_NAME = /^memory\.sqlite\.staging-(.+)$/
const HEX_SHA256 = /^[0-9a-f]{64}$/

function validAttemptId(value: unknown): value is string {
  return typeof value === "string" && /^[A-Za-z0-9-]+$/.test(value)
}

function validSha256(value: unknown): value is string {
  return typeof value === "string" && HEX_SHA256.test(value)
}

function validateTemporaryName(directory: string, path: string, attemptId: string, kind: "temp" | "staging"): string {
  if (dirname(resolve(path)) !== resolve(directory)) throw migrationStateUnreadable(`${kind}_path`)
  const match = (kind === "temp" ? TEMP_NAME : STAGING_NAME).exec(basename(path))
  if (!match || match[1] !== attemptId) throw migrationStateUnreadable(`${kind}_path`)
  const destination = databaseFile(directory)
  if (resolve(path) === resolve(destination) || SIDECAR_SUFFIXES.some(suffix => resolve(path) === resolve(`${destination}${suffix}`))) {
    throw migrationStateUnreadable(`${kind}_path`)
  }
  return path
}

function readMigrationStateUncached(directory: string): MigrationState | null {
  const path = join(directory, STATE_FILE)
  let raw: string
  try {
    raw = readFileSync(path, "utf8")
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw migrationStateUnreadable(`lectura: ${error instanceof Error ? error.message : String(error)}`)
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch (error) {
    throw migrationStateUnreadable(`parseo: ${error instanceof Error ? error.message : String(error)}`)
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw migrationStateUnreadable("contenido")
  const record = parsed as Record<string, unknown>
  const state = record.state
  if (state !== "running" && state !== "failed" && state !== "completed" && state !== "verified") throw migrationStateUnreadable("estado")
  const hasOwn = (object: object, key: string): boolean => Object.prototype.hasOwnProperty.call(object, key)
  const identityField = (value: unknown, field: string, allowZero = false): string => {
    if (typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && (allowZero || value !== 0)) return String(value)
    if (typeof value === "string" && /^\d+$/.test(value) && (allowZero || value !== "0")) return value
    throw migrationStateUnreadable(field)
  }
  const normalized: MigrationState = { ...(record as unknown as MigrationState), state }
  if (hasOwn(record, "attempt_id")) {
    if (!validAttemptId(record.attempt_id)) throw migrationStateUnreadable("attempt_id")
    normalized.attempt_id = record.attempt_id
  }
  const hasPublishedDev = hasOwn(record, "published_dev")
  const hasPublishedIno = hasOwn(record, "published_ino")
  if (hasPublishedDev !== hasPublishedIno) throw migrationStateUnreadable("published_identity")
  if (hasPublishedDev) {
    normalized.published_dev = identityField(record.published_dev, "published_dev")
    normalized.published_ino = identityField(record.published_ino, "published_ino")
  }
  if (hasOwn(record, "verified_sha256")) {
    if (!validSha256(record.verified_sha256)) throw migrationStateUnreadable("verified_sha256")
    normalized.verified_sha256 = record.verified_sha256
  }
  if (hasOwn(record, "pending_verification")) {
    const raw = record.pending_verification
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) throw migrationStateUnreadable("pending_verification")
    const pending = raw as Record<string, unknown>
    if (typeof pending.path !== "string" || !pending.path) throw migrationStateUnreadable("pending_verification.path")
    if (!validAttemptId(pending.attempt_id)) throw migrationStateUnreadable("pending_verification.attempt_id")
    const normalizedPending: PendingVerification = {
      ...(pending as unknown as PendingVerification),
      path: pending.path,
      attempt_id: pending.attempt_id,
      dev: identityField(pending.dev, "pending_verification.dev"),
      ino: identityField(pending.ino, "pending_verification.ino"),
    }
    const hasTempPath = hasOwn(pending, "temp_path")
    const hasTempDev = hasOwn(pending, "temp_dev")
    const hasTempIno = hasOwn(pending, "temp_ino")
    if (hasTempPath !== hasTempDev || hasTempPath !== hasTempIno) {
      throw migrationStateUnreadable("pending_verification.temp_identity")
    }
    if (hasTempPath) {
      if (typeof pending.temp_path !== "string") throw migrationStateUnreadable("pending_verification.temp_path")
      normalizedPending.temp_path = validateTemporaryName(directory, pending.temp_path, pending.attempt_id, "temp")
      normalizedPending.temp_dev = identityField(pending.temp_dev, "pending_verification.temp_dev")
      normalizedPending.temp_ino = identityField(pending.temp_ino, "pending_verification.temp_ino")
    }
    if (hasOwn(pending, "verify_sha")) {
      if (typeof pending.verify_sha !== "boolean") throw migrationStateUnreadable("pending_verification.verify_sha")
      normalizedPending.verify_sha = pending.verify_sha
    }
    if (hasOwn(pending, "sha256")) {
      if (!validSha256(pending.sha256)) throw migrationStateUnreadable("pending_verification.sha256")
      normalizedPending.sha256 = pending.sha256
    }
    if (normalizedPending.verify_sha === true && !normalizedPending.sha256) throw migrationStateUnreadable("pending_verification.sha256")
    if (normalizedPending.sha256 && normalizedPending.verify_sha !== true) throw migrationStateUnreadable("pending_verification.verify_sha")
    normalized.pending_verification = normalizedPending
  }
  if (hasOwn(record, "publication_intent")) {
    const raw = record.publication_intent
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) throw migrationStateUnreadable("publication_intent")
    const intent = raw as Record<string, unknown>
    if (!validAttemptId(intent.attempt_id)) throw migrationStateUnreadable("publication_intent.attempt_id")
    if (typeof intent.temp_path !== "string") throw migrationStateUnreadable("publication_intent.temp_path")
    const normalizedIntent: PublicationIntent = {
      attempt_id: intent.attempt_id,
      temp_path: validateTemporaryName(directory, intent.temp_path, intent.attempt_id, "temp"),
      temp_dev: identityField(intent.temp_dev, "publication_intent.temp_dev"),
      temp_ino: identityField(intent.temp_ino, "publication_intent.temp_ino"),
    }
    if (hasOwn(intent, "staging_path")) {
      if (typeof intent.staging_path !== "string") throw migrationStateUnreadable("publication_intent.staging_path")
      normalizedIntent.staging_path = validateTemporaryName(directory, intent.staging_path, intent.attempt_id, "staging")
    }
    if (hasOwn(intent, "staging_dev")) normalizedIntent.staging_dev = identityField(intent.staging_dev, "publication_intent.staging_dev")
    if (hasOwn(intent, "staging_ino")) normalizedIntent.staging_ino = identityField(intent.staging_ino, "publication_intent.staging_ino")
    if (hasOwn(intent, "sha256")) {
      if (!validSha256(intent.sha256)) throw migrationStateUnreadable("publication_intent.sha256")
      normalizedIntent.sha256 = intent.sha256
    }
    if (normalizedIntent.staging_path && (normalizedIntent.staging_dev === undefined || normalizedIntent.staging_ino === undefined || !normalizedIntent.sha256)) {
      throw migrationStateUnreadable("publication_intent.staging_identity")
    }
    normalized.publication_intent = normalizedIntent
  }
  if (state === "verified") {
    if (!normalized.attempt_id || !normalized.published_dev || !normalized.published_ino) throw migrationStateUnreadable("verified.identity")
    const pending = normalized.pending_verification
    if (!pending || pending.attempt_id !== normalized.attempt_id) throw migrationStateUnreadable("verified.pending")
    if (pending.dev !== normalized.published_dev || pending.ino !== normalized.published_ino) throw migrationStateUnreadable("verified.pending_identity")
    if (pending.verify_sha) {
      if (!pending.sha256 || normalized.verified_sha256 !== pending.sha256) throw migrationStateUnreadable("verified.sha256")
    } else if (normalized.verified_sha256) {
      throw migrationStateUnreadable("verified.sha256_inesperado")
    }
  }
  if (state === "completed" && !normalized.pending_verification) {
    if ((normalized.attempt_id || hasPublishedDev || normalized.verified_sha256)
      && (!normalized.attempt_id || !normalized.published_dev || !normalized.published_ino)) {
      throw migrationStateUnreadable("completed.identity")
    }
  }
  if (state === "completed" && normalized.pending_verification) {
    const pending = normalized.pending_verification
    if (!normalized.attempt_id || pending.attempt_id !== normalized.attempt_id) throw migrationStateUnreadable("completed.pending")
    if (normalized.published_dev && normalized.published_ino
      && (pending.dev !== normalized.published_dev || pending.ino !== normalized.published_ino)) {
      throw migrationStateUnreadable("completed.pending_identity")
    }
    if (normalized.verified_sha256 && (!pending.verify_sha || pending.sha256 !== normalized.verified_sha256)) {
      throw migrationStateUnreadable("completed.sha256")
    }
  }
  return normalized
}

interface MigrationStateSignature { dev: string; ino: string; size: string; mtime_ns: string }
interface MigrationStateCacheEntry { signature: MigrationStateSignature | null; state: MigrationState | null; locked: boolean; epoch: number }

const migrationStateCache = new Map<string, MigrationStateCacheEntry>()

function migrationStateSignature(path: string): MigrationStateSignature | null {
  try {
    const info = statSync(path, { bigint: true })
    if (!info.isFile()) return null
    return {
      dev: info.dev.toString(10),
      ino: info.ino.toString(10),
      size: info.size.toString(10),
      mtime_ns: info.mtimeNs.toString(10),
    }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
}

function sameMigrationSignature(left: MigrationStateSignature | null, right: MigrationStateSignature | null): boolean {
  if (!left || !right) return left === right
  return left.dev === right.dev && left.ino === right.ino && left.size === right.size && left.mtime_ns === right.mtime_ns
}

function invalidateMigrationStateCache(directory: string): void {
  migrationStateCache.delete(resolve(directory))
}

/** Memoized per process, but only without a stat while this process holds the data lock. */
export function migrationState(directory: string): MigrationState | null {
  const key = resolve(directory)
  const locked = dataLockHeldByCurrentProcess(databaseFile(directory))
  const epoch = dataLockEpochValue()
  const cached = migrationStateCache.get(key)
  if (locked && cached?.locked && cached.epoch === epoch) return cached.state
  const signature = migrationStateSignature(join(directory, STATE_FILE))
  if (cached && sameMigrationSignature(cached.signature, signature)) {
    cached.locked = locked
    cached.epoch = epoch
    return cached.state
  }
  const state = readMigrationStateUncached(directory)
  migrationStateCache.set(key, { signature, state, locked, epoch })
  return state
}

function consumedStateMarker(directory: string): string {
  return join(directory, CONSUMED_STATE_FILE)
}

interface ConsumedStateRecord {
  version: 1
  state_file: { dev: string; ino: string; size: string; mtime_ns: string; sha256: string } | null
  database: { dev: string; ino: string; attempt_id: string; sha256?: string } | null
}

function readConsumedState(directory: string): ConsumedStateRecord | null {
  let raw: string
  try {
    raw = readFileSync(consumedStateMarker(directory), "utf8")
  } catch {
    return null
  }
  try {
    const parsed = JSON.parse(raw) as Partial<ConsumedStateRecord>
    if (parsed?.version !== 1) return null
    const stateFile = parsed.state_file
    const database = parsed.database
    if (stateFile !== null && (!stateFile || typeof stateFile !== "object")) return null
    if (database !== null && (!database || typeof database !== "object")) return null
    return { version: 1, state_file: stateFile ?? null, database: database ?? null }
  } catch {
    return null
  }
}

function stateFileIdentity(directory: string): ConsumedStateRecord["state_file"] {
  try {
    const path = join(directory, STATE_FILE)
    const info = statSync(path, { bigint: true })
    if (!info.isFile()) return null
    return {
      dev: info.dev.toString(10),
      ino: info.ino.toString(10),
      size: info.size.toString(10),
      mtime_ns: info.mtimeNs.toString(10),
      sha256: sha256File(path),
    }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
}

function sameStateFileIdentity(
  left: ConsumedStateRecord["state_file"],
  right: ConsumedStateRecord["state_file"],
): boolean {
  if (!left || !right) return left === right
  return left.dev === right.dev && left.ino === right.ino && left.size === right.size
    && left.mtime_ns === right.mtime_ns && left.sha256 === right.sha256
}

function writeConsumedState(directory: string, state: MigrationState, database: DurableFileIdentity | null): void {
  const record: ConsumedStateRecord = {
    version: 1,
    state_file: stateFileIdentity(directory),
    database: database && state.attempt_id
      ? {
          dev: database.dev,
          ino: database.ino,
          attempt_id: state.attempt_id,
          ...(state.verified_sha256 ? { sha256: state.verified_sha256 } : {}),
        }
      : null,
  }
  const path = consumedStateMarker(directory)
  const temp = `${path}.${process.pid}.${randomUUID()}.tmp`
  const fd = openSync(temp, "wx", 0o600)
  try { writeFileSync(fd, JSON.stringify(record)); fsyncSync(fd) } finally { closeSync(fd) }
  try {
    renameWithRetrySync(temp, path)
    fsyncDirectorySync(directory)
  } catch (error) {
    rmSync(temp, { force: true })
    throw error
  }
}

/** Validate the small consumption record without parsing migration.json again. */
function validConsumedState(directory: string, record: ConsumedStateRecord | null = readConsumedState(directory)): ConsumedStateRecord | null {
  if (!record?.database) return null
  const stateFile = stateFileIdentity(directory)
  if (stateFile && !sameStateFileIdentity(stateFile, record.state_file)) return null
  const file = databaseFile(directory)
  const info = lstatFileIdentity(file)
  if (!sameDurableIdentity(info, record.database)) {
    if (!existsSync(file)) {
      throw Object.assign(new Error("legacy_migration_published_missing"), {
        code: "legacy_migration_published_missing", detail: file,
      })
    }
    throw Object.assign(new Error("legacy_import_conflict: la memoria consumida cambió"), {
      code: "legacy_import_conflict", detail: file,
    })
  }
  return record
}

function migrationStateUnreadable(detail: string): Error {
  return Object.assign(new Error("legacy_migration_state_unreadable"), {
    code: "legacy_migration_state_unreadable",
    detail,
  })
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
  const stateExists = existsSync(join(directory, STATE_FILE))
  const consumedExists = existsSync(consumedStateMarker(directory))
  if (!stateExists && !consumedExists) return null
  const consumed = readConsumedState(directory)
  if (consumed?.database && validConsumedState(directory, consumed)) return null
  if (!stateExists) return null
  const current = migrationState(directory)
  if ((current?.state === "completed" || current?.state === "verified") && !current.state_sync_pending) return current
  if (!hasDatabase(directory)) return current
  const marker = await readPublishedLegacyMarker((sql, params) => db.queryWriter(sql, params))
  if (!marker) return current
  return withMigrationStateLock(directory, () => {
    const latest = migrationState(directory)
    if ((latest?.state === "completed" || latest?.state === "verified") && !latest.state_sync_pending) return latest
    const completed: MigrationState = {
      state: latest?.state === "verified" ? "verified" : "completed",
      started_at: latest?.started_at ?? new Date().toISOString(),
      updated_at: new Date().toISOString(),
      attempts: latest?.attempts ?? 0,
      copied: latest?.copied ?? 0,
      total: latest?.total ?? 0,
      tables: (marker.tables && typeof marker.tables === "object" ? marker.tables : latest?.tables ?? {}) as Record<string, number>,
      ...(latest?.attempt_id ? { attempt_id: latest.attempt_id } : {}),
      ...(typeof latest?.published_dev === "string" ? { published_dev: latest.published_dev } : {}),
      ...(typeof latest?.published_ino === "string" ? { published_ino: latest.published_ino } : {}),
      ...(latest?.verified_sha256 ? { verified_sha256: latest.verified_sha256 } : {}),
      ...(latest?.pending_verification ? { pending_verification: latest.pending_verification } : {}),
    }
    try {
      saveState(directory, completed)
      return completed
    } catch {
      return latest
    }
  })
}

function pendingIdentity(pending: PendingVerification, recovered?: DurableFileIdentity | null): DurableFileIdentity | null {
  const dev = pending.dev ?? recovered?.dev
  const ino = pending.ino ?? recovered?.ino
  if (dev === undefined || ino === undefined || dev === "0" || ino === "0") return null
  return { dev, ino }
}

function stateIdentity(state: MigrationState): DurableFileIdentity | null {
  if (state.published_dev === undefined || state.published_ino === undefined) return null
  if (state.published_dev === "0" || state.published_ino === "0") return null
  return { dev: state.published_dev, ino: state.published_ino }
}

function databaseIdentityUnavailable(detail: string): Error {
  return Object.assign(new Error("database_identity_unavailable"), { code: "database_identity_unavailable", detail })
}

function checkDataDirectoryIdentity(directory: string): DurableFileIdentity | null {
  let info: BigIntStats
  try {
    info = statSync(directory, { bigint: true })
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
  if (!info.isDirectory()) throw databaseIdentityUnavailable(directory)
  const identity = identityFromBigIntStats(info)
  if (!identity) throw databaseIdentityUnavailable(directory)
  return identity
}

export function assertDataDirectoryIdentity(directory: string): DurableFileIdentity {
  const identity = checkDataDirectoryIdentity(directory)
  if (!identity) throw databaseIdentityUnavailable(directory)
  return identity
}

/** Remove a temporary only when the path still names the recorded regular file. */
function unlinkTemporaryWithIdentity(
  directory: string,
  path: string,
  expected: DurableFileIdentity,
  error: (detail: string) => Error,
): void {
  const destination = databaseFile(directory)
  if (resolve(path) === resolve(destination) || SIDECAR_SUFFIXES.some(suffix => resolve(path) === resolve(`${destination}${suffix}`))) {
    throw error(`ruta pública protegida: ${path}`)
  }
  let info: BigIntStats
  try {
    info = lstatSync(path, { bigint: true })
  } catch (cause) {
    if ((cause as NodeJS.ErrnoException).code === "ENOENT") return
    throw cause
  }
  const actual = info.isFile() && !info.isSymbolicLink() ? identityFromBigIntStats(info) : null
  if (!sameDurableIdentity(actual, expected)) throw error(`el temporal cambió antes de retirarlo: ${path}`)
  unlinkSync(path)
  fsyncDirectorySync(directory)
}

/**
 * First-open verification from durable state. A pending publication is only
 * admissible before the first open; once `verified`, the sidecars are ours.
 */
export function verifyPublishedMigration(directory: string, state?: MigrationState | null): DurableFileIdentity | null {
  const stateExists = state === undefined ? existsSync(join(directory, STATE_FILE)) : true
  if (state === undefined && !stateExists && !existsSync(consumedStateMarker(directory))) return null
  const consumed = readConsumedState(directory)
  if (consumed?.database) {
    const valid = validConsumedState(directory, consumed)
    if (valid?.database) return valid.database
  }
  if (state === undefined && !stateExists) return null
  const current = state === undefined ? migrationState(directory) : state
  if (!current) return null
  if (current.publication_intent) {
    throw Object.assign(new Error("legacy_import_conflict: la publicación quedó incompleta"), {
      code: "legacy_import_conflict", detail: current.publication_intent.temp_path,
    })
  }
  const file = databaseFile(directory)
  const pending = current.pending_verification
  if (!pending) {
    const identity = stateIdentity(current)
    if (!identity) return null
    const info = lstatFileIdentity(file)
    if (!sameDurableIdentity(info, identity)) {
      throw Object.assign(new Error("legacy_import_conflict: la memoria migrada cambió después de consumirse"), {
        code: "legacy_import_conflict", detail: `dev+ino ${info?.dev ?? "?"}:${info?.ino ?? "?"} != ${identity.dev}:${identity.ino}`,
      })
    }
    return identity
  }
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
  const verified = current.state === "verified"
  if (!verified) {
    const sidecar = SIDECAR_SUFFIXES.find(suffix => existsSync(`${file}${suffix}`))
    if (sidecar) {
      throw Object.assign(new Error("legacy_import_conflict: apareció un archivo lateral antes de abrir la memoria migrada"), {
        code: "legacy_import_conflict", detail: `${file}${sidecar}`,
      })
    }
    throw Object.assign(new Error("legacy_import_conflict: la publicación no está verificada"), {
      code: "legacy_import_conflict", detail: current.state,
    })
  }
  const expected = pendingIdentity(pending)
  if (!expected) {
    throw Object.assign(new Error("legacy_import_conflict: la publicación quedó sin identidad durable"), {
      code: "legacy_import_conflict", detail: pending.path,
    })
  }
  const info = lstatFileIdentity(file)
  if (!sameDurableIdentity(info, expected)) {
    throw Object.assign(new Error("legacy_import_conflict: la memoria migrada cambió antes de abrirse"), {
      code: "legacy_import_conflict", detail: `dev+ino ${info?.dev ?? "?"}:${info?.ino ?? "?"} != ${expected.dev}:${expected.ino}`,
    })
  }
  if (pending.verify_sha && !verified) {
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
  return expected
}

/** Under the data exclusive, retire the temporary and verify the published image. */
function recoverAndVerifyPending(directory: string, state: MigrationState): DurableFileIdentity {
  const pending = state.pending_verification
  if (!pending) throw migrationConflict("falta el pendiente de publicación")
  const file = databaseFile(directory)
  if (!existsSync(file)) {
    throw Object.assign(new Error("legacy_migration_published_missing"), {
      code: "legacy_migration_published_missing", detail: file,
    })
  }
  const identity = lstatFileIdentity(file)
  if (!identity) throw databaseIdentityUnavailable(file)
  const expected = pendingIdentity(pending)
  if (!expected || !sameDurableIdentity(identity, expected)) {
    throw migrationConflict(`la identidad publicada no coincide con el pendiente: ${file}`)
  }
  if (state.state !== "verified") {
    const sidecar = SIDECAR_SUFFIXES.find(suffix => existsSync(`${file}${suffix}`))
    if (sidecar) {
      throw Object.assign(new Error("legacy_import_conflict: apareció un archivo lateral antes de abrir la memoria migrada"), {
        code: "legacy_import_conflict", detail: `${file}${sidecar}`,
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
  if (pending.temp_path) {
    let tempPresent = true
    try { lstatSync(pending.temp_path, { bigint: true }) } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") tempPresent = false
      else throw error
    }
    if (tempPresent) {
      const temporaryIdentity = lstatFileIdentity(pending.temp_path)
      const expectedTemporary = pending.temp_dev !== undefined && pending.temp_ino !== undefined
        ? { dev: pending.temp_dev, ino: pending.temp_ino }
        : null
      if (!temporaryIdentity || !expectedTemporary || !sameDurableIdentity(temporaryIdentity, expectedTemporary)) {
        throw migrationConflict(`el temporal no coincide con el pendiente: ${pending.temp_path}`)
      }
      // The identity is durable before the unlink; a crash can resume from nlink=1.
      if (state.published_dev !== identity.dev || state.published_ino !== identity.ino) {
        saveState(directory, { ...state, published_dev: identity.dev, published_ino: identity.ino })
      }
      unlinkTemporaryWithIdentity(directory, pending.temp_path, expectedTemporary, migrationConflict)
    }
  }
  const after = lstatSync(file, { bigint: true })
  if (after.nlink !== 1n) throw migrationConflict(`la publicación conserva enlaces adicionales: ${file}`)
  return verifyPublishedMigration(directory, { ...state, state: "verified", published_dev: identity.dev, published_ino: identity.ino }) ?? identity
}

/** Recover a copy-route publication intent. Implemented below the verification path. */
async function recoverPublicationIntent(directory: string, state: MigrationState): Promise<MigrationState | null> {
  return recoverPublicationIntentImpl(directory, state)
}

/** Fast path for a consumed publication plus the locked verification/transition path. */
export async function verifyPublishedMigrationIfPending(directory: string): Promise<void> {
  const stateExists = existsSync(join(directory, STATE_FILE))
  const consumedExists = existsSync(consumedStateMarker(directory))
  if (!stateExists && !consumedExists) return
  if (consumedExists) {
    const consumed = readConsumedState(directory)
    if (consumed?.database && validConsumedState(directory, consumed)) return
  }
  checkDataDirectoryIdentity(directory)
  if (!stateExists) return
  await withMigrationStateLock(directory, async () => {
    let current = migrationState(directory)
    if (!current) return
    if (current.publication_intent) {
      current = await recoverPublicationIntent(directory, current)
      if (!current) return
    }
    if (!current.pending_verification) {
      if (current.state === "verified") {
        verifyPublishedMigration(directory, current)
        return
      }
      if (current.state === "completed" && current.published_dev && current.published_ino) {
        const identity = verifyPublishedMigration(directory, current)
        if (identity) writeConsumedState(directory, current, identity)
      }
      return
    }
    if (current.state === "verified") {
      verifyPublishedMigration(directory, current)
      return
    }
    const identity = recoverAndVerifyPending(directory, current)
    const next: MigrationState = {
      ...current,
      state: "verified",
      attempt_id: current.attempt_id ?? current.pending_verification.attempt_id,
      published_dev: identity.dev,
      published_ino: identity.ino,
      ...(current.pending_verification.verify_sha ? { verified_sha256: current.pending_verification.sha256 } : {}),
    }
    saveState(directory, next)
  })
}

/** Consume the durable first-open proof only after the service opened successfully. */
export async function consumePublishedMigration(directory: string): Promise<void> {
  const stateExists = existsSync(join(directory, STATE_FILE))
  const consumedExists = existsSync(consumedStateMarker(directory))
  if (!stateExists && !consumedExists) return
  const consumed = readConsumedState(directory)
  if (consumed?.database && validConsumedState(directory, consumed)) return
  if (!stateExists) return
  const current = migrationState(directory)
  if (!current) return
  if (!current.pending_verification) {
    if (current.state === "completed" && current.published_dev && current.published_ino) {
      const identity = verifyPublishedMigration(directory, current)
      if (identity) writeConsumedState(directory, current, identity)
    }
    return
  }
  if (current.state !== "verified") {
    throw Object.assign(new Error("legacy_import_conflict: la publicación no está verificada"), {
      code: "legacy_import_conflict", detail: current.state,
    })
  }
  await withMigrationStateLock(directory, () => {
    const latest = migrationState(directory)
    if (!latest?.pending_verification) return
    if (latest.state !== "verified") {
      throw Object.assign(new Error("legacy_import_conflict: la publicación no está verificada"), {
        code: "legacy_import_conflict", detail: latest.state,
      })
    }
    const file = databaseFile(directory)
    const fd = openSync(file, "r")
    try {
      const identity = fstatFileIdentity(fd)
      if (!identity) throw databaseIdentityUnavailable(file)
      if (identity.dev !== latest.published_dev || identity.ino !== latest.published_ino) {
        throw Object.assign(new Error("legacy_import_conflict: la base abierta no coincide con la publicación verificada"), {
          code: "legacy_import_conflict", detail: file,
        })
      }
      const expectedSha = latest.verified_sha256 ?? (latest.pending_verification.verify_sha ? latest.pending_verification.sha256 : undefined)
      if (expectedSha && sha256Fd(fd) !== expectedSha) {
        throw Object.assign(new Error("legacy_import_conflict: la base abierta no coincide con el SHA verificado"), {
          code: "legacy_import_conflict", detail: file,
        })
      }
      const next: MigrationState = {
        ...latest,
        state: "completed",
        published_dev: identity.dev,
        published_ino: identity.ino,
        ...(expectedSha ? { verified_sha256: expectedSha } : {}),
      }
      delete next.pending_verification
      saveState(directory, next)
      const byPath = lstatFileIdentity(file)
      if (!sameDurableIdentity(byPath, identity)) {
        throw Object.assign(new Error("legacy_import_conflict: la base cambió durante el consumo"), {
          code: "legacy_import_conflict", detail: file,
        })
      }
      writeConsumedState(directory, next, identity)
    } finally {
      closeSync(fd)
    }
  })
}

/**
 * A legitimate restore publishes a new physical identity for the pending first open.
 * `expectedSha256` is the hash recorded by the restore journal: rebinding is only
 * allowed while the public image still matches it.
 */
export function rebindPublishedMigration(directory: string, expectedSha256?: string): void {
  const current = migrationState(directory)
  const pending = current?.pending_verification
  if (!current || !pending) return
  const file = databaseFile(directory)
  if (expectedSha256 !== undefined) {
    const actual = sha256File(file)
    if (actual !== expectedSha256) {
      throw Object.assign(new Error("legacy_import_conflict: la imagen restaurada cambió antes del rebind"), {
        code: "legacy_import_conflict", detail: `sha256 ${actual} != ${expectedSha256}`,
      })
    }
  }
  const identity = lstatFileIdentity(file)
  if (!identity) throw databaseIdentityUnavailable(file)
  const rebound: PendingVerification = {
    ...pending,
    path: file,
    dev: identity.dev,
    ino: identity.ino,
  }
  if (pending.verify_sha) {
    rebound.verify_sha = true
    rebound.sha256 = expectedSha256 ?? sha256File(file)
  }
  delete rebound.temp_path
  delete rebound.temp_dev
  delete rebound.temp_ino
  const next: MigrationState = {
    ...current,
    state: "completed",
    attempt_id: current.attempt_id ?? pending.attempt_id,
    published_dev: identity.dev,
    published_ino: identity.ino,
    pending_verification: rebound,
    ...(rebound.verify_sha && rebound.sha256 ? { verified_sha256: rebound.sha256 } : {}),
  }
  delete next.state_sync_pending
  saveState(directory, next)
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
  // Any state change invalidates the consumed fast-path record and the cache.
  invalidateMigrationStateCache(directory)
  rmSync(consumedStateMarker(directory), { force: true })
  const written: MigrationState = { ...state, updated_at: new Date().toISOString() }
  const temp = `${path}.${process.pid}.${randomUUID()}.tmp`
  const fd = openSync(temp, "wx", 0o600)
  try { writeFileSync(fd, JSON.stringify(written)); fsyncSync(fd) } finally { closeSync(fd) }
  try {
    renameWithRetrySync(temp, path)
    fsyncDirectorySync(directory)
  } catch (error) {
    rmSync(temp, { force: true })
    throw error
  }
  migrationStateCache.set(resolve(directory), {
    signature: migrationStateSignature(path),
    state: written,
    locked: dataLockHeldByCurrentProcess(databaseFile(directory)),
    epoch: dataLockEpochValue(),
  })
}

/** Runs one state transition under the data exclusive, after reading the current state. */
async function withMigrationStateLock<T>(directory: string, action: () => T | Promise<T>): Promise<T> {
  const release = await acquireFileLocks([databaseFile(directory)])
  try {
    return await action()
  } finally {
    await release()
  }
}

function preservePending(next: MigrationState, current: MigrationState | null): MigrationState {
  if (!next.pending_verification && current?.pending_verification) {
    return { ...next, pending_verification: current.pending_verification }
  }
  return next
}

/** Lets the next worker iteration retry a failed migration immediately. */
export async function requestMigrationRetry(directory: string): Promise<void> {
  await withMigrationStateLock(directory, () => {
    const state = migrationState(directory)
    if (state?.state === "failed") saveState(directory, { ...state, next_attempt_at: new Date().toISOString() })
  })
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

function legacyMigrationMutex(directory: string): string {
  return join(directory, "backups", ".legacy-migration.lock")
}

/** one migration per process and physical destination; concurrent callers share the result. */
export function migrateLegacyMemory(directory: string, vault: Vault, signal?: AbortSignal): Promise<MigrationState> {
  const key = migrationKey(directory)
  const existing = activeMigrations.get(key)
  if (existing) return existing
  const start = async (): Promise<MigrationState> => {
    assertDataDirectoryIdentity(directory)
    const current = migrationState(directory)
    if (current?.pending_verification) {
      await verifyPublishedMigrationIfPending(directory)
      const latest = migrationState(directory)
      if (latest?.pending_verification) return latest
    }
    const release = await acquireFileLock(legacyMigrationMutex(directory), { timeoutMs: 600_000 })
    try {
      return await runLegacyMigration(directory, vault, signal)
    } finally {
      await release()
    }
  }
  const promise = start().finally(() => {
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

interface PublishedIdentity {
  dev: string
  ino: string
  sha256?: string
  verifySha: boolean
}

function migrationConflict(detail: string): Error {
  return Object.assign(new Error("legacy_import_conflict: la memoria SQLite de destino apareció o cambió durante la migración; se conservan ambas copias"), {
    code: "legacy_import_conflict", detail,
  })
}

function stagingName(attemptId: string): string {
  return `memory.sqlite.staging-${attemptId}`
}

/** Copy from an already-open descriptor; the path may be replaced concurrently. */
function copyFdToStaging(fd: number, staging: string): { identity: DurableFileIdentity; sha256: string } {
  const out = openSync(staging, "wx", 0o600)
  const hash = createHash("sha256")
  const buffer = Buffer.alloc(1024 * 1024)
  let position = 0
  try {
    for (;;) {
      const bytes = readSync(fd, buffer, 0, buffer.length, position)
      if (bytes <= 0) break
      let written = 0
      while (written < bytes) {
        const chunk = writeSync(out, buffer, written, bytes - written)
        if (chunk <= 0) throw new Error("no se pudo escribir el staging")
        written += chunk
      }
      hash.update(buffer.subarray(0, bytes))
      position += bytes
    }
    fsyncSync(out)
  } finally {
    closeSync(out)
  }
  fsyncDirectorySync(dirname(staging))
  const identity = lstatFileIdentity(staging)
  if (!identity) throw databaseIdentityUnavailable(staging)
  return { identity, sha256: hash.digest("hex") }
}

/**
 * Publish without replacing a destination created by a writer outside the Hub.
 * The copy path is tied to the already-open descriptor of A: replacing A's path
 * after the fstat cannot make us publish B.
 */
function publishMigratedFile(
  temp: string,
  destination: string,
  attemptId: string,
  expectedTemp: DurableFileIdentity,
  onStaged: (intent: PublicationIntent) => void,
): PublishedIdentity {
  const fd = openSync(temp, "r")
  try {
    const tempIdentity = fstatFileIdentity(fd)
    if (!tempIdentity) throw databaseIdentityUnavailable(temp)
    if (!sameDurableIdentity(tempIdentity, expectedTemp)) {
      throw migrationConflict(`el temporal cambió antes de publicar: ${temp}`)
    }
    let linked = false
    try {
      linkSync(temp, destination)
      linked = true
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      if (code === "EEXIST") throw migrationConflict("destino existente")
      if (code !== "EPERM" && code !== "ENOTSUP" && code !== "EXDEV") throw error
    }
    if (linked) {
      const target = lstatFileIdentity(destination)
      if (!sameDurableIdentity(target, tempIdentity)) {
        throw migrationConflict(`la publicación por enlace no coincide con el temporal: ${destination}`)
      }
      return { dev: target!.dev, ino: target!.ino, verifySha: false }
    }
    const staging = join(dirname(destination), stagingName(attemptId))
    if (existsSync(staging)) throw migrationConflict(`staging existente: ${staging}`)
    let staged: { identity: DurableFileIdentity; sha256: string }
    let persisted = false
    try {
      staged = copyFdToStaging(fd, staging)
      onStaged({
        attempt_id: attemptId,
        temp_path: temp,
        temp_dev: expectedTemp.dev,
        temp_ino: expectedTemp.ino,
        staging_path: staging,
        staging_dev: staged.identity.dev,
        staging_ino: staged.identity.ino,
        sha256: staged.sha256,
      })
      persisted = true
      let destinationExists = true
      try { lstatSync(destination, { bigint: true }) } catch (error) {
        if ((error as NodeJS.ErrnoException).code === "ENOENT") destinationExists = false
        else throw error
      }
      if (destinationExists) throw migrationConflict("destino existente")
      renameWithRetrySync(staging, destination)
      fsyncDirectorySync(dirname(destination))
      return { dev: staged.identity.dev, ino: staged.identity.ino, sha256: staged.sha256, verifySha: true }
    } catch (error) {
      if (!persisted) rmSync(staging, { force: true })
      throw error
    }
  } finally {
    closeSync(fd)
  }
}

function revertPublicationIntent(directory: string, state: MigrationState, error: unknown): MigrationState {
  const code = (error as { code?: unknown })?.code
  const next: MigrationState = {
    ...state,
    state: "failed",
    error: error instanceof Error ? error.message : String(error),
    ...(typeof code === "string" ? { error_code: code } : {}),
    attempts: (state.attempts ?? 0) + 1,
    next_attempt_at: new Date().toISOString(),
  }
  delete next.publication_intent
  delete next.pending_verification
  saveState(directory, next)
  return next
}

function verifiedStateFromPublication(
  directory: string,
  state: MigrationState,
  intent: PublicationIntent,
  identity: DurableFileIdentity,
  sha256?: string,
): MigrationState {
  const pending: PendingVerification = {
    path: databaseFile(directory),
    attempt_id: intent.attempt_id,
    dev: identity.dev,
    ino: identity.ino,
    ...(sha256 ? { sha256, verify_sha: true } : {}),
  }
  const next: MigrationState = {
    ...state,
    state: "verified",
    attempt_id: intent.attempt_id,
    published_dev: identity.dev,
    published_ino: identity.ino,
    pending_verification: pending,
    ...(sha256 ? { verified_sha256: sha256 } : {}),
  }
  delete next.publication_intent
  delete next.state_sync_pending
  saveState(directory, next)
  return next
}

/** Copy A to a validated staging name, persist its identity, then rename. */
function publishCopyFromIntent(directory: string, state: MigrationState, intent: PublicationIntent): MigrationState {
  const destination = databaseFile(directory)
  const expectedTemp = { dev: intent.temp_dev, ino: intent.temp_ino }
  const fd = openSync(intent.temp_path, "r")
  let staging: string
  try {
    const tempIdentity = fstatFileIdentity(fd)
    if (!sameDurableIdentity(tempIdentity, expectedTemp)) throw migrationConflict("el temporal cambió antes de rehacer la copia")
    staging = join(directory, stagingName(intent.attempt_id))
    if (existsSync(staging)) rmSync(staging, { force: true })
    const copied = copyFdToStaging(fd, staging)
    const stagedIntent: PublicationIntent = {
      ...intent,
      staging_path: staging,
      staging_dev: copied.identity.dev,
      staging_ino: copied.identity.ino,
      sha256: copied.sha256,
    }
    saveState(directory, { ...state, publication_intent: stagedIntent })
    intent = stagedIntent
    let destinationExists = true
    try { lstatSync(destination, { bigint: true }) } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") destinationExists = false
      else throw error
    }
    if (destinationExists) throw migrationConflict("destino existente")
    renameWithRetrySync(staging, destination)
    fsyncDirectorySync(directory)
    return verifiedStateFromPublication(directory, state, intent, copied.identity, copied.sha256)
  } finally {
    closeSync(fd)
  }
}

async function recoverPublicationIntentImpl(directory: string, state: MigrationState): Promise<MigrationState | null> {
  const intent = state.publication_intent
  if (!intent) return state
  const destination = databaseFile(directory)
  const expectedTemp = { dev: intent.temp_dev, ino: intent.temp_ino }
  const statIdentity = (path: string): { exists: boolean; identity: DurableFileIdentity | null; regular: boolean } => {
    try {
      const info = lstatSync(path, { bigint: true })
      return { exists: true, identity: identityFromBigIntStats(info), regular: info.isFile() && !info.isSymbolicLink() }
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") return { exists: false, identity: null, regular: false }
      throw error
    }
  }
  const dest = statIdentity(destination)
  if (intent.staging_path) {
    const staging = statIdentity(intent.staging_path)
    const expectedStaging = intent.staging_dev !== undefined && intent.staging_ino !== undefined
      ? { dev: intent.staging_dev, ino: intent.staging_ino }
      : null
    if (dest.exists) {
      if (!dest.regular || !dest.identity || !expectedStaging || !sameDurableIdentity(dest.identity, expectedStaging)) {
        throw migrationConflict(`la ruta pública no coincide con el staging registrado: ${destination}`)
      }
      if (staging.exists && expectedStaging) {
        if (staging.identity && sameDurableIdentity(staging.identity, expectedStaging)) {
          rmSync(intent.staging_path, { force: true })
          fsyncDirectorySync(directory)
        }
      }
      return verifiedStateFromPublication(directory, state, intent, dest.identity, intent.sha256)
    }
    if (staging.exists && staging.regular && staging.identity && expectedStaging
      && sameDurableIdentity(staging.identity, expectedStaging) && intent.sha256
      && sha256File(intent.staging_path) === intent.sha256) {
      renameWithRetrySync(intent.staging_path, destination)
      fsyncDirectorySync(directory)
      return verifiedStateFromPublication(directory, state, intent, staging.identity, intent.sha256)
    }
    if (staging.exists) rmSync(intent.staging_path, { force: true })
    const temp = statIdentity(intent.temp_path)
    if (!temp.exists || !temp.regular || !temp.identity || !sameDurableIdentity(temp.identity, expectedTemp)) {
      return revertPublicationIntent(directory, state, migrationConflict("el temporal registrado no está disponible"))
    }
    return publishCopyFromIntent(directory, state, intent)
  }
  if (dest.exists) {
    if (!dest.regular || !dest.identity || !sameDurableIdentity(dest.identity, expectedTemp)) {
      throw migrationConflict(`la ruta pública no coincide con el enlace registrado: ${destination}`)
    }
    const temp = statIdentity(intent.temp_path)
    if (temp.exists) {
      if (!temp.regular || !temp.identity || !sameDurableIdentity(temp.identity, expectedTemp)) {
        throw migrationConflict(`el temporal no coincide con el enlace registrado: ${intent.temp_path}`)
      }
      const pending: PendingVerification = {
        path: destination,
        attempt_id: intent.attempt_id,
        dev: dest.identity.dev,
        ino: dest.identity.ino,
        temp_path: intent.temp_path,
        temp_dev: expectedTemp.dev,
        temp_ino: expectedTemp.ino,
      }
      const next: MigrationState = {
        ...state,
        pending_verification: pending,
        published_dev: dest.identity.dev,
        published_ino: dest.identity.ino,
      }
      delete next.publication_intent
      saveState(directory, next)
      unlinkTemporaryWithIdentity(directory, intent.temp_path, expectedTemp, migrationConflict)
    }
    return verifiedStateFromPublication(directory, state, intent, dest.identity)
  }
  const temp = statIdentity(intent.temp_path)
  if (!temp.exists || !temp.regular || !temp.identity || !sameDurableIdentity(temp.identity, expectedTemp)) {
    return revertPublicationIntent(directory, state, migrationConflict("el temporal registrado no está disponible"))
  }
  try {
    linkSync(intent.temp_path, destination)
  } catch (error) {
    let destAfter: ReturnType<typeof statIdentity>
    try { destAfter = statIdentity(destination) } catch { destAfter = { exists: true, identity: null, regular: false } }
    if (!destAfter.exists) return revertPublicationIntent(directory, state, error)
    throw error
  }
  const pending: PendingVerification = {
    path: destination,
    attempt_id: intent.attempt_id,
    dev: expectedTemp.dev,
    ino: expectedTemp.ino,
    temp_path: intent.temp_path,
    temp_dev: expectedTemp.dev,
    temp_ino: expectedTemp.ino,
  }
  const next: MigrationState = {
    ...state,
    pending_verification: pending,
    published_dev: expectedTemp.dev,
    published_ino: expectedTemp.ino,
  }
  delete next.publication_intent
  saveState(directory, next)
  unlinkTemporaryWithIdentity(directory, intent.temp_path, expectedTemp, migrationConflict)
  return verifiedStateFromPublication(directory, state, intent, expectedTemp)
}

async function runLegacyMigration(directory: string, vault: Vault, signal?: AbortSignal): Promise<MigrationState> {
  assertDataDirectoryIdentity(directory)
  const attemptId = randomUUID()
  const temp = join(directory, `${MIGRATING_FILE}-${process.pid}-${attemptId}`)
  let tempCreated = false
  let target: MemoryDatabase | null = null
  let source: pg.Client | null = null
  let published = false
  let publishAttempted = false
  let publishedIdentity: PublishedIdentity | undefined
  let publicationIntent: PublicationIntent | undefined
  let completedState: MigrationState | null = null
  const started = await withMigrationStateLock(directory, () => {
    const previous = migrationState(directory)
    if (previous?.pending_verification) {
      verifyPublishedMigration(directory, previous)
      return { skip: previous }
    }
    const next: MigrationState = {
      state: "running",
      started_at: new Date().toISOString(),
      updated_at: "",
      attempts: (previous?.attempts ?? 0) + 1,
      copied: 0,
      total: 0,
      tables: {},
      attempt_id: attemptId,
    }
    saveState(directory, next)
    return { state: next }
  })
  if ("skip" in started) return started.skip
  const state = started.state
  const saveProgress = async (): Promise<void> => {
    await withMigrationStateLock(directory, () => {
      const current = migrationState(directory)
      if (current?.pending_verification || current?.state === "completed" || current?.state === "verified") return
      if (current?.attempt_id && current.attempt_id !== state.attempt_id) return
      saveState(directory, state)
    })
  }
  try {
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
    await saveProgress()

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
        await saveProgress()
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
      const temporaryIdentity = lstatFileIdentity(temp)
      if (!temporaryIdentity) throw databaseIdentityUnavailable(temp)
      const intent: PublicationIntent = {
        attempt_id: state.attempt_id!,
        temp_path: temp,
        temp_dev: temporaryIdentity.dev,
        temp_ino: temporaryIdentity.ino,
      }
      const currentAtPublish = migrationState(directory)
      if (currentAtPublish?.pending_verification || currentAtPublish?.publication_intent) {
        throw migrationConflict("ya existe una publicación pendiente")
      }
      saveState(directory, { ...state, state: "running", publication_intent: intent })
      publishAttempted = true
      publicationIntent = intent
      let stagedIntent: PublicationIntent | undefined
      const publishedResult = publishMigratedFile(temp, destination, state.attempt_id!, temporaryIdentity, staged => {
        stagedIntent = staged
        publicationIntent = staged
        saveState(directory, { ...state, state: "running", publication_intent: staged })
      })
      publishedIdentity = publishedResult
      published = true
      if (!publishedResult.verifySha) {
        const pending: PendingVerification = {
          path: destination,
          attempt_id: state.attempt_id!,
          dev: publishedResult.dev,
          ino: publishedResult.ino,
          temp_path: temp,
          temp_dev: temporaryIdentity.dev,
          temp_ino: temporaryIdentity.ino,
        }
        // The identity is durable before the unlink; a crash resumes from nlink=1.
        saveState(directory, { ...state, state: "running", published_dev: publishedResult.dev, published_ino: publishedResult.ino, pending_verification: pending })
        unlinkTemporaryWithIdentity(directory, temp, temporaryIdentity, migrationConflict)
      } else {
        try {
          unlinkTemporaryWithIdentity(directory, temp, temporaryIdentity, migrationConflict)
        } catch (error) {
          published = false
          throw error
        }
      }
      const finalIntent: PublicationIntent = stagedIntent ?? intent
      const verified = verifiedStateFromPublication(directory, { ...state, publication_intent: finalIntent }, finalIntent, publishedResult, publishedResult.sha256)
      completedState = verified
    } finally {
      await release()
    }
    await stopManagedDatabase(directory).catch(() => undefined)
    return completedState!
  } catch (error) {
    const code = (error as { code?: unknown }).code
    const publishedIdentityValue = publishedIdentity
    const publicationIntentValue = publicationIntent
    if (published && publishedIdentityValue && publicationIntentValue) {
      const fallback: MigrationState = {
        ...state,
        state: "verified",
        attempt_id: state.attempt_id!,
        published_dev: publishedIdentityValue.dev,
        published_ino: publishedIdentityValue.ino,
        pending_verification: {
          path: databaseFile(directory),
          attempt_id: state.attempt_id!,
          dev: publishedIdentityValue.dev,
          ino: publishedIdentityValue.ino,
          ...(publishedIdentityValue.sha256 ? { sha256: publishedIdentityValue.sha256, verify_sha: true } : {}),
        },
        ...(publishedIdentityValue.sha256 ? { verified_sha256: publishedIdentityValue.sha256 } : {}),
      }
      delete fallback.publication_intent
      delete fallback.table
      try {
        return await withMigrationStateLock(directory, () => {
          const current = migrationState(directory)
          if (!current) return fallback
          if (current.attempt_id !== state.attempt_id) return current
          if (current.state === "verified" || current.state === "completed") return current
          if (current.pending_verification) {
            const pending = current.pending_verification
            if (pending.attempt_id !== state.attempt_id || pending.dev !== publishedIdentityValue.dev || pending.ino !== publishedIdentityValue.ino) return current
          } else if (!current.publication_intent) {
            return current
          }
          return verifiedStateFromPublication(directory, current, publicationIntentValue, publishedIdentityValue, publishedIdentityValue.sha256)
        })
      } catch (error) {
        if ((error as { code?: string }).code === "legacy_migration_state_unreadable") throw error
        return fallback
      }
    }
    const failed: MigrationState = {
      ...state,
      state: 'failed',
      error: error instanceof Error ? error.message : String(error),
      ...(typeof code === "string" ? { error_code: code } : {}),
      next_attempt_at: new Date(Date.now() + 5 * 60_000).toISOString(),
    }
    if (publishAttempted && publicationIntent) {
      let destinationExists = true
      try { lstatSync(databaseFile(directory), { bigint: true }) } catch (cause) {
        if ((cause as NodeJS.ErrnoException).code === "ENOENT") destinationExists = false
        else destinationExists = true
      }
      if (!destinationExists) {
        try {
          return await withMigrationStateLock(directory, () => {
            const current = migrationState(directory)
            if (!current) return failed
            if (current.attempt_id !== state.attempt_id) return current
            if (current.pending_verification || current.state === "completed" || current.state === "verified") return current
            return revertPublicationIntent(directory, current, error)
          })
        } catch (error) {
          if ((error as { code?: string }).code === "legacy_migration_state_unreadable") throw error
        }
      }
    }
    if (publicationIntent) failed.publication_intent = publicationIntent
    const detail = (error as { detail?: string }).detail
    // name the temporary at most once and only while it exists.
    const details = [detail, tempCreated && existsSync(temp) ? `temp=${temp}` : null].filter((value): value is string => Boolean(value))
    if (details.length) failed.detail = details.join("; ")
    try {
      await withMigrationStateLock(directory, () => {
        const current = migrationState(directory)
        if (current?.pending_verification || current?.state === "completed" || current?.state === "verified") return
        saveState(directory, preservePending(failed, current))
      })
    } catch (error) {
      if ((error as { code?: string }).code === "legacy_migration_state_unreadable") throw error
      // The next startup reports the unreadable state instead of admitting a substitute.
    }
    return failed
  } finally {
    await target?.close().catch(() => undefined)
    if (source) await source.query('ROLLBACK').catch(() => undefined).finally(() => source!.end().catch(() => undefined))
    // A temporary created by this operation is never removed on failure.
  }
}