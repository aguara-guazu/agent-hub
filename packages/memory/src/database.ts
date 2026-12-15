import { closeAccelerator } from "./projects/vector-sidecar.js"
import { AsyncLocalStorage } from 'node:async_hooks'
import { closeSync, existsSync, openSync, statSync } from "node:fs"
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { Worker } from 'node:worker_threads'
import type { EngineRequest, EngineResponse, EngineRole } from './database-engine.js'
import { admissionError, acquireDataOpenPermit, acquireFileLock, acquireSharedLock, acquireSharedLockSync, dataAdmissionForLockPath, memoryDataLockPath, registerDataHandleProvider, restartRequiredError, suspendDataHandles } from "./file-lock.js"
import { databaseFileIdentity, verifyDatabaseFileIdentity, type DatabaseFileIdentity } from "./database-path.js"
import { restoreStateBlock } from "./restore-state.js"
import { MemoryMigrationError, runMigrationChild } from "./migration-runner.js"
import { migrateMemorySchema } from "./migration-memory.js"
import { MIGRATION_QUICK_CHECK_SETTING, migrationCount, readMigrationVersions, validateMigrationVersions } from "./migration-state.js"
import { statFileIdentity } from "./migration-identity.js"

export interface Sql {
  query<T = Record<string, any>>(sql: string, params?: unknown[]): Promise<T[]>
  /** Present on transaction handles; runs after the outermost commit. */
  afterCommit?(fn: () => void): void
}
/** A transaction handle; `batches` streams large result sets on the same connection and snapshot. */
export interface TransactionSql extends Sql {
  batches<T = Record<string, any>>(sql: string, params?: unknown[], size?: number): AsyncGenerator<T[]>
  /** Executes `sql` once per parameter list inside the worker thread (bulk import). */
  many(sql: string, rows: unknown[][]): Promise<number>
  /** Runs after the outermost transaction commits; discarded on rollback. */
  afterCommit(fn: () => void): void
}
export class DatabaseError extends Error {
  constructor(message: string, readonly code?: string, readonly errcode?: number) { super(message) }
}

/** Float32 unit vector as stored in `embeddings`/`entity_embeddings`; `vec_distance` is then 1 - dot product. */
export function vector(values: readonly number[]): Uint8Array {
  const out = new Float32Array(values.length)
  let norm = 0
  for (const value of values) norm += value * value
  norm = Math.sqrt(norm)
  if (norm > 0) for (let i = 0; i < values.length; i++) out[i] = values[i]! / norm
  return new Uint8Array(out.buffer)
}
/** Search vector parameter for `vec_distance(embedding, $n)`; bound once per statement instead of per row. */
export function queryVector(values: readonly number[]): { $vector: Float32Array } {
  return { $vector: new Float32Array(vector(values).buffer) }
}
export function vectorValues(blob: Uint8Array): number[] {
  return Array.from(new Float32Array(blob.slice().buffer))
}
/** Converts a value from PostgreSQL rows or JSON backups into the storage form of a SQLite column type. */
export function storageConverter(type: string): (value: unknown) => unknown {
  const upper = type.toUpperCase()
  if (upper === 'JSON') return value => value === null || value === undefined ? null : JSON.stringify(value)
  if (upper === 'BOOLEAN') return value => value === null || value === undefined ? null : value ? 1 : 0
  if (upper === 'INTEGER') return value => value === null || value === undefined ? null : Number(value)
  if (upper === 'BLOB') return value => value === null || value === undefined ? null : vector(typeof value === 'string' ? JSON.parse(value) as number[] : value as number[])
  return value => value === undefined ? null : value
}

function engineUrl(): URL {
  const compiled = new URL('./database-engine.js', import.meta.url)
  return existsSync(fileURLToPath(compiled)) ? compiled : new URL('./database-engine.ts', import.meta.url)
}

