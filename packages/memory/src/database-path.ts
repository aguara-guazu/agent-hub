import { realpathSync, statSync } from "node:fs"
import { basename, dirname, join, resolve } from "node:path"

/**
 * Physical identity of a SQLite database. Resolving only the parent directory is not enough:
 * a symlink to the file can put its WAL/SHM under a different lock.
 */
export function physicalDatabasePath(file: string): string {
  const absolute = resolve(file)
  try {
    const info = statSync(absolute)
    if (info.nlink > 1) throw new Error("database_hardlink_unsupported")
    return realpathSync(absolute)
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code
    if (code !== "ENOENT") throw error
  }
  let parent = dirname(absolute)
  try { parent = realpathSync(parent) } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
  }
  return join(parent, basename(absolute))
}

/** The lock lives beside the resolved database, where SQLite creates WAL and SHM. */
export function databaseLockPath(file: string): string {
  return join(dirname(physicalDatabasePath(file)), ".agenthub.lock")
}

/** Revalidates a database created through a path after it was resolved. */
export function verifyDatabaseIdentity(file: string, expected: string): void {
  const actual = physicalDatabasePath(file)
  if (actual !== expected) throw new Error("database_identity_changed")
  const info = statSync(actual)
  if (!info.isFile()) throw new Error("database_identity_invalid")
  if (info.nlink > 1) throw new Error("database_hardlink_unsupported")
}