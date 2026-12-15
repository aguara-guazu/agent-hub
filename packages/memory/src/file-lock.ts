import { createHash, randomUUID } from "node:crypto"
import { closeSync, existsSync, fstatSync, lstatSync, mkdirSync, openSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs"
import { basename, dirname, join, resolve } from "node:path"
import { pathToFileURL } from "node:url"
import { DatabaseSync } from "node:sqlite"
import { databaseLockPath, physicalDatabasePath } from "./database-path.js"
import { restorePublishedStateBlock, restoreStateBlock } from "./restore-state.js"

export interface LockOwner {
  pid: number
  started: string
  token: string
}

export interface LockOptions {
  timeoutMs?: number
  staleMs?: number
  retryMs?: number
}

export type LockProbe = "free" | "held" | "unknown"
type LockMode = "free" | "acquiring-shared" | "shared" | "acquiring-exclusive" | "exclusive" | "releasing"

interface LockState {
  mode: LockMode
  db: DatabaseSync | null
  sharedCount: number
  token: string | null
}

let dataLockEpoch = 0

/** Changes whenever a data lock is acquired for the first time or finally released. */
export function dataLockEpochValue(): number {
  return dataLockEpoch
}

/** Physical identity of a lock file next to the resolved database it protects. */
export function dataLockPath(file: string): string {
  return databaseLockPath(file)
}

export function memoryDataLockPath(file: string): string {
  return dataLockPath(file)
}

export function hubDataLockPath(file: string): string {
  return dataLockPath(file)
}

export function dataLockHeldByCurrentProcess(file: string): boolean {
  const lockPath = lockDatabasePath(file)
  const state = states.get(lockPath)
  if (state && state.mode !== "free") return true
  const direct = states.get(resolve(file))
  return Boolean(direct && direct.mode !== "free")
}

export function dataLockPaths(files: readonly string[]): string[] {
  return [...new Set(files.map(file => resolve(dataLockPath(file))))].sort()
}

function lockDatabasePath(path: string): string {
  const absolute = resolve(path)
  let directory = dirname(absolute)
  try { directory = realpathSync(directory) } catch { /* created below */ }
  return join(directory, `${basename(absolute)}.sqlite`)
}

const selfStart = `${process.pid}:${performance.timeOrigin}`

function readOwner(path: string): LockOwner | null {
  try {
    const value = JSON.parse(readFileSync(path, "utf8")) as Partial<LockOwner>
    if (typeof value.pid !== "number" || typeof value.started !== "string" || typeof value.token !== "string") return null
    return value as LockOwner
  } catch { return null }
}

function ownerAlive(owner: LockOwner): boolean | undefined {
  if (owner.pid === process.pid) return owner.started === selfStart
  try {
    process.kill(owner.pid, 0)
    return true
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code
    if (code === "ESRCH") return false
    if (code === "EPERM") return true
    return undefined
  }
}

function writeOwner(path: string, owner: LockOwner): void {
  writeFileSync(path, JSON.stringify(owner), { mode: 0o600 })
}

function clearOwner(path: string, token: string): void {
  try {
    if (readOwner(path)?.token === token) rmSync(path, { force: true })
  } catch { /* diagnostic only */ }
}

function ensureLockDatabase(path: string): void {
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 })
  if (existsSync(`${path}-wal`)) throw new Error("snapshot_lock_wal_present")
  for (let attempt = 0; attempt < 3; attempt++) {
    try {
      const info = lstatSync(path)
      if (!info.isFile() || info.isSymbolicLink()) throw new Error("snapshot_lock_unavailable")
      return
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
    }
    try {
      closeSync(openSync(path, "wx", 0o600))
      return
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error
    }
  }
  throw new Error("snapshot_lock_unavailable")
}

function openLockDatabase(path: string): DatabaseSync {
  ensureLockDatabase(path)
  const db = new DatabaseSync(path, { timeout: 0 })
  try {
    const journal = db.prepare("PRAGMA journal_mode").get() as Record<string, unknown> | undefined
    if (String(Object.values(journal ?? {})[0] ?? "").toLowerCase() !== "delete") throw new Error("snapshot_lock_not_delete")
    const locking = db.prepare("PRAGMA locking_mode=NORMAL").get() as Record<string, unknown> | undefined
    if (String(Object.values(locking ?? {})[0] ?? "").toLowerCase() !== "normal") throw new Error("snapshot_lock_mode_invalid")
    if (existsSync(`${path}-wal`)) throw new Error("snapshot_lock_wal_present")
    return db
  } catch (error) {
    try { db.close() } catch { /* already closed */ }
    throw error
  }
}