class Lane {
  private readonly worker: Worker
  private readonly pending = new Map<number, { resolve: (value: any) => void; reject: (error: Error) => void }>()
  private seq = 0
  private tail: Promise<unknown> = Promise.resolve()
  private failure: Error | null = null
  private closing = false
  private closed = false
  private exited = false
  private closePromise: Promise<void> | null = null
  waiting = 0

  constructor(file: string, role: EngineRole, busyTimeoutMs: number, identity?: DatabaseFileIdentity | null) {
    this.worker = new Worker(engineUrl(), { workerData: { agenthubMemoryEngine: true, file, role, busyTimeoutMs, identity: identity ? { path: identity.path, dev: identity.dev, ino: identity.ino } : null } })
    this.worker.unref()
    this.worker.on('message', (response: EngineResponse) => {
      const entry = this.pending.get(response.id)
      if (!entry) return
      this.pending.delete(response.id)
      if ('error' in response) entry.reject(new DatabaseError(response.error.message, response.error.code, response.error.errcode))
      else entry.resolve(response.result)
    })
    const fail = (error: Error) => {
      this.failure = error
      for (const entry of this.pending.values()) entry.reject(error)
      this.pending.clear()
    }
    this.worker.on('error', fail)
    this.worker.on("exit", () => { this.exited = true; fail(new DatabaseError("La base de memoria se cerró")) })
  }
  private request<T = unknown>(request: Omit<EngineRequest, "id">): Promise<T> {
    const id = ++this.seq
    return new Promise<T>((resolve, reject) => {
      this.pending.set(id, { resolve, reject })
      try { this.worker.postMessage({ ...request, id }) } catch (error) {
        this.pending.delete(id)
        reject(error instanceof Error ? error : new Error(String(error)))
      }
    })
  }
  send<T = unknown>(request: Omit<EngineRequest, "id">): Promise<T> {
    if (this.failure) return Promise.reject(this.failure)
    if (this.closing || this.closed) return Promise.reject(new DatabaseError("La base de memoria se cerró"))
    return this.request(request)
  }
  /** Runs `fn` with exclusive use of this connection; queued callers wait in order. */
  hold<T>(fn: () => Promise<T>): Promise<T> {
    if (this.failure) return Promise.reject(this.failure)
    if (this.closing || this.closed) return Promise.reject(new DatabaseError("La base de memoria se cerró"))
    this.waiting++
    const run = this.tail.then(fn, fn).finally(() => { this.waiting-- })
    this.tail = run.then(() => undefined, () => undefined)
    return run
  }
  close(): Promise<void> {
    if (this.closePromise) return this.closePromise
    this.closing = true
    const promise = this.performClose()
    this.closePromise = promise
    promise.catch(() => { if (this.closePromise === promise) this.closePromise = null })
    return promise
  }
  private async performClose(): Promise<void> {
    await this.tail
    // Direct sends (cursors, locks) are not part of the hold queue. Let admitted
    // work settle before asking the worker to close the SQLite handle.
    while (this.pending.size > 0) await new Promise<void>(resolve => setImmediate(resolve))
    if (this.exited) { this.closed = true; return }
    try {
      // the worker reports SQLite close failures; they are never swallowed.
      await this.request({ op: "close" })
    } catch (error) {
      // A terminated thread is as final as a successful SQLite close.
      if (this.exited) { this.closed = true; return }
      throw error
    }
    await this.worker.terminate()
    this.closed = true
  }
}

interface ActiveTransaction { db: MemoryDatabase; lane: Lane; sql: TransactionSql; closed: boolean; savepoints: number; afterCommit: Array<() => void> }
const activeTransaction = new AsyncLocalStorage<ActiveTransaction>()
const READ_ONLY = /^\s*(SELECT|WITH)\b/i
const WRITES = /\b(INSERT|UPDATE|DELETE|REPLACE)\b/i

/**
 * SQLite memory database. Each connection lives in its own worker thread so long scans
 * (vector search, backups) never block the HTTP/MCP event loop. One writer connection serializes
 * writes; reads outside a transaction go to reader connections over the same WAL file.
 * Inside `transaction()`, every query issued through this database (directly or via `sql`)
 * joins that transaction, and nested `transaction()` calls become savepoints.
 */
