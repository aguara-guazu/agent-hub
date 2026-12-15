import { statSync } from "node:fs"
import { DatabaseSync } from "node:sqlite"
import { pathToFileURL } from "node:url"
import { migrations } from "./migrations.js"

export type MigrationVersionState = "current" | "pending"

export const migrationCount = migrations.length

/** Set by the parent after a successful child migration; consumed by the background integrity check. */
export const MIGRATION_QUICK_CHECK_SETTING = "migration_quick_check_pending"

export class MigrationSchemaError extends Error {
  constructor(readonly code: "memory_schema_newer" | "memory_migration_failed", readonly detail: string) {
    super(code)
    this.name = "MigrationSchemaError"
  }
}

/** Reads schema_versions without writing, so a rejected database stays byte-identical. */
export function readMigrationVersions(file: string): number[] {
  try {
    if (!statSync(file).size) return []
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return []
    throw error
  }
  let db: DatabaseSync | null = null
  try {
    // Without a live WAL, immutable mode avoids creating -wal/-shm next to a rejected database.
    let target = file
    try {
      const wal = `${file}-wal`
      if (!statSync(wal).size) throw new Error("empty_wal")
    } catch {
      target = `${pathToFileURL(file).href}?immutable=1`
    }
    db = new DatabaseSync(target, { readOnly: true, timeout: 250 })
    const table = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='schema_versions'").get()
    if (!table) return []
    return (db.prepare("SELECT version FROM schema_versions ORDER BY version").all() as { version: number }[]).map(row => Number(row.version))
  } finally {
    try { db?.close() } catch { /* already closed */ }
  }
}

/** Accepts only the exact prefix 1…k with k <= the compiled migration count. */
export function validateMigrationVersions(versions: readonly number[]): MigrationVersionState {
  if (versions.some(version => version > migrations.length)) {
    throw new MigrationSchemaError("memory_schema_newer", `versiones=${versions.join(",")}`)
  }
  const sorted = [...versions].sort((a, b) => a - b)
  for (let i = 0; i < sorted.length; i++) {
    if (sorted[i] !== i + 1) {
      throw new MigrationSchemaError("memory_migration_failed", `versiones=${sorted.join(",")}`)
    }
  }
  return sorted.length === migrations.length ? "current" : "pending"
}