function busy(error: unknown): boolean {
  return /busy|locked/i.test(error instanceof Error ? error.message : String(error))
}

function sleepSync(ms: number): void {
  if (ms <= 0) return
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms)
}

function beginShared(db: DatabaseSync): void {
  db.exec("BEGIN")
  db.prepare("SELECT count(*) FROM sqlite_schema").get()
}

function beginExclusiveSync(db: DatabaseSync, timeoutMs: number, retryMs: number): void {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    try { db.exec("BEGIN EXCLUSIVE"); return } catch (error) {
      try { db.exec("ROLLBACK") } catch { /* no transaction */ }
      if (!busy(error)) throw error
      const remaining = deadline - Date.now()
      if (remaining <= 0) throw new Error("snapshot_lock_timeout")
      sleepSync(Math.min(retryMs, remaining))
    }
  }
}

async function beginExclusive(db: DatabaseSync, timeoutMs: number, retryMs: number): Promise<void> {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    try { db.exec("BEGIN EXCLUSIVE"); return } catch (error) {
      try { db.exec("ROLLBACK") } catch { /* no transaction */ }
      if (!busy(error)) throw error
      const remaining = deadline - Date.now()
      if (remaining <= 0) throw new Error("snapshot_lock_timeout")
      await new Promise(resolve => setTimeout(resolve, Math.min(retryMs, remaining)))
    }
  }
}

function releaseDatabase(db: DatabaseSync): void {
  try { db.exec("ROLLBACK") } catch { /* no transaction */ }
  db.close()
}

const states = new Map<string, LockState>()

export type DataAdmission = "open" | "closing" | "closed-pending" | "closed"
const admissions = new Map<string, DataAdmission>()

export function dataAdmissionForLockPath(lockPath: string): DataAdmission {
  return admissions.get(resolve(lockPath)) ?? "open"
}

export function dataAdmissionForFile(file: string): DataAdmission {
  return dataAdmissionForLockPath(databaseLockPath(file))
}

function setAdmission(lockPaths: readonly string[], state: DataAdmission): void {
  for (const path of lockPaths) admissions.set(resolve(path), state)
}

export function restartRequiredError(): Error {
  const error = new Error("restart_required") as Error & { statusCode?: number; code?: string }
  error.statusCode = 503
  error.code = "restart_required"
  return error
}

export function admissionError(state: DataAdmission): Error {
  if (state === "closed-pending") return restartRequiredError()
  const error = new Error("database_admission_closed") as Error & { statusCode?: number; code?: string }
  error.statusCode = 503
  error.code = "database_admission_closed"
  return error
}

export interface DataHandleProvider {
  lockPath: string
  sync: boolean
  suspend(): Promise<boolean | void>
  resume(): Promise<void>
  close(): Promise<void>
  suspendSync?(): boolean | void
  resumeSync?(): void
  restartRequired?(): void
}

const providers = new Map<string, Set<DataHandleProvider>>()

export function registerDataHandleProvider(provider: DataHandleProvider): () => void {
  const key = resolve(provider.lockPath)
  let set = providers.get(key)
  if (!set) {
    set = new Set()
    providers.set(key, set)
  }
  set.add(provider)
  return () => {
    const current = providers.get(key)
    current?.delete(provider)
    if (current && current.size === 0) providers.delete(key)
  }
}

function providersFor(lockPaths: readonly string[]): DataHandleProvider[] {
  const found = new Set<DataHandleProvider>()
  for (const path of lockPaths) {
    for (const provider of providers.get(resolve(path)) ?? []) found.add(provider)
  }
  return [...found]
}

function stateFor(lockPath: string): LockState {
  let state = states.get(lockPath)
  if (!state) {
    state = { mode: "free", db: null, sharedCount: 0, token: null }
    states.set(lockPath, state)
  }
  return state
}

