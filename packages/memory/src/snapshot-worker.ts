import { parentPort, workerData } from "node:worker_threads"
import { constants, existsSync } from "node:fs"
import { copyFile, mkdir, readdir, readFile, rm } from "node:fs/promises"
import { dirname, join } from "node:path"
import { execFile } from "node:child_process"
import { promisify } from "node:util"
import { DatabaseSync, backup as sqliteBackup } from "node:sqlite"
import type { SnapshotTargets } from "./snapshot.js"

const execFileAsync = promisify(execFile)

export interface SnapshotWorkerInput {
  targets: SnapshotTargets
  temp: string
  deadline: number
}
export interface SnapshotWorkerDatabase { name: string; path: string; journal_mode: string }
export interface SnapshotWorkerClone { kind: "original" | "recording" | "desktop-recording"; root: string; prefix: string }
export interface SnapshotWorkerDone {
  databases: SnapshotWorkerDatabase[]
  clones: SnapshotWorkerClone[]
  excluded_recordings: string[]
}

type Message = { type: "cut-complete" } | { type: "done"; result: SnapshotWorkerDone } | { type: "error"; error: string }

const post = (message: Message) => parentPort!.postMessage(message)
const errorText = (error: unknown) => error instanceof Error ? error.message : String(error)

async function copyTree(source: string, destination: string, deadline: number): Promise<void> {
  if (!existsSync(source)) return
  await mkdir(destination, { recursive: true, mode: 0o700 })
  for (const entry of await readdir(source, { withFileTypes: true })) {
    if (Date.now() > deadline) throw new Error("snapshot_cut_timeout")
    const from = join(source, entry.name), to = join(destination, entry.name)
    if (entry.isSymbolicLink()) throw new Error("snapshot_symlink_unsupported")
    if (entry.isDirectory()) await copyTree(from, to, deadline)
    else if (entry.isFile()) {
      await mkdir(dirname(to), { recursive: true, mode: 0o700 })
      // CoW where the platform supports it; a regular copy is still safe and never a hardlink.
      await copyFile(from, to, constants.COPYFILE_FICLONE_FORCE).catch(() => copyFile(from, to))
    }
  }
}

async function cloneTree(source: string, destination: string, deadline: number): Promise<void> {
  if (!existsSync(source)) return
  await mkdir(destination, { recursive: true, mode: 0o700 })
  if (Date.now() > deadline) throw new Error("snapshot_cut_timeout")
  if (process.platform !== "win32") {
    const args = process.platform === "darwin"
      ? ["-cRP", `${source}/.`, `${destination}/.`]
      : ["-RP", "--reflink=auto", `${source}/.`, `${destination}/.`]
    try {
      await execFileAsync("cp", args, { timeout: Math.max(1, deadline - Date.now()) })
      if (Date.now() > deadline) throw new Error("snapshot_cut_timeout")
      return
    } catch (error) {
      if (error instanceof Error && error.message === "snapshot_cut_timeout") throw error
      if ((error as { killed?: boolean }).killed) throw new Error("snapshot_cut_timeout")
      await rm(destination, { recursive: true, force: true })
      await mkdir(destination, { recursive: true, mode: 0o700 })
    }
  }
  await copyTree(source, destination, deadline)
}

async function recordingInventory(root: string, deadline: number): Promise<{ finalized: string[]; excluded: string[] }> {
  const finalized: string[] = [], excluded: string[] = []
  if (!existsSync(root)) return { finalized, excluded }
  for (const entry of await readdir(root, { withFileTypes: true })) {
    if (Date.now() > deadline) throw new Error("snapshot_cut_timeout")
    if (!entry.isDirectory() || entry.isSymbolicLink()) continue
    const meta = await readFile(join(root, entry.name, "meta.json"), "utf8").then(text => JSON.parse(text) as { ended_at?: string | null }).catch(() => null)
    if (meta?.ended_at) finalized.push(entry.name)
    else excluded.push(entry.name)
  }
  return { finalized, excluded }
}

async function main() {
  const { targets, temp, deadline } = workerData as SnapshotWorkerInput
  const lockFiles = [targets.memoryDb, targets.hubDb, targets.decisionsDb]
  for (const file of lockFiles) if (!existsSync(file)) throw new Error(`snapshot_missing_database:${file}`)
  const locks: DatabaseSync[] = []
  const readers: Array<{ db: DatabaseSync; name: string; journal_mode: string }> = []
  try {
    for (const file of lockFiles) {
      const remaining = deadline - Date.now()
      if (remaining <= 0) throw new Error("snapshot_cut_timeout")
      const db = new DatabaseSync(file, { timeout: Math.max(1, remaining) })
      db.exec("BEGIN IMMEDIATE")
      db.prepare("SELECT 1 FROM sqlite_schema LIMIT 1").get()
      locks.push(db)
    }
    for (const [name, file] of [["memory.sqlite", targets.memoryDb], ["hub.db", targets.hubDb], ["decisions.sqlite", targets.decisionsDb]] as const) {
      const remaining = deadline - Date.now()
      if (remaining <= 0) throw new Error("snapshot_cut_timeout")
      const db = new DatabaseSync(file, { readOnly: true, timeout: Math.max(1, remaining) })
      db.exec("BEGIN")
      db.prepare("SELECT count(*) AS n FROM sqlite_schema").get()
      const journal = String((db.prepare("PRAGMA journal_mode").get() as { journal_mode: string }).journal_mode)
      readers.push({ db, name, journal_mode: journal })
    }
    const clones: SnapshotWorkerClone[] = []
    const originals = join(temp, "cut", "originals")
    await cloneTree(targets.originals, originals, deadline)
    clones.push({ kind: "original", root: originals, prefix: "originals" })
    const recordings = join(temp, "cut", "recordings")
    await cloneTree(targets.recordings, recordings, deadline)
    clones.push({ kind: "recording", root: recordings, prefix: "recordings" })
    const excluded: string[] = []
    if (targets.desktopRecordings) {
      const desktop = join(temp, "cut", "desktop-recordings")
      const inventory = await recordingInventory(targets.desktopRecordings, deadline)
      excluded.push(...inventory.excluded)
      await mkdir(desktop, { recursive: true, mode: 0o700 })
      for (const id of inventory.finalized) await cloneTree(join(targets.desktopRecordings, id), join(desktop, id), deadline)
      clones.push({ kind: "desktop-recording", root: desktop, prefix: "desktop-recordings" })
    }
    for (const db of locks.reverse()) {
      try { db.exec("ROLLBACK") } catch { /* already closed */ }
      try { db.close() } catch { /* already closed */ }
    }
    locks.length = 0
    post({ type: "cut-complete" })

    const databases: SnapshotWorkerDatabase[] = []
    for (const reader of readers) {
      const destination = join(temp, "databases", reader.name)
      await mkdir(dirname(destination), { recursive: true, mode: 0o700 })
      await rm(destination, { force: true })
      await sqliteBackup(reader.db, destination)
      reader.db.close()
      databases.push({ name: reader.name, path: destination, journal_mode: reader.journal_mode })
    }
    readers.length = 0
    post({ type: "done", result: { databases, clones, excluded_recordings: excluded } })
  } catch (error) {
    post({ type: "error", error: errorText(error) })
  } finally {
    for (const db of locks.reverse()) {
      try { db.exec("ROLLBACK") } catch { /* already closed */ }
      try { db.close() } catch { /* already closed */ }
    }
    for (const reader of readers) { try { reader.db.close() } catch { /* already closed */ } }
  }
}

void main().finally(() => { setTimeout(() => process.exit(0), 10).unref() })