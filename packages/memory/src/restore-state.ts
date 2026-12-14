import { closeSync, fsyncSync, openSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs"
import { dirname, join, resolve } from "node:path"
import { databaseLockPath } from "./database-path.js"
import { fsyncDirectorySync, renameWithRetrySync, restoreTempNonce } from "./durable-fs.js"

const BLOCKING = new Set(["restore_prepared", "restoring", "final_prepared", "indeterminate"])
const TERMINAL = new Set(["restore_complete", "closed", "rolled_back", "failed"])
const JOURNAL = /^journal-[0-9a-f-]+\.json$/

export interface RestoreMarker {
  generation: string
  journal: string
  targets: string[]
  updated_at: string
}

export function restoreMarkerPathForLock(lockPath: string): string {
  return `${resolve(lockPath)}.restore.json`
}

export function restoreMarkerPathForFile(file: string): string {
  return restoreMarkerPathForLock(databaseLockPath(file))
}

export function removeRestoreMarker(file: string): boolean {
  const marker = restoreMarkerPathForFile(file)
  try {
    const value = JSON.parse(readFileSync(marker, "utf8")) as Partial<RestoreMarker>
    if (typeof value.generation !== "string" || typeof value.journal !== "string" || !Array.isArray(value.targets)) return false
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") return false
    return false
  }
  rmSync(marker, { force: true })
  fsyncDirectorySync(dirname(marker))
  return true
}

/** Writes one marker per physical lock. The caller must hold every affected exclusive lock. */
export function writeRestoreMarkers(files: readonly string[], journal: string, generation: string): void {
  const groups = new Map<string, { targets: string[]; directory: string }>()
  for (const file of files) {
    const marker = restoreMarkerPathForFile(file)
    const current = groups.get(marker) ?? { targets: [], directory: dirname(marker) }
    current.targets.push(file)
    groups.set(marker, current)
  }
  for (const [marker, group] of groups) {
    const value: RestoreMarker = {
      generation,
      journal,
      targets: [...new Set(group.targets)].sort(),
      updated_at: new Date().toISOString(),
    }
    const temporary = `${marker}.${process.pid}.${restoreTempNonce()}.tmp`
    const fd = openSync(temporary, "wx", 0o600)
    try { writeFileSync(fd, JSON.stringify(value)); fsyncSync(fd) } finally { closeSync(fd) }
    try {
      renameWithRetrySync(temporary, marker)
      fsyncDirectorySync(group.directory)
    } catch (error) {
      rmSync(temporary, { force: true })
      throw error
    }
  }
}

/** Clears only markers belonging to the journal being closed. */
export function clearRestoreMarkers(files: readonly string[], generation: string): void {
  const directories = new Set<string>()
  for (const file of files) {
    const marker = restoreMarkerPathForFile(file)
    let current: RestoreMarker | null = null
    try { current = JSON.parse(readFileSync(marker, "utf8")) as RestoreMarker } catch { /* absent or damaged markers stay blocking */ }
    if (current?.generation !== generation) continue
    rmSync(marker, { force: true })
    directories.add(dirname(marker))
  }
  for (const directory of directories) fsyncDirectorySync(directory)
}

function readMarker(marker: string): RestoreMarker | null {
  try {
    const value = JSON.parse(readFileSync(marker, "utf8")) as Partial<RestoreMarker>
    if (typeof value.generation !== "string" || typeof value.journal !== "string" || !Array.isArray(value.targets)) throw new Error("invalid")
    return value as RestoreMarker
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    return { generation: "invalid", journal: "invalid", targets: [], updated_at: "" }
  }
}

function entries(directory: string): string[] {
  try { return readdirSync(directory) } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return []
    throw error
  }
}

/**
 * Single pending-restore criterion shared by the open gate and snapshot recovery.
 * `directory` is the memory data directory (the one containing `backups/`).
 */
export function restorePendingReason(directory: string): string | null {
  const backups = join(directory, "backups")
  const names = entries(backups)
  const active = new Set<string>()
  const settled = new Set<string>()
  let reason: string | null = null
  for (const name of names) {
    if (name !== "journal.json" && !JOURNAL.test(name)) continue
    let state: { state?: unknown; generation?: unknown; restore_intents?: unknown }
    try { state = JSON.parse(readFileSync(join(backups, name), "utf8")) as typeof state } catch { return "journal_invalid" }
    if (typeof state.state !== "string") return "journal_invalid"
    if (BLOCKING.has(state.state)) {
      if (typeof state.generation === "string") active.add(state.generation)
      reason ??= state.state
    } else if (TERMINAL.has(state.state)) {
      if (typeof state.generation === "string") settled.add(state.generation)
    } else if (state.restore_intents && !TERMINAL.has(state.state)) {
      reason ??= "intent_pending"
    }
  }
  for (const name of names) {
    const rollback = /^\.rollback-(.+)$/.exec(name)
    if (rollback && !active.has(rollback[1]!) && !settled.has(rollback[1]!)) return "restore_orphan_rollback"
    if (/^\.restore-(?!source-)/.test(name)) {
      const generation = name.slice(".restore-".length)
      if (!active.has(generation) && !settled.has(generation)) reason ??= "restore_orphan_staging"
    }
    if (/^\.final-/.test(name)) {
      const generation = name.slice(".final-".length)
      if (!active.has(generation) && !settled.has(generation)) return "restore_final_pending"
    }
  }
  return reason
}

/**
 * Pending restore state published by a journal or marker only. Temporary
 * `.restore-*` directories are deliberately excluded: they may be the debris of
 * a preparation that failed before its journal was published.
 */
export function restorePublishedPendingReason(directory: string): string | null {
  const backups = join(directory, "backups")
  for (const name of entries(backups)) {
    if (name !== "journal.json" && !JOURNAL.test(name)) continue
    let state: { state?: unknown; restore_intents?: unknown }
    try { state = JSON.parse(readFileSync(join(backups, name), "utf8")) as typeof state } catch { return "journal_invalid" }
    if (typeof state.state !== "string") return "journal_invalid"
    if (BLOCKING.has(state.state)) return state.state
    if (state.restore_intents && !TERMINAL.has(state.state)) return "intent_pending"
  }
  return null
}

function candidateMemoryDirectories(file: string): string[] {
  const parent = dirname(resolve(file))
  return [...new Set([
    parent,
    join(parent, "memory"),
    resolve(parent, "..", "memory"),
  ])]
}

/**
 * Returns a blocking restore state for a database file, if any. The shared data lock must
 * already be held by the caller so the answer cannot change before the open. Environment
 * variables are deliberately ignored: markers are tied to the physical lock, and the
 * conventional memory directories are only a fallback for pre-marker journals.
 */
export function restoreStateBlock(file: string): string | null {
  const marker = readMarker(restoreMarkerPathForFile(file))
  if (marker) {
    if (marker.generation === "invalid") return "journal_invalid"
    return "restore_pending"
  }
  for (const directory of candidateMemoryDirectories(file)) {
    const reason = restorePendingReason(directory)
    if (reason) return reason
  }
  return null
}

/** Like restoreStateBlock, but orphan staging alone is not a published restore. */
export function restorePublishedStateBlock(file: string): string | null {
  const marker = readMarker(restoreMarkerPathForFile(file))
  if (marker) {
    if (marker.generation === "invalid") return "journal_invalid"
    return "restore_pending"
  }
  for (const directory of candidateMemoryDirectories(file)) {
    const reason = restorePublishedPendingReason(directory)
    if (reason) return reason
  }
  return null
}