function sharedRelease(lockPath: string, state: LockState): () => void {
  let released = false
  return () => {
    if (released) throw new Error("snapshot_lock_already_released")
    released = true
    if (state.sharedCount > 0) state.sharedCount--
    if (state.sharedCount > 0 || state.mode !== "shared") return
    state.mode = "releasing"
    const db = state.db
    state.db = null
    try { if (db) releaseDatabase(db) } finally {
      state.mode = "free"
      states.delete(lockPath)
      dataLockEpoch++
    }
  }
}

export function acquireSharedLockSync(path: string, options: LockOptions = {}): () => void {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const admission = dataAdmissionForLockPath(path)
  if (admission !== "open") throw admissionError(admission)
  const lockPath = lockDatabasePath(path)
  const deadline = Date.now() + timeout
  for (;;) {
    const state = stateFor(lockPath)
    if (state.mode === "shared") {
      state.sharedCount++
      return sharedRelease(lockPath, state)
    }
    if (state.mode === "free") {
      state.mode = "acquiring-shared"
      let db: DatabaseSync | null = null
      try {
        db = openLockDatabase(lockPath)
        beginShared(db)
        state.db = db
        state.sharedCount = 1
        state.mode = "shared"
        dataLockEpoch++
        return sharedRelease(lockPath, state)
      } catch (error) {
        state.mode = "free"
        state.db = null
        if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
        if (busy(error)) {
          if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
          sleepSync(Math.min(retry, Math.max(1, deadline - Date.now())))
          continue
        }
        throw error
      }
    }
    if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
    sleepSync(Math.min(retry, Math.max(1, deadline - Date.now())))
  }
}

export async function acquireSharedLock(path: string, options: LockOptions = {}): Promise<() => Promise<void>> {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const admission = dataAdmissionForLockPath(path)
  if (admission !== "open") throw admissionError(admission)
  const lockPath = lockDatabasePath(path)
  const deadline = Date.now() + timeout
  for (;;) {
    const state = stateFor(lockPath)
    if (state.mode === "shared") {
      state.sharedCount++
      const release = sharedRelease(lockPath, state)
      return async () => { release() }
    }
    if (state.mode === "free") {
      state.mode = "acquiring-shared"
      let db: DatabaseSync | null = null
      try {
        db = openLockDatabase(lockPath)
        beginShared(db)
        state.db = db
        state.sharedCount = 1
        state.mode = "shared"
        dataLockEpoch++
        const release = sharedRelease(lockPath, state)
        return async () => { release() }
      } catch (error) {
        state.mode = "free"
        state.db = null
        if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
        if (busy(error)) {
          if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
          await new Promise(resolve => setTimeout(resolve, Math.min(retry, Math.max(1, deadline - Date.now()))))
          continue
        }
        throw error
      }
    }
    if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
    await new Promise(resolve => setTimeout(resolve, Math.min(retry, Math.max(1, deadline - Date.now()))))
  }
}

function acquireExclusiveSync(path: string, options: LockOptions = {}): () => void {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const lockPath = lockDatabasePath(path), ownerPath = resolve(path)
  const deadline = Date.now() + timeout
  for (;;) {
    const state = stateFor(lockPath)
    if (state.mode === "exclusive" || state.mode === "acquiring-exclusive") throw new Error("snapshot_lock_reentrant")
    if (state.mode === "shared" && state.sharedCount > 0) {
      if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
      sleepSync(Math.min(retry, Math.max(1, deadline - Date.now())))
      continue
    }
    if (state.mode === "shared" || state.mode === "acquiring-shared" || state.mode === "releasing") {
      if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
      sleepSync(Math.min(retry, Math.max(1, deadline - Date.now())))
      continue
    }
    state.mode = "acquiring-exclusive"
    let db = state.db
    try {
      if (!db) db = openLockDatabase(lockPath)
      try { db.exec("COMMIT") } catch { /* no transaction */ }
      beginExclusiveSync(db, Math.max(0, deadline - Date.now()), retry)
      state.db = db
      const token = randomUUID()
      state.token = token
      state.mode = "exclusive"
      dataLockEpoch++
      const owner: LockOwner = { pid: process.pid, started: selfStart, token }
      writeOwner(ownerPath, owner)
      let released = false
      return () => {
        if (released) throw new Error("snapshot_lock_already_released")
        if (state.token !== token) throw new Error("snapshot_lock_token_mismatch")
        released = true
        state.mode = "releasing"
        try { releaseDatabase(db!) } finally {
          clearOwner(ownerPath, token)
          state.db = null
          state.token = null
          state.mode = "free"
          states.delete(lockPath)
          dataLockEpoch++
        }
      }
    } catch (error) {
      if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
      state.db = null
      state.token = null
      state.mode = "free"
      states.delete(lockPath)
      if (busy(error)) {
        if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
        sleepSync(Math.min(retry, Math.max(1, deadline - Date.now())))
        continue
      }
      throw error
    }
  }
}

