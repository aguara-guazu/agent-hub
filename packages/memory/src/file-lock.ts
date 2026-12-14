import { spawnSync } from "node:child_process"
import { randomUUID } from "node:crypto"
import { closeSync, existsSync, lstatSync, mkdirSync, openSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs"
import { basename, dirname, join, resolve } from "node:path"
import { DatabaseSync } from "node:sqlite"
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

/** Physical identity of a lock file next to the database it protects. */
export function dataLockPath(file: string): string {
  const directory = dirname(file)
  let physical = directory
  try { physical = realpathSync(directory) } catch { /* created by the caller */ }
  return join(physical, ".agenthub.lock")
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

interface DataHandleRegistration {
  close: () => void | Promise<void>
  async: boolean
}

const dataHandles = new Set<DataHandleRegistration>()

export function registerDataHandleCloser(close: () => void | Promise<void>, async = false): () => void {
  const registration: DataHandleRegistration = { close, async }
  dataHandles.add(registration)
  return () => { dataHandles.delete(registration) }
}

async function closeDataHandles(): Promise<void> {
  for (const registration of [...dataHandles]) {
    try { await registration.close() } catch { /* the handle is closed or the process is exiting */ }
  }
}

function closeDataHandlesSync(): void {
  for (const registration of [...dataHandles]) {
    if (registration.async) throw new Error("snapshot_lock_handles_open")
    try { void registration.close() } catch { /* the handle is closed or the process is exiting */ }
  }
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
      state.token = randomUUID()
      state.mode = "exclusive"
      const owner = ownerForSelf()
      writeOwner(ownerPath, owner)
      let released = false
      return () => {
        if (released) return
        released = true
        state.mode = "releasing"
        try { releaseDatabase(db!) } finally {
          clearOwner(ownerPath, owner.token)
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
      state.token = randomUUID()
      state.mode = "exclusive"
      const owner = ownerForSelf()
      writeOwner(ownerPath, owner)
      let released = false
      return async () => {
        if (released) return
        released = true
        state.mode = "releasing"
        try { releaseDatabase(db!) } finally {
          clearOwner(ownerPath, owner.token)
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
  closeDataHandlesSync()
  const releases: Array<() => void> = []
  try {
    for (const path of dataLockPaths(paths)) releases.push(acquireExclusiveSync(path, options))
    return () => { for (const release of releases.reverse()) release() }
  } catch (error) {
    for (const release of releases.reverse()) release()
    throw error
  }
}

export async function acquireFileLocks(paths: readonly string[], options: LockOptions = {}): Promise<() => Promise<void>> {
  await closeDataHandles()
  const releases: Array<() => Promise<void>> = []
  try {
    for (const path of dataLockPaths(paths)) releases.push(await acquireExclusive(path, options))
    return async () => { for (const release of releases.reverse()) await release() }
  } catch (error) {
    for (const release of releases.reverse()) await release()
    throw error
  }
}

export function probeLockState(path: string): LockProbe {
  const lockPath = lockDatabasePath(path)
  const state = states.get(lockPath)
  if (state && state.mode !== "free") return "held"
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

export function openDatabaseWithGate(file: string, options: { readOnly?: boolean; timeout?: number } = {}): { db: DatabaseSync; release: () => void } {
  const releaseLock = acquireSharedLockSync(dataLockPath(file))
  let db: DatabaseSync | null = null
  try {
    const blocked = restoreStateBlock(file)
    if (blocked) throw new Error(`restore_open_blocked:${blocked}`)
    db = new DatabaseSync(file, options)
    const handle = db
    let released = false
    const release = () => {
      if (released) return
      released = true
      try { handle.close() } finally { releaseLock() }
    }
    const unregister = registerDataHandleCloser(() => { release() }, false)
    return {
      db: handle,
      release: () => {
        unregister()
        release()
      },
    }
  } catch (error) {
    if (db) { try { db.close() } catch { /* already closed */ } }
    releaseLock()
    throw error
  }
}