export class MemoryDatabase implements Sql {
  readonly directory: string
  private writer: Lane | null = null
  private readers: Lane[] = []
  private lock: Lane | null = null
  private sharedLock: (() => void) | null = null
  private unregisterProvider: (() => void) | null = null
  private originalsTail: Promise<void> = Promise.resolve()
  private closed = false
  private suspended = false
  private restartRequired = false
  private providerError: Error | null = null
  private identity: DatabaseFileIdentity | null = null
  private readonly lockPath: string | null
  private laneClose: Promise<void> | null = null
  private closePromise: Promise<void> | null = null
  /** an in-flight reopen/resume admission, awaited by close and suspend. */
  private reopenPromise: Promise<void> | null = null
  private suspendPromise: Promise<boolean> | null = null
  /** invalidates an admission attempt that started before a suspend. */
  private admissionGeneration = 0
  /** Recycled lanes stay in the close set until their worker termination is confirmed. */
  private pendingLanes = new Set<Lane>()

  constructor(readonly file: string, private readonly options: { readers?: number; busyTimeoutMs?: number; beforeOpen?: () => void } = {}) {
    this.directory = dirname(file)
    this.lockPath = file === ":memory:" ? null : memoryDataLockPath(file)
    if (file !== ":memory:") {
      this.openSharedSync()
      this.registerProvider()
    }
  }

  private registerProvider(): void {
    this.unregisterProvider = registerDataHandleProvider({
      lockPath: this.lockPath!,
      sync: false,
      suspend: () => this.suspend(),
      resume: () => this.resume(),
      close: () => this.close(),
      restartRequired: () => { this.restartRequired = true; this.providerError = null; this.suspended = true },
    })
  }

  private openSharedSync(): void {
    const release = acquireSharedLockSync(this.lockPath!)
    try {
      const blocked = restoreStateBlock(this.file)
      if (blocked) throw new Error(`restore_open_blocked:${blocked}`)
      this.options.beforeOpen?.()
      // SQLite creates files with the process umask and gives -wal/-shm the database's mode: start private.
      for (const path of [this.file, join(this.directory, "memory.lock")]) {
        try { closeSync(openSync(path, "wx", 0o600)) } catch (error) { if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error }
      }
      if (this.identity) {
        verifyDatabaseFileIdentity(this.identity)
      } else {
        const identity = databaseFileIdentity(this.file)
        if (memoryDataLockPath(identity.path) !== this.lockPath) throw new Error("database_identity_changed")
        this.identity = identity
      }
      this.sharedLock = release
      this.suspended = false
      this.providerError = null
    } catch (error) {
      release()
      throw error
    }
  }

  private async openShared(): Promise<void> {
    const generation = this.admissionGeneration
    const release = await acquireSharedLock(this.lockPath!)
    if (this.closed || this.restartRequired || generation !== this.admissionGeneration) {
      // close or suspend won the wait. Never publish this lease; release it
      // immediately so the caller can finish closing without a manual cleanup.
      try { await release() } catch { /* best-effort: the lock is already released or closing */ }
      return
    }
    try {
      const blocked = restoreStateBlock(this.file)
      if (blocked) throw new Error(`restore_open_blocked:${blocked}`)
      this.options.beforeOpen?.()
      if (this.identity) {
        verifyDatabaseFileIdentity(this.identity)
      } else {
        for (const path of [this.file, join(this.directory, "memory.lock")]) {
          try { closeSync(openSync(path, "wx", 0o600)) } catch (error) { if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error }
        }
        const identity = databaseFileIdentity(this.file)
        if (memoryDataLockPath(identity.path) !== this.lockPath) throw new Error("database_identity_changed")
        this.identity = identity
      }
      this.sharedLock = release
      this.suspended = false
      this.providerError = null
    } catch (error) {
      await release()
      throw error
    }
  }

