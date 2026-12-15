// One-way import of a PostgreSQL memory (schema versions 1–4) into the SQLite file.
// The PostgreSQL cluster, its data directory and the `database` credential are never modified;
// the SQLite file only appears at its final path after every table count and foreign key verifies.
import { createHash, randomUUID } from "node:crypto"
import { closeSync, constants as fsConstants, copyFileSync, createReadStream, existsSync, fsyncSync, linkSync, lstatSync, openSync, readFileSync, readSync, readdirSync, realpathSync, rmSync, statSync, unlinkSync, writeFileSync, type BigIntStats } from "node:fs"
import { open, stat } from "node:fs/promises"
import { dirname, join, resolve } from "node:path"
import pg from 'pg'
import { MemoryDatabase, storageConverter } from './database.js'
import { acquireDataOpenPermit, acquireFileLock, acquireFileLocks, acquireFileLocksSync, acquireSharedLocks } from "./file-lock.js"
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
  dev?: string
  ino?: string
  sha256?: string
  verify_sha?: boolean
  /** Temporary link created before publication; used only to recover an interrupted link. */
  temp_path?: string
  temp_dev?: string
  temp_ino?: string
}

export interface MigrationState {
  state: 'running' | 'failed' | 'completed' | 'verified'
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
  const identityField = (value: unknown, field: string): string => {
    if (typeof value === "number" && Number.isSafeInteger(value) && value >= 0) return String(value)
    if (typeof value === "string" && /^\d+$/.test(value)) return value
    throw migrationStateUnreadable(field)
  }
  const normalized: MigrationState = { ...(record as unknown as MigrationState), state }
  if (hasOwn(record, "published_dev")) normalized.published_dev = identityField(record.published_dev, "published_dev")
  if (hasOwn(record, "published_ino")) normalized.published_ino = identityField(record.published_ino, "published_ino")
  if (hasOwn(record, "pending_verification")) {
    const raw = record.pending_verification
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) throw migrationStateUnreadable("pending_verification")
    const pending = raw as Record<string, unknown>
    if (typeof pending.path !== "string" || !pending.path) throw migrationStateUnreadable("pending_verification.path")
    const normalizedPending: PendingVerification = { ...(pending as unknown as PendingVerification), path: pending.path }
    if (hasOwn(pending, "dev")) normalizedPending.dev = identityField(pending.dev, "pending_verification.dev")
    if (hasOwn(pending, "ino")) normalizedPending.ino = identityField(pending.ino, "pending_verification.ino")
    if (hasOwn(pending, "temp_path")) {
      if (typeof pending.temp_path !== "string" || !pending.temp_path) throw migrationStateUnreadable("pending_verification.temp_path")
      normalizedPending.temp_path = pending.temp_path
    }
    if (hasOwn(pending, "temp_dev")) normalizedPending.temp_dev = identityField(pending.temp_dev, "pending_verification.temp_dev")
    if (hasOwn(pending, "temp_ino")) normalizedPending.temp_ino = identityField(pending.temp_ino, "pending_verification.temp_ino")
    if (hasOwn(pending, "sha256")) {
      if (typeof pending.sha256 !== "string" || !pending.sha256) throw migrationStateUnreadable("pending_verification.sha256")
      normalizedPending.sha256 = pending.sha256
    }
    if (hasOwn(pending, "verify_sha")) {
      if (typeof pending.verify_sha !== "boolean") throw migrationStateUnreadable("pending_verification.verify_sha")
      normalizedPending.verify_sha = pending.verify_sha
    }
    normalized.pending_verification = normalizedPending
  }
  return normalized
}

function consumedStateMarker(directory: string): string {
  return join(directory, CONSUMED_STATE_FILE)
}

/** A consumed publication is cached out-of-band so startup does not read/parse migration.json. */
function hasConsumedStateMarker(directory: string): boolean {
  try {
    const marker = statSync(consumedStateMarker(directory), { bigint: true })
    if (!marker.isFile()) return false
    try {
      const state = statSync(join(directory, STATE_FILE), { bigint: true })
      return state.mtimeNs <= marker.mtimeNs
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") return true
      return false
    }
  } catch { return false }
}

