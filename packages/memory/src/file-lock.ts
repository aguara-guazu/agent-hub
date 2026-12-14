import { spawnSync } from "node:child_process"
import { randomUUID } from "node:crypto"
import { closeSync, existsSync, lstatSync, mkdirSync, openSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { dirname, resolve } from "node:path"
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

const held = new Set<string>()

function acquireDatabaseSync(path: string, timeoutMs: number, retryMs: number): DatabaseSync {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    let db: DatabaseSync | undefined
    try {
      db = openLockDatabase(path)
      db.exec("PRAGMA locking_mode=EXCLUSIVE")
      db.exec("BEGIN EXCLUSIVE")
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

async function acquireDatabase(path: string, timeoutMs: number, retryMs: number): Promise<DatabaseSync> {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    let db: DatabaseSync | undefined
    try {
      db = openLockDatabase(path)
      db.exec("PRAGMA locking_mode=EXCLUSIVE")
      db.exec("BEGIN EXCLUSIVE")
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

function releaseDatabase(db: DatabaseSync): void {
  try { db.exec("ROLLBACK") } catch { /* no transaction */ }
  db.close()
}

export function acquireFileLockSync(path: string, options: LockOptions = {}): () => void {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const lockPath = resolve(lockDatabasePath(path)), ownerPath = resolve(path)
  if (held.has(lockPath)) throw new Error("snapshot_lock_reentrant")
  held.add(lockPath)
  try {
    const db = acquireDatabaseSync(lockPath, timeout, retry)
    const owner = ownerForSelf()
    try {
      writeOwner(ownerPath, owner)
    } catch (error) {
      releaseDatabase(db)
      throw error
    }
    let released = false
    return () => {
      if (released) return
      released = true
      try { releaseDatabase(db) } finally {
        clearOwner(ownerPath, owner.token)
        held.delete(lockPath)
      }
    }
  } catch (error) {
    held.delete(lockPath)
    throw error
  }
}

export async function acquireFileLock(path: string, options: LockOptions = {}): Promise<() => Promise<void>> {
  const timeout = options.timeoutMs ?? 30_000, retry = Math.max(5, options.retryMs ?? 10)
  const lockPath = resolve(lockDatabasePath(path)), ownerPath = resolve(path)
  const started = Date.now()
  while (held.has(lockPath)) {
    if (Date.now() - started > timeout) throw new Error("snapshot_lock_timeout")
    await new Promise(resolve => setTimeout(resolve, retry))
  }
  held.add(lockPath)
  try {
    const db = await acquireDatabase(lockPath, Math.max(0, timeout - (Date.now() - started)), retry)
    const owner = ownerForSelf()
    try {
      writeOwner(ownerPath, owner)
    } catch (error) {
      releaseDatabase(db)
      throw error
    }
    let released = false
    return async () => {
      if (released) return
      released = true
      try { releaseDatabase(db) } finally {
        clearOwner(ownerPath, owner.token)
        held.delete(lockPath)
      }
    }
  } catch (error) {
    held.delete(lockPath)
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

/**
 * Returns true when another process holds the OS lock. A free lock is acquired and released
 * immediately so a crashed owner never leaves a stale marker behind.
 */
export function probeFileLock(path: string): boolean {
  const lockPath = resolve(lockDatabasePath(path))
  if (held.has(lockPath)) return true
  let db: DatabaseSync | undefined
  try {
    db = openLockDatabase(lockPath)
    db.exec("PRAGMA locking_mode=EXCLUSIVE")
    db.exec("BEGIN EXCLUSIVE")
    return false
  } catch {
    return true
  } finally {
    try { db?.close() } catch { /* already closed */ }
  }
}