async function acquireExclusive(path: string, options: LockOptions = {}): Promise<() => Promise<void>> {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const lockPath = lockDatabasePath(path), ownerPath = resolve(path)
  const deadline = Date.now() + timeout
  for (;;) {
    const state = stateFor(lockPath)
    if (state.mode === "exclusive" || state.mode === "acquiring-exclusive") throw new Error("snapshot_lock_reentrant")
    if (state.mode === "shared" && state.sharedCount > 0) {
      if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
      await new Promise(resolve => setTimeout(resolve, Math.min(retry, Math.max(1, deadline - Date.now()))))
      continue
    }
    if (state.mode === "shared" || state.mode === "acquiring-shared" || state.mode === "releasing") {
      if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
      await new Promise(resolve => setTimeout(resolve, Math.min(retry, Math.max(1, deadline - Date.now()))))
      continue
    }
    state.mode = "acquiring-exclusive"
    let db = state.db
    try {
      if (!db) db = openLockDatabase(lockPath)
      try { db.exec("COMMIT") } catch { /* no transaction */ }
      await beginExclusive(db, Math.max(0, deadline - Date.now()), retry)
      state.db = db
      const token = randomUUID()
      state.token = token
      state.mode = "exclusive"
      dataLockEpoch++
      const owner: LockOwner = { pid: process.pid, started: selfStart, token }
      writeOwner(ownerPath, owner)
      let released = false
      return async () => {
        if (released) throw new Error("snapshot_lock_already_released")
        if (state.token !== token) throw new Error("snapshot_lock_token_mismatch")
        released = true
        state.mode = "releasing"
        try { releaseDatabase(db!) } finally {
          clearOwner(ownerPath, token)
          state.db = null
          state.token = null
          state.mode = "free"
          states.delete(lockPath)
          dataLockEpoch++
        }
      }
    } catch (error) {
      if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
      state.db = null
      state.token = null
      state.mode = "free"
      states.delete(lockPath)
      if (busy(error)) {
        if (Date.now() >= deadline) throw new Error("snapshot_lock_timeout")
        await new Promise(resolve => setTimeout(resolve, Math.min(retry, Math.max(1, deadline - Date.now()))))
        continue
      }
      throw error
    }
  }
}

export function acquireFileLockSync(path: string, options: LockOptions = {}): () => void {
  return acquireExclusiveSync(path, options)
}

export async function acquireFileLock(path: string, options: LockOptions = {}): Promise<() => Promise<void>> {
  return acquireExclusive(path, options)
}

export function acquireSharedLocksSync(paths: readonly string[], options: LockOptions = {}): () => void {
  const releases: Array<() => void> = []
  try {
    for (const path of dataLockPaths(paths)) releases.push(acquireSharedLockSync(path, options))
    let released = false
    return () => {
      if (released) throw new Error("snapshot_lock_already_released")
      released = true
      for (const release of releases.reverse()) release()
    }
  } catch (error) {
    for (const release of releases.reverse()) release()
    throw error
  }
}

export async function acquireSharedLocks(paths: readonly string[], options: LockOptions = {}): Promise<() => Promise<void>> {
  const releases: Array<() => Promise<void>> = []
  try {
    for (const path of dataLockPaths(paths)) releases.push(await acquireSharedLock(path, options))
    let released = false
    return async () => {
      if (released) throw new Error("snapshot_lock_already_released")
      released = true
      for (const release of releases.reverse()) await release()
    }
  } catch (error) {
    for (const release of releases.reverse()) await release()
    throw error
  }
}

