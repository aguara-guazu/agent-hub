import { spawnSync } from "node:child_process"
import { randomUUID } from "node:crypto"
import { closeSync, existsSync, lstatSync, mkdirSync, openSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { dirname, join, resolve } from "node:path"
import { DatabaseSync } from "node:sqlite"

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

interface LockState {
  db: DatabaseSync | null
  sharedCount: number
  exclusive: boolean
}

/** One lock database per data directory; the .sqlite suffix is added by the lock implementation. */
export function memoryDataLockPath(file: string): string {
  const root = process.env.AGENTHUB_DATABASE_PATH ? dirname(process.env.AGENTHUB_DATABASE_PATH) : dirname(dirname(file))
  return join(root, ".agenthub.lock")
}

export function hubDataLockPath(file: string): string {
  return join(dirname(file), ".agenthub.lock")
}

function lockDatabasePath(path: string): string {
  return `${path}.sqlite`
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

const selfStart = processBirth(process.pid) ?? `unknown:${process.pid}`

function readOwner(path: string): LockOwner | null {
  try {
    const value = JSON.parse(readFileSync(path, "utf8")) as Partial<LockOwner>
    if (typeof value.pid !== "number" || typeof value.started !== "string" || typeof value.token !== "string") return null
    return value as LockOwner
  } catch { return null }
}

function ownerAlive(owner: LockOwner): boolean | undefined {
  if (owner.pid === process.pid) return owner.started === selfStart
  if (owner.started.startsWith("unknown:")) return undefined
  const birth = processBirth(owner.pid)
  if (birth === null) return false
  if (birth === undefined) return undefined
  return birth === owner.started
}

function ownerForSelf(): LockOwner {
  return { pid: process.pid, started: selfStart, token: randomUUID() }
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
  return new DatabaseSync(path, { timeout: 0 })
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

function acquireSharedDatabaseSync(path: string, timeoutMs: number, retryMs: number): DatabaseSync {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    let db: DatabaseSync | undefined
    try {
      db = openLockDatabase(path)
      beginShared(db)
      return db
    } catch (error) {
      try { db?.close() } catch { /* already closed */ }
      if (!busy(error)) throw error
      const remaining = deadline - Date.now()
      if (remaining <= 0) throw new Error("snapshot_lock_timeout")
      sleepSync(Math.min(retryMs, remaining))
    }
  }
}

async function acquireSharedDatabase(path: string, timeoutMs: number, retryMs: number): Promise<DatabaseSync> {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    let db: DatabaseSync | undefined
    try {
      db = openLockDatabase(path)
      beginShared(db)
      return db
    } catch (error) {
      try { db?.close() } catch { /* already closed */ }
      if (!busy(error)) throw error
      const remaining = deadline - Date.now()
      if (remaining <= 0) throw new Error("snapshot_lock_timeout")
      await new Promise(resolve => setTimeout(resolve, Math.min(retryMs, remaining)))
    }
  }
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

function beginSharedOnExistingSync(db: DatabaseSync, timeoutMs: number, retryMs: number): void {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    try { beginShared(db); return } catch (error) {
      try { db.exec("ROLLBACK") } catch { /* no transaction */ }
      if (!busy(error)) throw error
      const remaining = deadline - Date.now()
      if (remaining <= 0) throw new Error("snapshot_lock_timeout")
      sleepSync(Math.min(retryMs, remaining))
    }
  }
}

async function beginSharedOnExisting(db: DatabaseSync, timeoutMs: number, retryMs: number): Promise<void> {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    try { beginShared(db); return } catch (error) {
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

function stateFor(lockPath: string): LockState {
  let state = states.get(lockPath)
  if (!state) {
    state = { db: null, sharedCount: 0, exclusive: false }
    states.set(lockPath, state)
  }
  return state
}

function releaseShared(lockPath: string, state: LockState): void {
  if (state.sharedCount > 0) state.sharedCount--
  if (state.sharedCount > 0 || state.exclusive) return
  const db = state.db
  state.db = null
  states.delete(lockPath)
  if (db) releaseDatabase(db)
}

function sharedRelease(lockPath: string, state: LockState): () => void {
  let released = false
  return () => {
    if (released) return
    released = true
    releaseShared(lockPath, state)
  }
}

export function acquireSharedLockSync(path: string, options: LockOptions = {}): () => void {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const lockPath = resolve(lockDatabasePath(path))
  const state = stateFor(lockPath)
  state.sharedCount++
  if (state.exclusive || state.db) return sharedRelease(lockPath, state)
  try {
    state.db = acquireSharedDatabaseSync(lockPath, timeout, retry)
    return sharedRelease(lockPath, state)
  } catch (error) {
    releaseShared(lockPath, state)
    throw error
  }
}

export async function acquireSharedLock(path: string, options: LockOptions = {}): Promise<() => Promise<void>> {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const lockPath = resolve(lockDatabasePath(path))
  const state = stateFor(lockPath)
  state.sharedCount++
  if (state.exclusive || state.db) {
    const release = sharedRelease(lockPath, state)
    return async () => { release() }
  }
  try {
    state.db = await acquireSharedDatabase(lockPath, timeout, retry)
    const release = sharedRelease(lockPath, state)
    return async () => { release() }
  } catch (error) {
    releaseShared(lockPath, state)
    throw error
  }
}

export function acquireFileLockSync(path: string, options: LockOptions = {}): () => void {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const lockPath = resolve(lockDatabasePath(path)), ownerPath = resolve(path)
  const state = stateFor(lockPath)
  if (state.exclusive) throw new Error("snapshot_lock_reentrant")
  state.exclusive = true
  let db = state.db
  try {
    if (db) {
      try { db.exec("COMMIT") } catch { /* no transaction */ }
    } else {
      db = openLockDatabase(lockPath)
      state.db = db
    }
    beginExclusiveSync(db, timeout, retry)
    const owner = ownerForSelf()
    writeOwner(ownerPath, owner)
    let released = false
    return () => {
      if (released) return
      released = true
      try {
        if (state.sharedCount > 0) {
          try { db!.exec("COMMIT") } catch { /* no transaction */ }
          beginSharedOnExistingSync(db!, timeout, retry)
        } else {
          releaseDatabase(db!)
          state.db = null
          states.delete(lockPath)
        }
      } finally {
        clearOwner(ownerPath, owner.token)
        state.exclusive = false
        if (state.sharedCount === 0 && !state.db) states.delete(lockPath)
      }
    }
  } catch (error) {
    state.exclusive = false
    if (state.sharedCount > 0) {
      try {
        if (!db) { db = openLockDatabase(lockPath); state.db = db }
        beginSharedOnExistingSync(db, timeout, retry)
      } catch {
        if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
        state.db = null
        states.delete(lockPath)
      }
    } else if (db) {
      try { releaseDatabase(db) } catch { /* already closed */ }
      state.db = null
      states.delete(lockPath)
    }
    throw error
  }
}

export async function acquireFileLock(path: string, options: LockOptions = {}): Promise<() => Promise<void>> {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const lockPath = resolve(lockDatabasePath(path)), ownerPath = resolve(path)
  const state = stateFor(lockPath)
  if (state.exclusive) throw new Error("snapshot_lock_reentrant")
  state.exclusive = true
  let db = state.db
  try {
    if (db) {
      try { db.exec("COMMIT") } catch { /* no transaction */ }
    } else {
      db = openLockDatabase(lockPath)
      state.db = db
    }
    await beginExclusive(db, timeout, retry)
    const owner = ownerForSelf()
    writeOwner(ownerPath, owner)
    let released = false
    return async () => {
      if (released) return
      released = true
      try {
        if (state.sharedCount > 0) {
          try { db!.exec("COMMIT") } catch { /* no transaction */ }
          await beginSharedOnExisting(db!, timeout, retry)
        } else {
          releaseDatabase(db!)
          state.db = null
          states.delete(lockPath)
        }
      } finally {
        clearOwner(ownerPath, owner.token)
        state.exclusive = false
        if (state.sharedCount === 0 && !state.db) states.delete(lockPath)
      }
    }
  } catch (error) {
    state.exclusive = false
    if (state.sharedCount > 0) {
      try {
        if (!db) { db = openLockDatabase(lockPath); state.db = db }
        await beginSharedOnExisting(db, timeout, retry)
      } catch {
        if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
        state.db = null
        states.delete(lockPath)
      }
    } else if (db) {
      try { releaseDatabase(db) } catch { /* already closed */ }
      state.db = null
      states.delete(lockPath)
    }
    throw error
  }
}

export function lockOwnerAlive(path: string): boolean | undefined {
  if (!existsSync(path)) return false
  const owner = readOwner(path)
  return owner ? ownerAlive(owner) : undefined
}

export function lockOwner(path: string): LockOwner | null {
  return readOwner(path)
}

/** True when this process or another one holds the lock; a free lock is acquired and released. */
export function probeFileLock(path: string): boolean {
  const lockPath = resolve(lockDatabasePath(path))
  const state = states.get(lockPath)
  if (state?.exclusive || state?.db) return true
  let db: DatabaseSync | undefined
  try {
    db = openLockDatabase(lockPath)
    db.exec("BEGIN EXCLUSIVE")
    return false
  } catch {
    return true
  } finally {
    if (db) { try { releaseDatabase(db) } catch { /* already closed */ } }
  }
}