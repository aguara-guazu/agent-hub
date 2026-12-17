import { parentPort, workerData } from "node:worker_threads"
import { createReadStream, createWriteStream, existsSync, lstatSync, readdirSync, rmSync } from "node:fs"
import { lstat, mkdir, readdir, rm } from "node:fs/promises"
import { dirname, join } from "node:path"
import { execFile } from "node:child_process"
import { performance } from "node:perf_hooks"
import { pipeline } from "node:stream/promises"
import { promisify } from "node:util"
import { DatabaseSync, backup as sqliteBackup } from "node:sqlite"
import type { SnapshotTargets } from "./snapshot.js"
import { acquireSharedLockSync, dataLockPath, isReservedRecordingsLockName } from "./file-lock.js"
import { restoreStateBlock } from "./restore-state.js"
import { databaseFileIdentity, verifyDatabaseFileIdentity, type DatabaseFileIdentity } from "./database-path.js"

const execFileAsync = promisify(execFile)
const RECORDING_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/

export type SnapshotWorkerDatabaseName = "memory.sqlite" | "hub.db" | "decisions.sqlite"
export interface SnapshotWorkerSource {
  name: SnapshotWorkerDatabaseName
  path: string
  identity: DatabaseFileIdentity | null
}
export interface SnapshotWorkerInput {
  reportCopy?: boolean
  targets: SnapshotTargets
  /** Physical identities captured by the parent while it held the shared data locks. */
  databases?: SnapshotWorkerSource[]
  temp: string
  /** Wall-clock deadline; converted to a monotonic budget when the worker starts. */
  deadline: number
  /** Desktop recording IDs frozen by the pause ACK; nothing else is cloned. */
  desktopRecordingIds: string[]
}
export interface SnapshotWorkerDatabase { name: string; path: string; journal_mode: string }
export interface SnapshotWorkerClone { kind: "original" | "recording" | "desktop-recording"; root: string; prefix: string }
export interface SnapshotWorkerDone {
  databases: SnapshotWorkerDatabase[]
  clones: SnapshotWorkerClone[]
  excluded_recordings: string[]
  absent_databases: string[]
}

type Message = { type: "copy"; bytes: number } | { type: "cut-complete" } | { type: "done"; result: SnapshotWorkerDone } | { type: "error"; error: string }

const post = (message: Message) => parentPort!.postMessage(message)
const errorText = (error: unknown) => error instanceof Error ? error.message : String(error)

interface Deadline {
  expired: () => boolean
  remaining: () => number
}

function deadlineFrom(wallClock: number): Deadline {
  const started = performance.now()
  const budget = Math.max(0, wallClock - Date.now())
  return {
    expired: () => performance.now() - started > budget,
    remaining: () => Math.max(0, budget - (performance.now() - started)),
  }
}

function check(deadline: Deadline): void {
  if (deadline.expired()) throw new Error("snapshot_cut_timeout")
}

// Un solo corte por worker. Sumar archivos chicos y enviar solo bytes nuevos.
const reportCopy = (workerData as SnapshotWorkerInput).reportCopy
let copied = 0, sent = 0, lastReport = -Infinity
function progress(bytes: number, complete = false) {
  const total = copied + bytes
  if (complete) copied = total
  if (!reportCopy || total <= sent || performance.now() - lastReport < 500) return
  post({ type: "copy", bytes: total })
  sent = total
  lastReport = performance.now()
}

// cp puede clonar el árbol o copiarlo lentamente. Medir solo archivos ya
// escritos en el destino, sin seguir enlaces y sin superponer recorridos.
async function destinationBytes(root: string, active: () => boolean): Promise<number> {
  let size = 0
  for (const entry of await readdir(root, { withFileTypes: true })) {
    if (!active()) break
    if (isReservedRecordingsLockName(entry.name)) continue
    const path = join(root, entry.name)
    if (entry.isDirectory()) size += await destinationBytes(path, active)
    else if (entry.isFile()) size += (await lstat(path)).size
  }
  return size
}

function observeCopy(destination: string) {
  let active = true
  const sample = async () => {
    try {
      const bytes = await destinationBytes(destination, () => active)
      if (active) progress(bytes)
    } catch { /* cp todavía puede estar reemplazando una entrada */ }
    if (active) timer = setTimeout(sample, 1000)
  }
  let timer = setTimeout(sample, 1000)
  return () => { active = false; clearTimeout(timer) }
}

/** A plain copy that aborts at the monotonic cut deadline instead of overrunning it. */
async function copyFileGuarded(from: string, to: string, deadline: Deadline): Promise<void> {
  check(deadline)
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), Math.max(1, deadline.remaining()))
  try {
    const output = createWriteStream(to, { flags: "wx", mode: 0o600 })
    if (reportCopy) output.on("drain", () => progress(output.bytesWritten))
    await pipeline(createReadStream(from), output, { signal: controller.signal })
    progress(output.bytesWritten, true)
  } catch (error) {
    if (controller.signal.aborted || deadline.expired()) throw new Error("snapshot_cut_timeout")
    throw error
  } finally { clearTimeout(timer) }
  check(deadline)
}