  private laneList(): Lane[] {
    return [...new Set([...this.readers, this.writer, this.lock, ...this.pendingLanes].filter((lane): lane is Lane => Boolean(lane)))]
  }

  private async closeLanes(): Promise<void> {
    const lanes = this.laneList()
    const results = await Promise.allSettled(lanes.map(lane => lane.close()))
    const failed = results.find((result): result is PromiseRejectedResult => result.status === "rejected")
    if (failed) throw failed.reason
    // references are dropped only after every lane confirmed its close.
    this.readers = []
    this.writer = null
    this.lock = null
    this.pendingLanes.clear()
  }

  private closeLanesShared(): Promise<void> {
    if (this.laneClose) return this.laneClose
    const promise = this.closeLanes()
    this.laneClose = promise
    // the promise belongs to this lane generation only. Clear it on both
    // success and failure so a reopened generation gets its own close.
    promise.then(
      () => { if (this.laneClose === promise) this.laneClose = null },
      () => { if (this.laneClose === promise) this.laneClose = null },
    )
    return promise
  }

  private suspend(): Promise<boolean> {
    if (this.suspendPromise) return this.suspendPromise
    const promise = this.performSuspend()
    this.suspendPromise = promise
    const clear = () => { if (this.suspendPromise === promise) this.suspendPromise = null }
    promise.then(clear, clear)
    return promise
  }

  private async performSuspend(): Promise<boolean> {
    // a provider suspension never observes an empty lane set while a close is in flight.
    if (this.closePromise) { await this.closePromise; return false }
    if (this.closed) return false
    // invalidate any in-flight reopen and wait for it before deciding.
    this.admissionGeneration += 1
    const reopen = this.reopenPromise
    let waitedReopen = false
    if (reopen) {
      waitedReopen = true
      try { await reopen } catch { /* resume records the failure */ }
      if (this.closePromise) { await this.closePromise; return false }
      if (this.closed) return false
    }
    if (this.suspended && !this.sharedLock && !waitedReopen) return false
    // A previous suspension may have failed before releasing the lease. Retry the
    // same lanes; only a verified close may release it.
    this.suspended = true
    try {
      await this.closeLanesShared()
      const release = this.sharedLock
      this.sharedLock = null
      release?.()
      return true
    } catch (error) {
      // Keep admission closed and lanes referenced so resume/close can retry the same lanes.
      this.suspended = true
      throw error
    }
  }

  private resume(): Promise<void> {
    if (this.reopenPromise) return this.reopenPromise
    const promise = this.performResume()
    this.reopenPromise = promise
    const clear = () => { if (this.reopenPromise === promise) this.reopenPromise = null }
    promise.then(clear, clear)
    return promise
  }

  private async performResume(): Promise<void> {
    if (this.closed || this.restartRequired) return
    if (this.closePromise) { await this.closePromise; if (this.closed) return }
    // a suspend that started first owns admission until it finishes.
    const suspend = this.suspendPromise
    if (suspend) {
      try { await suspend } catch { /* a failed suspension keeps admission closed */ }
      if (this.closed || this.restartRequired) return
    }
    if (!this.suspended && this.sharedLock) return
    if (this.suspended && this.sharedLock) {
      // A failed suspension may have left lanes half-closed. Finish that same close
      // before reopening admission; if it still fails, stay suspended.
      await this.closeLanesShared()
      this.suspended = false
      return
    }
    try {
      await this.openShared()
    } catch (error) {
      this.restartRequired = true
      this.providerError = error instanceof Error ? error : new Error(String(error))
      this.suspended = true
      throw error
    }
  }

  checkAdmission(): void {
    if (this.restartRequired) throw this.providerError ?? restartRequiredError()
    if (this.lockPath) {
      const admission = dataAdmissionForLockPath(this.lockPath)
      if (admission === "closed-pending") throw restartRequiredError()
      if (admission !== "open") throw admissionError(admission)
    }
    if (this.suspended) throw new DatabaseError("La base de memoria está suspendida", "database_suspended")
    if (this.closed) throw new DatabaseError('La base de memoria se cerró')
  }