function restorePendingFor(paths: readonly string[]): boolean {
  for (const file of paths) {
    try { if (restorePublishedStateBlock(file)) return true } catch { return true }
  }
  return false
}

function restoreFailurePending(error: unknown): boolean {
  return typeof error === "object" && error !== null && (error as { restorePending?: unknown }).restorePending === true
}

export function acquireFileLocksSync(paths: readonly string[], options: LockOptions = {}): () => void {
  const lockPaths = dataLockPaths(paths)
  const lockTargets = new Map<string, string>()
  for (const file of paths) for (const lock of dataLockPaths([file])) if (!lockTargets.has(lock)) lockTargets.set(lock, file)
  const affected = providersFor(lockPaths)
  if (affected.some(provider => !provider.sync || !provider.suspendSync || !provider.resumeSync)) throw new Error("snapshot_lock_handles_open")
  setAdmission(lockPaths, "closing")
  const releases: Array<() => void> = []
  const started: DataHandleProvider[] = []
  try {
    for (const provider of affected) {
      let began: boolean | void
      try { began = provider.suspendSync!() } catch (error) {
        started.push(provider)
        throw error
      }
      if (began !== false) started.push(provider)
    }
    for (const path of lockPaths) {
      try { releases.push(acquireExclusiveSync(path, options)) } catch (error) {
        if (typeof error === "object" && error !== null) (error as { lockPath?: string }).lockPath ??= lockTargets.get(path) ?? path
        throw error
      }
    }
    let released = false
    return () => {
      if (released) throw new Error("snapshot_lock_already_released")
      released = true
      let failure: unknown = null
      for (const release of releases.reverse()) {
        try { release() } catch (error) { failure ??= error }
      }
      const pending = restorePendingFor(paths)
      setAdmission(lockPaths, pending ? "closed-pending" : "open")
      for (const provider of [...started].reverse()) {
        try {
          if (pending) provider.restartRequired?.()
          else provider.resumeSync!()
        } catch (error) { failure ??= error }
      }
      if (failure) throw failure
    }
  } catch (error) {
    for (const release of releases.reverse()) {
      try { release() } catch { /* keep the acquisition failure */ }
    }
    const pending = restoreFailurePending(error) || restorePendingFor(paths)
    setAdmission(lockPaths, pending ? "closed-pending" : "open")
    for (const provider of [...started].reverse()) {
      try {
        if (pending) provider.restartRequired?.()
        else provider.resumeSync!()
      } catch { /* keep the acquisition failure */ }
    }
    throw error
  }
}

export async function acquireFileLocks(paths: readonly string[], options: LockOptions = {}): Promise<() => Promise<void>> {
  const lockPaths = dataLockPaths(paths)
  const lockTargets = new Map<string, string>()
  for (const file of paths) for (const lock of dataLockPaths([file])) if (!lockTargets.has(lock)) lockTargets.set(lock, file)
  const affected = providersFor(lockPaths)
  // close admission synchronously, before the first await.
  setAdmission(lockPaths, "closing")
  const releases: Array<() => Promise<void>> = []
  const started: DataHandleProvider[] = []
  try {
    for (const provider of affected) {
      let began: boolean | void
      try { began = await provider.suspend() } catch (error) {
        started.push(provider)
        throw error
      }
      if (began !== false) started.push(provider)
    }
    for (const path of lockPaths) {
      try { releases.push(await acquireExclusive(path, options)) } catch (error) {
        if (typeof error === "object" && error !== null) (error as { lockPath?: string }).lockPath ??= lockTargets.get(path) ?? path
        throw error
      }
    }
    let released = false
    return async () => {
      if (released) throw new Error("snapshot_lock_already_released")
      released = true
      let failure: unknown = null
      for (const release of releases.reverse()) {
        try { await release() } catch (error) { failure ??= error }
      }
      const pending = restorePendingFor(paths)
      setAdmission(lockPaths, pending ? "closed-pending" : "open")
      for (const provider of [...started].reverse()) {
        try {
          if (pending) provider.restartRequired?.()
          else await provider.resume()
        } catch (error) { failure ??= error }
      }
      if (failure) throw failure
    }
  } catch (error) {
    for (const release of releases.reverse()) {
      try { await release() } catch { /* keep the acquisition failure */ }
    }
    const pending = restoreFailurePending(error) || restorePendingFor(paths)
    setAdmission(lockPaths, pending ? "closed-pending" : "open")
    for (const provider of [...started].reverse()) {
      try {
        if (pending) provider.restartRequired?.()
        else await provider.resume()
      } catch { /* keep the acquisition failure */ }
    }
    throw error
  }
}

