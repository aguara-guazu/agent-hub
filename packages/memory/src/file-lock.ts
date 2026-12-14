import { spawnSync } from "node:child_process"
import { randomUUID } from "node:crypto"
import { closeSync, existsSync, lstatSync, mkdirSync, openSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs"
import { basename, dirname, join, resolve } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { databaseLockPath, physicalDatabasePath, verifyDatabaseIdentity } from "./database-path.js"
import { restoreStateBlock } from "./restore-state.js"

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

export function dataLockPaths(files: readonly string[]): string[] {
  return [...new Set(files.map(file => resolve(dataLockPath(file))))].sort()
}

function lockDatabasePath(path: string): string {
  const absolute = resolve(path)
  let directory = dirname(absolute)
  try { directory = realpathSync(directory) } catch { /* created below */ }
  return join(directory, `${basename(absolute)}.sqlite`)
}

function processBirth(pid: number): string | null | undefined {
  if (!Number.isSafeInteger(pid) || pid < 1) return undefined
  if (process.platform === "linux") {
    try {
      const stat = readFileSync(`/proc/${pid}/stat`, "utf8")
      const boot = readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim()
      const ticks = stat.slice(stat.lastIndexOf(")") + 2).split(" ")[19]
      return ticks && boot ? `linux:${boot}:${ticks}` : undefined
    } catch (error) {
      return (error as NodeJS.ErrnoException).code === "ENOENT" ? null : undefined
    }
  }
  if (process.platform === "win32") {
    const script = `$p=Get-CimInstance Win32_Process -Filter 'ProcessId = ${pid}'; if($p){$p.CreationDate.ToUniversalTime().ToString('o')}`
    const result = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], { encoding: "utf8", timeout: 5_000, windowsHide: true })
    if (result.error) return undefined
    const value = result.stdout.trim()
    return value ? value : null
  }
  const result = spawnSync("/bin/ps", ["-p", String(pid), "-o", "lstart="], { encoding: "utf8", timeout: 1_000, env: { ...process.env, LC_ALL: "C" } })
  if (result.error) return undefined
  if (result.status !== 0) return null
  return result.stdout.trim().replace(/\s+/g, " ") || undefined
}

let selfStart: string | undefined
function processIdentity(): string {
  return selfStart ??= processBirth(process.pid) ?? `unknown:${process.pid}`
}

function readOwner(path: string): LockOwner | null {
  try {
    const value = JSON.parse(readFileSync(path, "utf8")) as Partial<LockOwner>
    if (typeof value.pid !== "number" || typeof value.started !== "string" || typeof value.token !== "string") return null
    return value as LockOwner
  } catch { return null }
}

function ownerAlive(owner: LockOwner): boolean | undefined {
  if (owner.pid === process.pid) return owner.started === processIdentity()
  if (owner.started.startsWith("unknown:")) return undefined
  const birth = processBirth(owner.pid)
  if (birth === null) return false
  if (birth === undefined) return undefined
  return birth === owner.started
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

export interface DataHandleProvider {
  lockPath: string
  sync: boolean
  suspend(): Promise<void>
  resume(): Promise<void>
  close(): Promise<void>
  suspendSync?(): void
  resumeSync?(): void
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
    if (released) return
    released = true
    if (state.sharedCount > 0) state.sharedCount--
    if (state.sharedCount > 0 || state.mode !== "shared") return
    state.mode = "releasing"
    const db = state.db
    state.db = null
    try { if (db) releaseDatabase(db) } finally {
      state.mode = "free"
      states.delete(lockPath)
    }
  }
}