  private lane(role: EngineRole): Lane {
    this.checkAdmission()
    const busy = this.options.busyTimeoutMs ?? 30_000
    // A private in-memory database is one connection shared by every lane.
    if (this.file === ":memory:") {
      return this.writer ??= new Lane(this.file, "writer", busy, this.identity)
    }
    if (role === "probe") return this.writer ??= new Lane(this.identity?.path ?? this.file, "probe", busy, this.identity)
    if (role === "writer") return this.writer ??= new Lane(this.identity?.path ?? this.file, "writer", busy, this.identity)
    if (role === 'lock') return this.lock ??= new Lane(join(this.directory, 'memory.lock'), 'lock', busy)
    // Readers open after the writer so the WAL file and schema already exist.
    this.lane('writer')
    const target = this.options.readers ?? 2
    if (this.readers.length === 0) {
      const lane = new Lane(this.identity?.path ?? this.file, "reader", busy, this.identity)
      this.readers.push(lane)
      return lane
    }
    let best = this.readers.reduce((best, lane) => lane.waiting < best.waiting ? lane : best)
    if (best.waiting > 0 && this.readers.length < target) {
      best = new Lane(this.identity?.path ?? this.file, "reader", busy, this.identity)
      this.readers.push(best)
    }
    return best
  }

  afterCommit(fn: () => void): void {
    const active = this.current()
    if (active) active.sql.afterCommit(fn)
    else fn()
  }

  inTransaction(): boolean { return Boolean(this.current()) }

  private current(): ActiveTransaction | undefined {
    const active = activeTransaction.getStore()
    return active && active.db === this && !active.closed ? active : undefined
  }

  async query<T = Record<string, any>>(sql: string, params: unknown[] = []): Promise<T[]> {
    const active = this.current()
    if (active) return active.sql.query<T>(sql, params)
    const lane = READ_ONLY.test(sql) && !WRITES.test(sql) ? this.lane('reader') : this.lane('writer')
    return lane.hold(() => lane.send<T[]>({ op: 'query', sql, params }))
  }

  /** Starts the first reader in the background so the first read does not wait for a worker. */
  warmReaders(): void {
    try {
      if ((this.options.readers ?? 2) > 0) this.lane("reader")
    } catch {
      // A later read retries the lane creation.
    }
  }

  /** Reads schema_versions on a probe connection before any writer PRAGMA runs. */
  async probeSchemaVersions(): Promise<number[]> {
    const lane = this.lane("probe")
    return lane.hold(async () => {
      let rows: Array<{ version: number }>
      try {
        rows = await lane.send<Array<{ version: number }>>({ op: "query", sql: "SELECT version FROM schema_versions ORDER BY version" })
      } catch (error) {
        if (/no such table/i.test(error instanceof Error ? error.message : String(error))) return []
        throw error
      }
      return rows.map(row => Number(row.version))
    })
  }

  /** Promotes the probe connection to a writer without reopening the database. */
  async promoteWriter(): Promise<void> {
    const lane = this.writer
    if (!lane) throw new DatabaseError("La base de memoria no tiene una conexión de prueba")
    await lane.send({ op: "promote" })
  }

  /** Background maintenance reads use a reader so integrity checks never queue behind the writer. */
  async queryReader<T = Record<string, any>>(sql: string, params: unknown[] = []): Promise<T[]> {
    const active = this.current()
    if (active) return active.sql.query<T>(sql, params)
    const lane = this.lane("reader")
    return lane.hold(() => lane.send<T[]>({ op: "query", sql, params }))
  }

  /** startup reconciliation reads through the admitted writer, before any reader opens. */
  async queryWriter<T = Record<string, any>>(sql: string, params: unknown[] = []): Promise<T[]> {
    const active = this.current()
    if (active) return active.sql.query<T>(sql, params)
    const lane = this.lane("writer")
    return lane.hold(() => lane.send<T[]>({ op: "query", sql, params }))
  }