/**
 * Suspends every local handle that shares the data lock without taking it.
 * A child migration needs the exclusive lock, so the parent must not keep any
 * shared lease of its own while the child runs.
 */
export async function suspendDataHandles(paths: readonly string[]): Promise<() => Promise<void>> {
  const lockPaths = dataLockPaths(paths)
  const affected = providersFor(lockPaths)
  setAdmission(lockPaths, "closing")
  const started: DataHandleProvider[] = []
  const resume = async (): Promise<void> => {
    let failure: unknown = null
    const pending = restorePendingFor(paths)
    setAdmission(lockPaths, pending ? "closed-pending" : "open")
    for (const provider of [...started].reverse()) {
      try {
        if (pending) provider.restartRequired?.()
        else await provider.resume()
      } catch (error) { failure ??= error }
    }
    if (failure) throw failure
  }
  try {
    for (const provider of affected) {
      let began: boolean | void
      try { began = await provider.suspend() } catch (error) {
        started.push(provider)
        throw error
      }
      if (began !== false) started.push(provider)
    }
    let released = false
    return async () => {
      if (released) throw new Error("snapshot_lock_already_released")
      released = true
      await resume()
    }
  } catch (error) {
    await resume().catch(() => undefined)
    throw error
  }
}

export interface LockProbeOptions {
  /** When false, the probe only inspects existing state and never creates lock files. */
  create?: boolean
  /** When false, the owner sidecar is ignored; only the lock database itself is probed. */
  owner?: boolean
}

function inspectExistingLock(path: string): LockProbe {
  let fd: number | undefined
  let db: DatabaseSync | undefined
  try {
    fd = openSync(path, "r+")
    const before = fstatSync(fd)
    const uri = pathToFileURL(path)
    uri.searchParams.set("mode", "rw")
    db = new DatabaseSync(uri.href, { timeout: 0 })
    const after = statSync(path)
    if (before.dev !== after.dev || before.ino !== after.ino) return "unknown"
    const journal = db.prepare("PRAGMA journal_mode").get() as Record<string, unknown> | undefined
    if (String(Object.values(journal ?? {})[0] ?? "").toLowerCase() !== "delete") return "unknown"
    if (existsSync(`${path}-wal`)) return "unknown"
    db.exec("BEGIN EXCLUSIVE")
    return "free"
  } catch (error) {
    return busy(error) ? "held" : "unknown"
  } finally {
    if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
    if (fd !== undefined) { try { closeSync(fd) } catch { /* already closed */ } }
  }
}

export function probeLockState(path: string, _options: LockProbeOptions = {}): LockProbe {
  const lockPath = lockDatabasePath(path)
  const state = states.get(lockPath)
  if (state && state.mode !== "free") return "held"
  if (_options.create === false && _options.owner !== false) {
    const owner = readOwner(resolve(path))
    if (owner) {
      const alive = ownerAlive(owner)
      if (alive === true) return "held"
      if (alive === undefined) return "unknown"
    }
  }
  return inspectExistingLock(lockPath)
}

export interface LockFileIdentity { path: string; dev: number; ino: number }