function pruneReservedCoordinationFiles(root: string): void {
  if (!existsSync(root)) return
  for (const entry of readdirSync(root, { withFileTypes: true })) {
    const path = join(root, entry.name)
    if (isReservedRecordingsLockName(entry.name)) {
      rmSync(path, { recursive: true, force: true })
    } else if (entry.isDirectory() && !entry.isSymbolicLink()) {
      pruneReservedCoordinationFiles(path)
    } else if (reportCopy && entry.isFile()) {
      progress(lstatSync(path).size, true)
    }
  }
}

async function copyTree(source: string, destination: string, deadline: Deadline): Promise<void> {
  if (!existsSync(source)) return
  await mkdir(destination, { recursive: true, mode: 0o700 })
  for (const entry of await readdir(source, { withFileTypes: true })) {
    check(deadline)
    if (isReservedRecordingsLockName(entry.name)) continue
    const from = join(source, entry.name), to = join(destination, entry.name)
    if (entry.isSymbolicLink()) throw new Error("snapshot_symlink_unsupported")
    if (entry.isDirectory()) await copyTree(from, to, deadline)
    else if (entry.isFile()) {
      await mkdir(dirname(to), { recursive: true, mode: 0o700 })
      await copyFileGuarded(from, to, deadline)
    }
  }
}

async function cloneTree(source: string, destination: string, deadline: Deadline): Promise<void> {
  if (!existsSync(source)) return
  check(deadline)
  await mkdir(destination, { recursive: true, mode: 0o700 })
  if (process.platform !== "win32") {
    const args = process.platform === "darwin"
      ? ["-cRP", `${source}/.`, `${destination}/.`]
      : ["-RP", "--reflink=auto", `${source}/.`, `${destination}/.`]
    try {
      const stop = reportCopy ? observeCopy(destination) : undefined
      try {
        await execFileAsync("cp", args, { timeout: Math.max(1, Math.floor(deadline.remaining())), killSignal: "SIGKILL" })
      } finally { stop?.() }
      check(deadline)
      pruneReservedCoordinationFiles(destination)
      return
    } catch (error) {
      if (error instanceof Error && error.message === "snapshot_cut_timeout") throw error
      if ((error as { killed?: boolean }).killed || deadline.expired()) throw new Error("snapshot_cut_timeout")
      const code = (error as NodeJS.ErrnoException).code
      if (code === "ERR_OUT_OF_RANGE" || code === "ERR_INVALID_ARG_TYPE" || code === "ERR_INVALID_ARG_VALUE") throw error
      // El intento parcial de cp se descarta. Contar desde el último árbol completo.
      sent = copied
      await rm(destination, { recursive: true, force: true })
      await mkdir(destination, { recursive: true, mode: 0o700 })
    }
  }
  await copyTree(source, destination, deadline)
}

async function desktopInventory(root: string, frozen: readonly string[], deadline: Deadline): Promise<string[]> {
  if (!existsSync(root)) return []
  const keep = new Set(frozen)
  const excluded: string[] = []
  for (const entry of await readdir(root, { withFileTypes: true })) {
    check(deadline)
    if (!entry.isDirectory() || entry.isSymbolicLink() || !RECORDING_ID.test(entry.name)) continue
    if (!keep.has(entry.name)) excluded.push(entry.name)
  }
  return excluded.sort()
}