  async transaction<T>(fn: (sql: TransactionSql) => Promise<T>, mode: 'write' | 'read' = 'write'): Promise<T> {
    const active = this.current()
    if (active) {
      const name = `sp${++active.savepoints}`
      const afterCommitMark = active.afterCommit.length
      await active.lane.send({ op: 'exec', sql: `SAVEPOINT ${name}` })
      try {
        const result = await fn(active.sql)
        await active.lane.send({ op: 'exec', sql: `RELEASE ${name}` })
        return result
      } catch (error) {
        active.afterCommit.length = afterCommitMark
        await active.lane.send({ op: 'exec', sql: `ROLLBACK TO ${name}; RELEASE ${name}` }).catch(() => undefined)
        throw error
      }
    }
    const lane = this.lane(mode === 'write' ? 'writer' : 'reader')
    return lane.hold(async () => {
      const tx: ActiveTransaction = { db: this, lane, closed: false, savepoints: 0, afterCommit: [], sql: {
        query: <R>(sql: string, params: unknown[] = []) => lane.send<R[]>({ op: 'query', sql, params }),
        batches: <R>(sql: string, params: unknown[] = [], size = 128) => batches<R>(lane, sql, params, size),
        many: (sql: string, rows: unknown[][]) => lane.send<number>({ op: 'many', sql, rows }),
        afterCommit: (fn: () => void) => { tx.afterCommit.push(fn) },
      } }
      await lane.send({ op: 'exec', sql: mode === 'write' ? 'BEGIN IMMEDIATE' : 'BEGIN' })
      try {
        const result = await activeTransaction.run(tx, () => fn(tx.sql))
        await lane.send({ op: 'exec', sql: 'COMMIT' })
        const errors: unknown[] = []
        for (const hook of tx.afterCommit.splice(0)) { try { hook() } catch (error) { errors.push(error) } }
        if (errors.length) throw new AggregateError(errors, "after_commit_failed")
        return result
      } catch (error) {
        tx.afterCommit.length = 0
        await lane.send({ op: 'exec', sql: 'ROLLBACK' }).catch(() => undefined)
        throw error
      } finally { tx.closed = true }
    })
  }

  /** Runs statements outside any transaction on the writer connection (PRAGMAs, maintenance). */
  async execute(sql: string): Promise<void> {
    if (this.current()) throw new Error('execute no puede usarse dentro de una transacción')
    const lane = this.lane('writer')
    await lane.hold(() => lane.send({ op: 'exec', sql }))
  }

  /** Release page caches on the writer and every reader after a large reconciliation. */
  async shrinkMemory(): Promise<void> {
    const lanes = [this.writer, ...this.readers].filter((lane): lane is Lane => Boolean(lane))
    await Promise.all(lanes.map(lane => lane.send({ op: "exec", sql: "PRAGMA shrink_memory" }).catch(() => undefined)))
  }

  async migrate(options: { markQuickCheck?: boolean } = {}): Promise<boolean> {
    if (this.file === ":memory:") return this.migrateMemory(options.markQuickCheck === true)
    if (validateMigrationVersions(readMigrationVersions(this.file)) === "current") return false
    return this.migrateThroughChild(options.markQuickCheck === true)
  }

  /** In-memory databases belong to one process, so tests apply the same migration list locally. */
  private async migrateMemory(markQuickCheck: boolean): Promise<boolean> {
    let applied = 0
    await this.transaction(async sql => {
      await sql.query("CREATE TABLE IF NOT EXISTS schema_versions (version INTEGER PRIMARY KEY, applied_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')))")
      const versions = (await sql.query<{ version: number }>("SELECT version FROM schema_versions")).map(row => Number(row.version))
      if (validateMigrationVersions(versions) === "current") return
      applied = await migrateMemorySchema({
        exec: async statement => { await this.lane("writer").send({ op: "exec", sql: statement }) },
        query: (statement, params) => sql.query(statement, params),
      }, versions)
      if (markQuickCheck && applied > 0) {
        await sql.query("INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
          [MIGRATION_QUICK_CHECK_SETTING, JSON.stringify({ migrated_at: new Date().toISOString() })])
      }
    })
    return applied > 0
  }