export function acquireSharedLockSync(path: string, options: LockOptions = {}): () => void {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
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
      const owner: LockOwner = { pid: process.pid, started: processIdentity(), token }
      writeOwner(ownerPath, owner)
      let released = false
      return () => {
        if (state.token !== token) throw new Error("snapshot_lock_token_mismatch")
        if (released) return
        released = true
        state.mode = "releasing"
        try { releaseDatabase(db!) } finally {
          clearOwner(ownerPath, token)
          state.db = null
          state.token = null
          state.mode = "free"
          states.delete(lockPath)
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
      const owner: LockOwner = { pid: process.pid, started: processIdentity(), token }
      writeOwner(ownerPath, owner)
      let released = false
      return async () => {
        if (state.token !== token) throw new Error("snapshot_lock_token_mismatch")
        if (released) return
        released = true
        state.mode = "releasing"
        try { releaseDatabase(db!) } finally {
          clearOwner(ownerPath, token)
          state.db = null
          state.token = null
          state.mode = "free"
          states.delete(lockPath)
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
    return () => { for (const release of releases.reverse()) release() }
  } catch (error) {
    for (const release of releases.reverse()) release()
    throw error
  }
}

export async function acquireSharedLocks(paths: readonly string[], options: LockOptions = {}): Promise<() => Promise<void>> {
  const releases: Array<() => Promise<void>> = []
  try {
    for (const path of dataLockPaths(paths)) releases.push(await acquireSharedLock(path, options))
    return async () => { for (const release of releases.reverse()) await release() }
  } catch (error) {
    for (const release of releases.reverse()) await release()
    throw error
  }
}

export function acquireFileLocksSync(paths: readonly string[], options: LockOptions = {}): () => void {
  const lockPaths = dataLockPaths(paths)
  const affected = providersFor(lockPaths)
  if (affected.some(provider => !provider.sync || !provider.suspendSync || !provider.resumeSync)) throw new Error("snapshot_lock_handles_open")
  const releases: Array<() => void> = []
  try {
    for (const provider of affected) provider.suspendSync!()
    for (const path of lockPaths) releases.push(acquireExclusiveSync(path, options))
    let released = false
    return () => {
      if (released) return
      released = true
      let failure: unknown = null
      for (const release of releases.reverse()) {
        try { release() } catch (error) { failure ??= error }
      }
      for (const provider of [...affected].reverse()) {
        try { provider.resumeSync!() } catch (error) { failure ??= error }
      }
      if (failure) throw failure
    }
  } catch (error) {
    for (const release of releases.reverse()) {
      try { release() } catch { /* keep the acquisition failure */ }
    }
    for (const provider of [...affected].reverse()) {
      try { provider.resumeSync!() } catch { /* keep the acquisition failure */ }
    }
    throw error
  }
}

export async function acquireFileLocks(paths: readonly string[], options: LockOptions = {}): Promise<() => Promise<void>> {
  const lockPaths = dataLockPaths(paths)
  const affected = providersFor(lockPaths)
  const releases: Array<() => Promise<void>> = []
  try {
    for (const provider of affected) await provider.suspend()
    for (const path of lockPaths) releases.push(await acquireExclusive(path, options))
    let released = false
    return async () => {
      if (released) return
      released = true
      let failure: unknown = null
      for (const release of releases.reverse()) {
        try { await release() } catch (error) { failure ??= error }
      }
      for (const provider of [...affected].reverse()) {
        try { await provider.resume() } catch (error) { failure ??= error }
      }
      if (failure) throw failure
    }
  } catch (error) {
    for (const release of releases.reverse()) {
      try { await release() } catch { /* keep the acquisition failure */ }
    }
    for (const provider of [...affected].reverse()) {
      try { await provider.resume() } catch { /* keep the acquisition failure */ }
    }
    throw error
  }
}

export interface LockProbeOptions {
  /** When false, the probe only inspects existing state and never creates lock files. */
  create?: boolean
}

function inspectExistingLock(path: string): LockProbe {
  if (!existsSync(path)) return "free"
  let db: DatabaseSync | undefined
  try {
    db = new DatabaseSync(path, { timeout: 0 })
    const journal = db.prepare("PRAGMA journal_mode").get() as Record<string, unknown> | undefined
    if (String(Object.values(journal ?? {})[0] ?? "").toLowerCase() !== "delete") return "unknown"
    if (existsSync(`${path}-wal`)) return "unknown"
    db.exec("BEGIN EXCLUSIVE")
    return "free"
  } catch (error) {
    return busy(error) ? "held" : "unknown"
  } finally {
    if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
  }
}

export function probeLockState(path: string, options: LockProbeOptions = {}): LockProbe {
  const lockPath = lockDatabasePath(path)
  const state = states.get(lockPath)
  if (state && state.mode !== "free") return "held"
  if (options.create === false) {
    const owner = readOwner(resolve(path))
    if (owner) {
      const alive = ownerAlive(owner)
      if (alive === true) return "held"
      if (alive === undefined) return "unknown"
    }
    return inspectExistingLock(lockPath)
  }
  let db: DatabaseSync | undefined
  try {
    db = openLockDatabase(lockPath)
    db.exec("BEGIN EXCLUSIVE")
    return "free"
  } catch (error) {
    return busy(error) ? "held" : "unknown"
  } finally {
    if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
  }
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

export function openDatabaseWithGate(file: string, options: { readOnly?: boolean; timeout?: number } = {}): { db: DatabaseSync; release: () => void } {
  const expected = physicalDatabasePath(file)
  const releaseLock = acquireDataOpenPermit(file)
  let db: DatabaseSync | null = null
  try {
    const blocked = restoreStateBlock(file)
    if (blocked) throw new Error(`restore_open_blocked:${blocked}`)
    db = new DatabaseSync(file, options)
    verifyDatabaseIdentity(file, expected)
    const handle = db
    let released = false
    const release = () => {
      if (released) return
      let closed = false
      handle.close()
      closed = (handle as unknown as { isOpen?: boolean }).isOpen !== true
      if (!closed) throw new Error("database_close_unconfirmed")
      released = true
      releaseLock()
    }
    return {
      db: handle,
      release,
    }
  } catch (error) {
    if (db) { try { db.close() } catch { /* already closed */ } }
    releaseLock()
    throw error
  }
}