function markConsumedState(directory: string): void {
  try { writeFileSync(consumedStateMarker(directory), "") } catch { /* the state itself remains authoritative */ }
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
      ...(typeof latest?.published_dev === "string" ? { published_dev: latest.published_dev } : {}),
      ...(typeof latest?.published_ino === "string" ? { published_ino: latest.published_ino } : {}),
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

function hardlinkUnsupported(detail: string): Error {
  return Object.assign(new Error("database_hardlink_unsupported"), { code: "database_hardlink_unsupported", detail })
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

/** Remove a temporary only when the path still names the recorded regular file. */
function unlinkTemporaryWithIdentity(
  directory: string,
  path: string,
  expected: DurableFileIdentity,
  error: (detail: string) => Error,
): void {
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

/** Completes an interrupted link publication, but only when the recorded temporary is the second link. */
function recoverPendingTemporary(directory: string, pending: PendingVerification, file: string): DurableFileIdentity | null {
  const info = lstatSync(file, { bigint: true })
  if (!info.isFile() || info.isSymbolicLink()) throw hardlinkUnsupported("el destino no es un archivo regular")
  if (info.nlink <= 1n) return null
  const fileIdentity = identityFromBigIntStats(info)
  const expectedTemporary = pending.temp_dev !== undefined && pending.temp_ino !== undefined && pending.temp_dev !== "0" && pending.temp_ino !== "0"
    ? { dev: pending.temp_dev, ino: pending.temp_ino }
    : null
  if (info.nlink !== 2n || !pending.temp_path || !expectedTemporary || !fileIdentity) {
    throw hardlinkUnsupported(`nlink=${info.nlink}`)
  }
  if (dirname(resolve(pending.temp_path)) !== resolve(directory)) throw hardlinkUnsupported("ruta temporal fuera del directorio")
  let temporary: BigIntStats
  try {
    temporary = lstatSync(pending.temp_path, { bigint: true })
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
    const current = lstatSync(file, { bigint: true })
    if (current.nlink === 1n) return null
    throw hardlinkUnsupported("falta el temporal registrado")
  }
  const temporaryIdentity = temporary.isFile() && !temporary.isSymbolicLink() ? identityFromBigIntStats(temporary) : null
  if (!sameDurableIdentity(temporaryIdentity, expectedTemporary) || !sameDurableIdentity(temporaryIdentity, fileIdentity)) {
    throw hardlinkUnsupported("el segundo enlace no coincide con el temporal registrado")
  }
  unlinkTemporaryWithIdentity(directory, pending.temp_path, expectedTemporary, hardlinkUnsupported)
  const current = lstatSync(file, { bigint: true })
  if (current.nlink !== 1n) throw hardlinkUnsupported(`nlink=${current.nlink}`)
  return fileIdentity
}

/**
 * First-open verification from durable state; a missing destination never creates an empty database.
 * Returns the physical identity when one is available. A `verified` state may use sidecars,
 * because this same base created them; before that transition any sidecar is foreign.
 */
export function verifyPublishedMigration(directory: string, state?: MigrationState | null): DurableFileIdentity | null {
  const current = state === undefined ? migrationState(directory) : state
  const pending = current?.pending_verification
  if (!pending) return null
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
  const verified = current?.state === "verified"
  const recovered = verified ? null : recoverPendingTemporary(directory, pending, file)
  if (!verified) {
    const sidecar = SIDECAR_SUFFIXES.find(suffix => existsSync(`${file}${suffix}`))
    if (sidecar) {
      throw Object.assign(new Error("legacy_import_conflict: apareció un archivo lateral antes de abrir la memoria migrada"), {
        code: "legacy_import_conflict", detail: `${file}${sidecar}`,
      })
    }
  }
  const expected = pendingIdentity(pending, recovered) ?? (verified ? stateIdentity(current!) : null)
  if (expected) {
    const info = lstatFileIdentity(file)
    if (!sameDurableIdentity(info, expected)) {
      throw Object.assign(new Error("legacy_import_conflict: la memoria migrada cambió antes de abrirse"), {
        code: "legacy_import_conflict", detail: `dev+ino ${info?.dev ?? "?"}:${info?.ino ?? "?"} != ${expected.dev}:${expected.ino}`,
      })
    }
  } else if (!pending.verify_sha) {
    throw Object.assign(new Error("legacy_import_conflict: la publicación quedó sin identidad durable"), {
      code: "legacy_import_conflict", detail: pending.path,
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

/** Persist the first-open verification before SQLite can create its own sidecars. */
export async function verifyPublishedMigrationIfPending(directory: string): Promise<void> {
  if (hasConsumedStateMarker(directory)) return
  const initial = migrationState(directory)
  if (!initial?.pending_verification) return
  if (initial.state === "verified") {
    verifyPublishedMigration(directory, initial)
    return
  }
  await withMigrationStateLock(directory, () => {
    const current = migrationState(directory)
    if (!current?.pending_verification) return
    if (current.state === "verified") {
      verifyPublishedMigration(directory, current)
      return
    }
    const identity = verifyPublishedMigration(directory, current)
    const next: MigrationState = {
      ...current,
      state: "verified",
      attempt_id: current.attempt_id ?? randomUUID(),
    }
    if (identity) {
      next.published_dev = identity.dev
      next.published_ino = identity.ino
    } else {
      delete next.published_dev
      delete next.published_ino
    }
    saveState(directory, next)
  })
}

/** Consume the durable first-open proof only after the service opened successfully. */
export async function consumePublishedMigration(directory: string): Promise<void> {
  if (hasConsumedStateMarker(directory)) return
  const initial = migrationState(directory)
  if (!initial?.pending_verification) return
  const consume = (): void => {
    const current = migrationState(directory)
    if (!current?.pending_verification) return
    const identity = verifyPublishedMigration(directory, current)
    const next: MigrationState = { ...current, state: "completed" }
    if (identity) {
      next.published_dev = identity.dev
      next.published_ino = identity.ino
    }
    delete next.pending_verification
    saveState(directory, next)
  }
  // Keep the historical synchronous path when no live provider holds the lock.
  try {
    const release = acquireFileLocksSync([databaseFile(directory)])
    try { consume() } finally { release() }
    return
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    if (message === "snapshot_lock_reentrant") {
      consume()
      return
    }
    if (message !== "snapshot_lock_handles_open") throw error
  }
  await withMigrationStateLock(directory, consume)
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
  const rebound: PendingVerification = {
    ...pending,
    path: file,
    ...(identity ? { dev: identity.dev, ino: identity.ino } : {}),
  }
  if (!identity) {
    delete rebound.dev
    delete rebound.ino
    rebound.verify_sha = true
    rebound.sha256 = expectedSha256 ?? sha256File(file)
  } else if (pending.verify_sha) {
    rebound.verify_sha = true
    rebound.sha256 = expectedSha256 ?? sha256File(file)
  }
  delete rebound.temp_path
  delete rebound.temp_dev
  delete rebound.temp_ino
  const next: MigrationState = {
    ...current,
    state: "completed",
    attempt_id: current.attempt_id ?? randomUUID(),
    pending_verification: rebound,
  }
  delete next.state_sync_pending
  if (identity) {
    next.published_dev = identity.dev
    next.published_ino = identity.ino
  } else {
    delete next.published_dev
    delete next.published_ino
  }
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
  const consumed = state.state === "completed" && !state.pending_verification && !state.state_sync_pending
  if (!consumed) {
    // A stale marker must never hide a new pending publication.
    rmSync(consumedStateMarker(directory), { force: true })
  }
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
  if (consumed) markConsumedState(directory)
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

function samePendingIdentity(left: PendingVerification | undefined, right: PendingVerification | undefined): boolean {
  if (!left || !right) return left === right
  return left.path === right.path
    && left.dev === right.dev
    && left.ino === right.ino
    && left.temp_path === right.temp_path
    && left.temp_dev === right.temp_dev
    && left.temp_ino === right.temp_ino
    && left.sha256 === right.sha256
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

interface PublishedIdentity { dev?: string; ino?: string; sha256?: string; verifySha: boolean }

function migrationConflict(detail: string): Error {
  return Object.assign(new Error("legacy_import_conflict: la memoria SQLite de destino apareció o cambió durante la migración; se conservan ambas copias"), {
    code: "legacy_import_conflict", detail,
  })
}

/** publish without replacing a destination created by a writer outside the Hub. */
function publishMigratedFile(temp: string, destination: string): PublishedIdentity {
  const tempIdentity = lstatFileIdentity(temp)
  let linked = false
  if (tempIdentity) {
    try {
      linkSync(temp, destination)
      linked = true
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code
      if (code === "EEXIST") throw migrationConflict("destino existente")
      if (code !== "EPERM" && code !== "ENOTSUP" && code !== "EXDEV") throw error
    }
  }
  let identity: PublishedIdentity
  if (linked) {
    const source = lstatFileIdentity(temp)
    const target = lstatFileIdentity(destination)
    if (!sameDurableIdentity(source, target) || !target) {
      // never unlink a destination that may belong to another writer.
      throw migrationConflict(`identidad de publicación distinta; destino=${destination}`)
    }
    identity = { dev: target.dev, ino: target.ino, verifySha: false }
  } else {
    // Filesystems without hard links, or without trustworthy identities: exclusive
    // creation plus content verification. Never assume two zero identities match.
    try {
      copyFileSync(temp, destination, fsConstants.COPYFILE_EXCL)
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "EEXIST") throw migrationConflict("destino existente")
      throw error
    }
    const fd = openSync(destination, "r+")
    try {
      fsyncSync(fd)
      const infoIdentity = fstatFileIdentity(fd)
      const sha256 = sha256Fd(fd)
      const tempSha256 = sha256File(temp)
      const byPath = lstatFileIdentity(destination)
      if (sha256 !== tempSha256 || (infoIdentity && byPath && !sameDurableIdentity(infoIdentity, byPath))) {
        // the destination and the temporary are both preserved.
        throw migrationConflict(`la copia publicada no coincide con el temporal; destino=${destination}`)
      }
      const destinationIdentity = infoIdentity ?? byPath
      identity = {
        ...(destinationIdentity ? { dev: destinationIdentity.dev, ino: destinationIdentity.ino } : {}),
        sha256,
        verifySha: true,
      }
    } finally {
      closeSync(fd)
    }
  }
  const sidecar = SIDECAR_SUFFIXES.find(suffix => existsSync(`${destination}${suffix}`))
  if (sidecar) {
    const expected = identity.dev !== undefined && identity.ino !== undefined ? { dev: identity.dev, ino: identity.ino } : null
    const info = lstatFileIdentity(destination)
    if (info && expected && sameDurableIdentity(info, expected)) {
      // retire our publication by rename, never by unlink.
      const conflictPath = `${destination}.conflict-${Date.now()}`
      renameWithRetrySync(destination, conflictPath)
      fsyncDirectorySync(dirname(destination))
      const renamed = lstatFileIdentity(conflictPath)
      if (!sameDurableIdentity(renamed, expected)) {
        throw migrationConflict(`apareció ${destination}${sidecar}; publicación retirada=${conflictPath} con identidad no verificada`)
      }
    }
    throw migrationConflict(`apareció ${destination}${sidecar}`)
  }
  return identity
}

async function runLegacyMigration(directory: string, vault: Vault, signal?: AbortSignal): Promise<MigrationState> {
  const temp = join(directory, `${MIGRATING_FILE}-${process.pid}-${randomUUID()}`)
  let tempCreated = false
  let target: MemoryDatabase | null = null
  let source: pg.Client | null = null
  let published = false
  let publishAttempted = false
  let publishedIdentity: PublishedIdentity | undefined
  let pendingVerification: PendingVerification | undefined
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
      attempt_id: randomUUID(),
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
      const intent: PendingVerification = {
        path: destination,
        temp_path: temp,
        ...(temporaryIdentity ? { temp_dev: temporaryIdentity.dev, temp_ino: temporaryIdentity.ino } : {}),
      }
      const currentAtPublish = migrationState(directory)
      if (currentAtPublish?.pending_verification) {
        verifyPublishedMigration(directory)
        throw migrationConflict("ya existe una publicación pendiente")
      }
      saveState(directory, preservePending({ ...state, state: "running", pending_verification: intent }, currentAtPublish))
      pendingVerification = intent
      publishAttempted = true
      publishedIdentity = publishMigratedFile(temp, destination)
      published = true
      pendingVerification = {
        path: destination,
        ...(publishedIdentity.dev !== undefined && publishedIdentity.ino !== undefined
          ? { dev: publishedIdentity.dev, ino: publishedIdentity.ino }
          : {}),
        temp_path: temp,
        ...(temporaryIdentity ? { temp_dev: temporaryIdentity.dev, temp_ino: temporaryIdentity.ino } : {}),
        ...(publishedIdentity.verifySha && publishedIdentity.sha256 ? { sha256: publishedIdentity.sha256, verify_sha: true } : {}),
      }
      saveState(directory, preservePending({ ...state, state: "running", pending_verification: pendingVerification }, migrationState(directory)))
      if (temporaryIdentity) {
        try {
          unlinkTemporaryWithIdentity(directory, temp, temporaryIdentity, migrationConflict)
        } catch (error) {
          published = false
          throw error
        }
      }
      const info = lstatFileIdentity(destination)
      if (publishedIdentity.dev !== undefined && publishedIdentity.ino !== undefined
        && !sameDurableIdentity(info, { dev: publishedIdentity.dev, ino: publishedIdentity.ino })) {
        published = false
        throw migrationConflict("la identidad publicada cambió antes de finalizar")
      }
      if (pendingVerification.verify_sha && pendingVerification.sha256 && sha256File(destination) !== pendingVerification.sha256) {
        published = false
        throw migrationConflict("el SHA publicado cambió antes de finalizar")
      }
      const currentBeforeComplete = migrationState(directory)
      if (currentBeforeComplete?.pending_verification && !samePendingIdentity(currentBeforeComplete.pending_verification, pendingVerification)) {
        throw migrationConflict("el pendiente cambió durante la finalización")
      }
      const completed: MigrationState = {
        ...state,
        state: "completed",
        ...(publishedIdentity.dev !== undefined && publishedIdentity.ino !== undefined
          ? { published_dev: publishedIdentity.dev, published_ino: publishedIdentity.ino }
          : {}),
        pending_verification: pendingVerification,
      }
      delete completed.table
      saveState(directory, preservePending(completed, currentBeforeComplete))
      completedState = completed
    } finally {
      await release()
    }
    await stopManagedDatabase(directory).catch(() => undefined)
    return completedState!
  } catch (error) {
    if (published) {
      const completed: MigrationState = {
        ...state,
        state: "completed",
        ...(publishedIdentity?.dev !== undefined && publishedIdentity.ino !== undefined
          ? { published_dev: publishedIdentity.dev, published_ino: publishedIdentity.ino }
          : {}),
        ...(pendingVerification ? { pending_verification: pendingVerification } : {}),
        state_sync_pending: true,
      }
      delete completed.table
      try {
        return await withMigrationStateLock(directory, () => {
          const current = migrationState(directory)
          if (!current) return completed
          if (current.attempt_id !== state.attempt_id) return current
          if (!current.pending_verification) return current
          if (current.state === "verified" || current.state === "completed") return current
          if (!pendingVerification || !samePendingIdentity(current.pending_verification, pendingVerification)) return current
          const file = databaseFile(directory)
          const expected = pendingIdentity(current.pending_verification)
          if (expected) {
            const info = lstatFileIdentity(file)
            if (!sameDurableIdentity(info, expected)) return current
          } else if (!current.pending_verification.verify_sha) {
            return current
          }
          if (current.pending_verification.verify_sha) {
            const expectedSha = current.pending_verification.sha256
            if (!expectedSha || sha256File(file) !== expectedSha) return current
          }
          const next: MigrationState = { ...completed, pending_verification: current.pending_verification }
          saveState(directory, next)
          return next
        })
      } catch (error) {
        if ((error as { code?: string }).code === "legacy_migration_state_unreadable") throw error
        return completed
      }
    }
    const failed: MigrationState = { ...state, state: 'failed', error: error instanceof Error ? error.message : String(error),
      ...((error as { code?: unknown }).code !== undefined ? { error_code: String((error as { code?: unknown }).code) } : {}),
      next_attempt_at: new Date(Date.now() + 5 * 60_000).toISOString() }
    const pending = pendingVerification ?? (publishAttempted ? { path: databaseFile(directory) } : undefined)
    if (pending) failed.pending_verification = pending
    const detail = (error as { detail?: string }).detail
    // name the temporary at most once and only while it exists.
    const details = [detail, tempCreated && existsSync(temp) ? `temp=${temp}` : null].filter((value): value is string => Boolean(value))
    if (details.length) failed.detail = details.join("; ")
    try {
      await withMigrationStateLock(directory, () => {
        const current = migrationState(directory)
        if (current?.pending_verification || current?.state === "completed") return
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