  /** File migrations run in the short-lived child, then the same instance reopens. */
  private async migrateThroughChild(markQuickCheck: boolean): Promise<boolean> {
    await this.close()
    this.closePromise = null
    this.laneClose = null
    let result: Awaited<ReturnType<typeof runMigrationChild>>
    let resume: (() => Promise<void>) | null = null
    try {
      resume = await suspendDataHandles([this.file])
      result = await runMigrationChild(this.file, 600_000, { quickCheck: markQuickCheck })
    } catch (error) {
      await this.close().catch(() => undefined)
      throw error
    } finally {
      await resume?.().catch(() => undefined)
    }
    try {
      const identity = statFileIdentity(this.file)
      if (!identity || identity.dev !== result.dev || identity.ino !== result.ino) {
        throw new MemoryMigrationError(`identity ${identity?.dev ?? "?"}:${identity?.ino ?? "?"} != ${result.dev}:${result.ino}`)
      }
      if (result.versions.length !== migrationCount || result.versions.some((version, index) => version !== index + 1)) {
        throw new MemoryMigrationError(`child_versions=${result.versions.join(",")}`)
      }
      this.reopenAfterChild()
      this.warmReaders()
      await this.verifySchemaVersions()
      return (result.applied ?? 0) > 0
    } catch (error) {
      await this.close().catch(() => undefined)
      throw error
    }
  }

  private reopenAfterChild(): void {
    this.closed = false
    this.closePromise = null
    this.laneClose = null
    try {
      this.openSharedSync()
      this.registerProvider()
    } catch (error) {
      this.closed = true
      throw error
    }
  }

  /** The parent revalidates the child's schema sequence under its own lock. */
  async verifySchemaVersions(): Promise<void> {
    const rows = await this.queryWriter<{ version: number }>("SELECT version FROM schema_versions ORDER BY version")
    const versions = rows.map(row => Number(row.version))
    if (versions.length !== migrationCount || versions.some((version, index) => version !== index + 1)) {
      throw new MemoryMigrationError(`parent_versions=${versions.join(",")}`)
    }
  }

  /**
   * Serializes original-file IO with the database changes that reference it, across HTTP and job-loop
   * operations. Must be entered before any transaction, never from inside one.
   */
  async withOriginals<T>(fn: () => Promise<T>): Promise<T> {
    if (this.current()) throw new Error('withOriginals no puede usarse dentro de una transacción')
    if (!this.lockPath) return fn()
    const previous = this.originalsTail
    let releaseTurn!: () => void
    this.originalsTail = new Promise<void>(resolve => { releaseTurn = resolve })
    await previous
    const lock = this.lane('lock')
    let acquired = false
    try {
      await lock.send({ op: 'lock' })
      acquired = true
      return await fn()
    } finally {
      if (acquired) await lock.send({ op: 'unlock' }).catch(() => undefined)
      releaseTurn()
    }
  }

  /** Consistent single-file copy of the live database (WAL included). */
  async snapshot(target: string): Promise<void> {
    const lane = this.lane('reader')
    // VACUUM INTO only reads the live database, but query_only rejects it as a write.
    await lane.hold(async () => {
      await lane.send({ op: 'exec', sql: 'PRAGMA query_only=OFF' })
      try { await lane.send({ op: 'query', sql: 'VACUUM INTO $1', params: [target] }) }
      finally { await lane.send({ op: 'exec', sql: 'PRAGMA query_only=ON' }) }
    })
  }

  close(): Promise<void> {
    if (this.closePromise) return this.closePromise
    // close admission synchronously, before the first await.
    this.closed = true
    const promise = this.performClose()
    this.closePromise = promise
    promise.catch(() => { if (this.closePromise === promise) this.closePromise = null })
    return promise
  }