async function main() {
  const input = workerData as SnapshotWorkerInput
  const { targets, temp, deadline: wallClock, desktopRecordingIds } = input
  const deadline = deadlineFrom(wallClock)
  const lockFiles = [targets.memoryDb, targets.hubDb, targets.decisionsDb]
  const names = ["memory.sqlite", "hub.db", "decisions.sqlite"] as const
  interface Resource { release: () => void | Promise<void>; released: boolean }
  const resources: Resource[] = []
  const writerResources: Resource[] = []
  const readers: Array<{ db: DatabaseSync; name: string; journal_mode: string }> = []
  const absent: string[] = []
  const present: SnapshotWorkerSource[] = []
  const releaseResource = async (resource: Resource) => {
    if (resource.released) return
    resource.released = true
    await resource.release()
  }
  const pop = async () => {
    while (resources.length) {
      const resource = resources.pop()!
      if (!resource.released) { await releaseResource(resource); return }
    }
  }
  try {
    const sources: SnapshotWorkerSource[] = input.databases ?? names.map((name, index) => {
      const path = lockFiles[index]!
      if (!existsSync(path)) return { name, path, identity: null }
      const identity = databaseFileIdentity(path)
      return { name, path: identity.path, identity }
    })
    for (let index = 0; index < lockFiles.length; index++) {
      const name = names[index]!
      const source = sources[index]!
      const lockTarget = source.identity?.path ?? source.path
      const release = acquireSharedLockSync(dataLockPath(lockTarget))
      resources.push({ release, released: false })
      const blocked = restoreStateBlock(lockTarget)
      if (blocked) throw new Error(`restore_open_blocked:${blocked}`)
      if (!source.identity) { absent.push(name); continue }
      verifyDatabaseFileIdentity(source.identity)
      present.push({ name, path: source.identity.path, identity: source.identity })
    }
    // every writer barrier is durable before any read transaction fixes the cut.
    for (const source of present) {
      const identity = source.identity!
      const remaining = deadline.remaining()
      if (remaining <= 0) throw new Error("snapshot_cut_timeout")
      verifyDatabaseFileIdentity(identity)
      const db = new DatabaseSync(identity.path, { timeout: Math.max(1, Math.ceil(remaining)) })
      const resource: Resource = {
        release: async () => {
          try { db.exec("ROLLBACK") } catch { /* already closed */ }
          try { db.close() } catch { /* already closed */ }
        },
        released: false,
      }
      resources.push(resource)
      verifyDatabaseFileIdentity(identity)
      writerResources.push(resource)
      db.exec("BEGIN IMMEDIATE")
    }
    for (const source of present) {
      const identity = source.identity!
      const remaining = deadline.remaining()
      if (remaining <= 0) throw new Error("snapshot_cut_timeout")
      verifyDatabaseFileIdentity(identity)
      const db = new DatabaseSync(identity.path, { readOnly: true, timeout: Math.max(1, Math.ceil(remaining)) })
      const reader = { db, name: source.name, journal_mode: "" }
      resources.push({ release: () => { try { reader.db.close() } catch { /* already closed */ } }, released: false })
      verifyDatabaseFileIdentity(identity)
      readers.push(reader)
      db.exec("BEGIN")
      db.prepare("SELECT count(*) AS n FROM sqlite_schema").get()
      reader.journal_mode = String((db.prepare("PRAGMA journal_mode").get() as { journal_mode: string }).journal_mode)
    }
    // The read transactions now retain one coherent generation; drop write barriers LIFO.
    for (let index = writerResources.length - 1; index >= 0; index--) await releaseResource(writerResources[index]!)
    const clones: SnapshotWorkerClone[] = []
    const originals = join(temp, "cut", "originals")
    const hasOriginals = existsSync(targets.originals)
    await cloneTree(targets.originals, originals, deadline)
    if (hasOriginals) clones.push({ kind: "original", root: originals, prefix: "originals" })
    const recordings = join(temp, "cut", "recordings")
    const hasRecordings = existsSync(targets.recordings)
    await cloneTree(targets.recordings, recordings, deadline)
    if (hasRecordings) clones.push({ kind: "recording", root: recordings, prefix: "recordings" })
    let excluded: string[] = []
    if (targets.desktopRecordings) {
      const desktop = join(temp, "cut", "desktop-recordings")
      const hasDesktop = existsSync(targets.desktopRecordings)
      await mkdir(desktop, { recursive: true, mode: 0o700 })
      excluded = await desktopInventory(targets.desktopRecordings, desktopRecordingIds, deadline)
      for (const id of desktopRecordingIds) {
        if (!RECORDING_ID.test(id)) throw new Error("snapshot_recording_invalid")
        const source = join(targets.desktopRecordings, id)
        if (existsSync(source)) await cloneTree(source, join(desktop, id), deadline)
      }
      if (hasDesktop) clones.push({ kind: "desktop-recording", root: desktop, prefix: "desktop-recordings" })
    }
    check(deadline)
    post({ type: "cut-complete" })

    const databases: SnapshotWorkerDatabase[] = []
    for (const reader of [...readers].reverse()) {
      const destination = join(temp, "databases", reader.name)
      await mkdir(dirname(destination), { recursive: true, mode: 0o700 })
      await rm(destination, { force: true })
      if (reportCopy) {
        const page = Number(reader.db.prepare("PRAGMA page_size").get()!.page_size)
        await sqliteBackup(reader.db, destination, {
          progress: ({ totalPages, remainingPages }) => progress((totalPages - remainingPages) * page),
        })
        progress((await lstat(destination)).size, true)
      } else await sqliteBackup(reader.db, destination)
      databases.push({ name: reader.name, path: destination, journal_mode: reader.journal_mode })
      await pop()
    }
    readers.length = 0
    databases.reverse()
    if (reportCopy && copied > sent) post({ type: "copy", bytes: copied })
    post({ type: "done", result: { databases, clones, excluded_recordings: excluded, absent_databases: absent } })
  } catch (error) {
    post({ type: "error", error: errorText(error) })
  } finally {
    while (resources.length) {
      try { await pop() } catch { /* already closed */ }
    }
  }
}

void main().finally(() => { setTimeout(() => process.exit(0), 10).unref() })