export function lockFileIdentity(path: string): LockFileIdentity | null {
  try {
    const physical = realpathSync(path)
    const info = statSync(physical)
    return { path: physical, dev: info.dev, ino: info.ino }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
}

export function sameLockFileIdentity(left: LockFileIdentity | null, right: LockFileIdentity | null): boolean {
  return !!left && !!right && left.path === right.path && left.dev === right.dev && left.ino === right.ino
}

const RECORDINGS_LOCK_BASENAME = ".agenthub.recordings.lock"

/** Lock path used by pre-builds, kept only to recognize and retire it safely. */
export function legacyRecordingsLockPath(directory: string): string {
  return join(directory, RECORDINGS_LOCK_BASENAME)
}

export function isReservedRecordingsLockName(name: string): boolean {
  return name === RECORDINGS_LOCK_BASENAME
    || name === `${RECORDINGS_LOCK_BASENAME}.sqlite`
    || name === `${RECORDINGS_LOCK_BASENAME}.sqlite-wal`
    || name === `${RECORDINGS_LOCK_BASENAME}.sqlite-shm`
    || name === `${RECORDINGS_LOCK_BASENAME}.sqlite-journal`
    || name === `${RECORDINGS_LOCK_BASENAME}-wal`
    || name === `${RECORDINGS_LOCK_BASENAME}-shm`
    || name === `${RECORDINGS_LOCK_BASENAME}-journal`
}

/**
 * Coordination lock for a recordings directory. It lives outside every data
 * tree, under the memory coordination area, and follows the directory's
 * physical identity so two paths to the same directory share one lock.
 */
export function recordingsLockPath(directory: string, memoryDirectory?: string): string {
  const absolute = resolve(directory)
  let physical = absolute
  let dev = 0
  let ino = 0
  try {
    physical = realpathSync(absolute)
    const info = statSync(physical)
    dev = info.dev
    ino = info.ino
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
  }
  const identity = createHash("sha256").update(`${physical}\u0000${dev}\u0000${ino}`).digest("hex").slice(0, 32)
  const coordination = memoryDirectory
    ? join(memoryDirectory, "backups", ".coordination")
    : join(process.env.AGENTHUB_MEMORY_DIR || join(dirname(physical), "memory"), "backups", ".coordination")
  return join(coordination, `recordings-${identity}.lock`)
}

export function probeFileLock(path: string): boolean {
  return probeLockState(path) !== "free"
}

export function lockOwnerAlive(path: string): boolean | undefined {
  if (!existsSync(path)) return false
  const owner = readOwner(path)
  return owner ? ownerAlive(owner) : undefined
}

export function lockOwner(path: string): LockOwner | null {
  return readOwner(path)
}

function parseLockIdentity(value: unknown): LockFileIdentity | null {
  if (typeof value !== "object" || value === null) return null
  const candidate = value as { path?: unknown; dev?: unknown; ino?: unknown }
  if (typeof candidate.path !== "string" || typeof candidate.dev !== "number" || typeof candidate.ino !== "number") return null
  return { path: candidate.path, dev: candidate.dev, ino: candidate.ino }
}

export type PauseLockInspection =
  | { ok: true; identity: LockFileIdentity; owner: LockOwner; probe: LockProbe }
  | { ok: false; discrepancy: string }

/**
 * One pause lock identity: the physical path recorded in data.lock, the
 * dev+ino recorded in lock_identity, and the file currently at that path.
 * Any disagreement is a reason to preserve the pause, never to reap it.
 */
export function inspectPauseLock(expectedPath: string, lockValue: unknown, identityValue: unknown): PauseLockInspection {
  const recorded = parseLockIdentity(identityValue)
  if (!recorded) return { ok: false, discrepancy: "lock_identity_invalid" }
  if (typeof lockValue !== "string" || !lockValue) return { ok: false, discrepancy: "lock_path_missing" }
  const expected = lockFileIdentity(expectedPath)
  if (!expected) return { ok: false, discrepancy: "lock_file_missing" }
  if (!sameLockFileIdentity(recorded, expected)) return { ok: false, discrepancy: "lock_identity_changed" }
  const stated = lockFileIdentity(lockValue)
  if (!stated) return { ok: false, discrepancy: "lock_path_missing" }
  if (!sameLockFileIdentity(stated, expected)) return { ok: false, discrepancy: "lock_path_mismatch" }
  const owner = readOwner(expected.path)
  if (!owner) return { ok: false, discrepancy: "lock_owner_invalid" }
  const probe = probeLockState(expected.path, { create: false })
  const after = lockFileIdentity(expected.path)
  if (!sameLockFileIdentity(expected, after)) return { ok: false, discrepancy: "lock_identity_changed" }
  return { ok: true, identity: expected, owner, probe }
}

export interface DatabaseIdentity { path: string; dev: number; ino: number }
export interface GatedDatabase {
  readonly db: DatabaseSync
  identity: DatabaseIdentity
  release(): void
  reopen(): DatabaseSync
  dispose(): void
}

function identityFor(file: string): DatabaseIdentity {
  const path = physicalDatabasePath(file)
  const info = statSync(path)
  if (!info.isFile()) throw new Error("database_identity_invalid")
  if (info.nlink > 1) throw new Error("database_hardlink_unsupported")
  return { path, dev: info.dev, ino: info.ino }
}

function verifyIdentity(identity: DatabaseIdentity): void {
  const info = statSync(identity.path)
  if (!info.isFile() || info.dev !== identity.dev || info.ino !== identity.ino || realpathSync(identity.path) !== identity.path) {
    throw new Error("database_identity_changed")
  }
  if (info.nlink > 1) throw new Error("database_hardlink_unsupported")
}

export function acquireDataOpenPermit(file: string): () => void {
  const release = acquireSharedLockSync(databaseLockPath(file))
  try {
    const blocked = restoreStateBlock(file)
    if (blocked) throw new Error(`restore_open_blocked:${blocked}`)
    return release
  } catch (error) {
    release()
    throw error
  }
}

export function openDatabaseWithGate(file: string, options: { readOnly?: boolean; timeout?: number } = {}): GatedDatabase {
  const expected = physicalDatabasePath(file)
  const releaseLock = acquireDataOpenPermit(expected)
  let db: DatabaseSync | null = null
  try {
    const blocked = restoreStateBlock(expected)
    if (blocked) throw new Error(`restore_open_blocked:${blocked}`)
    db = new DatabaseSync(expected, options)
    const identity = identityFor(expected)
    if (identity.path !== expected) throw new Error("database_identity_changed")
    let handle = db
    let disposed = false
    let leaseActive = true
    let leaseRelease: (() => void) | null = releaseLock
    let closing = false
    const isOpen = () => (handle as unknown as { isOpen?: boolean }).isOpen === true
    const dropLease = () => {
      const release = leaseRelease
      leaseRelease = null
      leaseActive = false
      if (release) release()
    }
    const release = () => {
      if (disposed) throw new Error("snapshot_lock_already_released")
      if (!leaseActive) throw new Error("snapshot_lock_already_released")
      closing = true
      let closeError: unknown = null
      try { handle.close() } catch (error) { closeError = error }
      if (isOpen()) throw closeError ?? new Error("database_close_unconfirmed")
      if (closeError) {
        // the handle is closed but the close reported a failure. Keep the
        // shared lease so reopen stays protected; only a later successful close
        // or the final dispose may release it.
        throw closeError
      }
      dropLease()
    }
    const reopen = () => {
      if (disposed) throw new Error("snapshot_lock_already_released")
      // an active provider keeps its handle; identity is never re-resolved.
      if (leaseActive && !closing && isOpen()) {
        verifyIdentity(identity)
        return handle
      }
      if (isOpen()) {
        try { handle.close() } catch (error) {
          if (isOpen()) throw error
        }
      }
      if (isOpen()) throw new Error("database_close_unconfirmed")
      verifyIdentity(identity)
      if (!leaseActive) {
        leaseRelease = acquireDataOpenPermit(identity.path)
        leaseActive = true
      }
      let next: DatabaseSync
      try {
        next = new DatabaseSync(identity.path, options)
      } catch (error) {
        try { if (!isOpen()) dropLease() } catch { /* keep the open failure */ }
        throw error
      }
      try {
        verifyIdentity(identity)
      } catch (error) {
        try { next.close() } catch { /* already closed */ }
        try { if (!isOpen()) dropLease() } catch { /* keep the identity failure */ }
        throw error
      }
      handle = next
      closing = false
      return handle
    }
    const dispose = () => {
      if (disposed) return
      let closeError: unknown = null
      try { if (isOpen()) handle.close() } catch (error) { closeError = error }
      if (isOpen()) {
        // the handle survived the close attempt. Keep the provider's shared
        // lease and its registration so the final close can be retried safely.
        throw closeError ?? new Error("database_close_unconfirmed")
      }
      disposed = true
      try { dropLease() } catch (error) { closeError ??= error }
      if (closeError) throw closeError
    }
    return {
      get db() { return handle },
      identity,
      release,
      reopen,
      dispose,
    }
  } catch (error) {
    if (db) { try { db.close() } catch { /* already closed */ } }
    releaseLock()
    throw error
  }
}