  private async performClose(): Promise<void> {
    // no close resolves while an admission acquire is pending. The reopen
    // observes closed after its wait and releases the lease itself.
    const reopen = this.reopenPromise
    if (reopen) {
      try { await reopen } catch { /* resume records the failure */ }
    }
    await this.closeLanesShared()
    closeAccelerator(this)
    const release = this.sharedLock
    this.sharedLock = null
    release?.()
    this.unregisterProvider?.()
    this.unregisterProvider = null
  }
}

function migrationLock(file: string): string {
  return join(dirname(file), "backups", ".migration.lock")
}

/**
 * Startup migrations run in a short-lived child. The startup mutex keeps
 * every parent from opening the database while another one migrates.
 */
export async function openMemoryDatabase(file: string, beforeOpen?: () => void): Promise<MemoryDatabase> {
  if (file === ":memory:") {
    const memory = new MemoryDatabase(file)
    try {
      beforeOpen?.()
      await memory.migrate({ markQuickCheck: true })
      return memory
    } catch (error) {
      await memory.close().catch(() => undefined)
      throw error
    }
  }
  // The raw schema probe reads the file only under the shared data permit, with or without a before-open check.
  const probeVersions = () => {
    const releasePermit = acquireDataOpenPermit(file)
    try {
      beforeOpen?.()
      return validateMigrationVersions(readMigrationVersions(file))
    } finally {
      releasePermit()
    }
  }
  // Hot admission: validate through one probe connection, then promote it to
  // the writer. No startup mutex and no separate SQLite handle.
  let existing = false
  try { existing = statSync(file).size > 0 } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
  }
  if (existing) {
    let hot: MemoryDatabase | null = null
    try {
      const walPending = (() => {
        try { return statSync(`${file}-wal`).size > 0 } catch { return false }
      })()
      if (walPending) {
        // A writable probe closing over a pending WAL checkpoints it. Validate
        // with a read-only handle and leave the WAL/SHM files in place.
        const state = probeVersions()
        if (state === "current") {
          hot = new MemoryDatabase(file, beforeOpen ? { beforeOpen } : {})
          const ready = hot.queryWriter("SELECT 1")
          hot.warmReaders()
          await ready
          return hot
        }
      } else {
        hot = new MemoryDatabase(file, beforeOpen ? { beforeOpen } : {})
        const probe = hot.probeSchemaVersions()
        hot.warmReaders()
        const state = validateMigrationVersions(await probe)
        if (state === "current") {
          await hot.promoteWriter()
          return hot
        }
        await hot.close()
        hot = null
      }
    } catch (error) {
      await hot?.close().catch(() => undefined)
      throw error
    }
  }
  let release: (() => Promise<void>) | null = null
  try {
    release = await acquireFileLock(migrationLock(file), { timeoutMs: 600_000 })
  } catch (error) {
    throw new MemoryMigrationError(`lock: ${error instanceof Error ? error.message : String(error)}`)
  }
  let db: MemoryDatabase | null = null
  try {
    // Recheck under the mutex: another opener may have completed the migration.
    if (probeVersions() === "current") {
      return new MemoryDatabase(file, beforeOpen ? { beforeOpen } : {})
    }
    db = new MemoryDatabase(file, beforeOpen ? { beforeOpen } : {})
    await db.migrate({ markQuickCheck: true })
    return db
  } catch (error) {
    await db?.close().catch(() => undefined)
    throw error
  } finally {
    try { await release?.() } catch { /* the lock is released on process exit */ }
  }
}

async function* batches<T>(lane: Lane, sql: string, params: unknown[], size: number): AsyncGenerator<T[]> {
  const cursor = await lane.send<number>({ op: 'cursor-open', sql, params })
  let done = false
  try {
    for (;;) {
      const rows = await lane.send<T[]>({ op: 'cursor-next', cursor, size })
      if (rows.length < size) done = true
      if (rows.length) yield rows
      if (done) return
    }
  } finally { if (!done) await lane.send({ op: 'cursor-close', cursor }).catch(() => undefined) }
}
