import { spawnSync } from "node:child_process"
import { randomUUID } from "node:crypto"
import { closeSync, existsSync, mkdirSync, openSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs"
import { mkdir, open, readFile, rm } from "node:fs/promises"
import { dirname } from "node:path"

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

function linuxBirth(pid: number): string | null | undefined {
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, "utf8")
    const boot = readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim()
    const ticks = stat.slice(stat.lastIndexOf(")") + 2).split(" ")[19]
    return ticks && /^\d+$/.test(ticks) && boot ? `linux:${boot}:${ticks}` : undefined
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === "ENOENT" ? null : undefined
  }
}

/** null proves the process is gone; undefined means it cannot be inspected. */
function processBirth(pid: number): string | null | undefined {
  if (!Number.isSafeInteger(pid) || pid < 1) return undefined
  if (process.platform === "linux") return linuxBirth(pid)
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
  if (!owner.started) return undefined
  return birth === owner.started
}

function stale(path: string, staleMs: number): boolean {
  try { return Date.now() - statSync(path).mtimeMs > staleMs } catch { return false }
}

function acquireSync(path: string, options: LockOptions): () => void {
  const timeout = options.timeoutMs ?? 30_000, staleMs = options.staleMs ?? 15 * 60_000, retry = options.retryMs ?? 100
  const started = Date.now(), sleeper = new Int32Array(new SharedArrayBuffer(4))
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 })
  for (;;) {
    const owner: LockOwner = { pid: process.pid, started: selfStart, token: randomUUID() }
    try {
      const fd = openSync(path, "wx", 0o600)
      try { writeFileSync(fd, JSON.stringify(owner)); } finally { closeSync(fd) }
      return () => {
        const current = readOwner(path)
        if (current?.token === owner.token) rmSync(path, { force: true })
      }
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error
    }
    const current = readOwner(path)
    if (current) {
      const alive = ownerAlive(current)
      if (alive === false) { rmSync(path, { force: true }); continue }
      if (alive === undefined && stale(path, staleMs)) { rmSync(path, { force: true }); continue }
    } else if (stale(path, Math.min(staleMs, 5_000))) {
      rmSync(path, { force: true })
      continue
    }
    if (Date.now() - started > timeout) throw new Error("snapshot_lock_timeout")
    Atomics.wait(sleeper, 0, 0, retry)
  }
}

async function acquire(path: string, options: LockOptions): Promise<() => Promise<void>> {
  const timeout = options.timeoutMs ?? 30_000, staleMs = options.staleMs ?? 15 * 60_000, retry = options.retryMs ?? 100
  const started = Date.now()
  await mkdir(dirname(path), { recursive: true, mode: 0o700 })
  for (;;) {
    const owner: LockOwner = { pid: process.pid, started: selfStart, token: randomUUID() }
    try {
      const handle = await open(path, "wx", 0o600)
      try { await handle.writeFile(JSON.stringify(owner)); await handle.sync() } finally { await handle.close() }
      return async () => {
        const current = await readFile(path, "utf8").then(text => JSON.parse(text) as LockOwner).catch(() => null)
        if (current?.token === owner.token) await rm(path, { force: true })
      }
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error
    }
    const current = await readFile(path, "utf8").then(text => JSON.parse(text) as LockOwner).catch(() => null)
    if (current && typeof current.pid === "number" && typeof current.started === "string" && typeof current.token === "string") {
      const alive = ownerAlive(current)
      if (alive === false) { await rm(path, { force: true }); continue }
      if (alive === undefined && stale(path, staleMs)) { await rm(path, { force: true }); continue }
    } else if (stale(path, Math.min(staleMs, 5_000))) {
      await rm(path, { force: true })
      continue
    }
    if (Date.now() - started > timeout) throw new Error("snapshot_lock_timeout")
    await new Promise(resolve => setTimeout(resolve, retry))
  }
}

export function acquireFileLockSync(path: string, options: LockOptions = {}): () => void {
  return acquireSync(path, options)
}

export function acquireFileLock(path: string, options: LockOptions = {}): Promise<() => Promise<void>> {
  return acquire(path, options)
}

export function lockOwnerAlive(path: string): boolean | undefined {
  if (!existsSync(path)) return false
  const owner = readOwner(path)
  return owner ? ownerAlive(owner) : undefined
}

export function lockOwner(path: string): LockOwner | null {
  return readOwner(path)
}
