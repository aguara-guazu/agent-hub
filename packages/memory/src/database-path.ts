import { realpathSync, statSync } from "node:fs"
import { basename, dirname, join, resolve } from "node:path"

export const MEMORY_FILE = "memory-v1.sqlite"
export const PREVIOUS_MEMORY_FILE = "memory.sqlite"

// The lock may create intermediate directories. Resolve the existing prefix first
// so that the lock and the new file agree even under a symlink such as macOS /tmp.
function resolveNewDatabase(absolute: string): string {
  let parent = dirname(absolute)
  let suffix = basename(absolute)
  for (;;) {
    try { return join(realpathSync(parent), suffix) } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT" || dirname(parent) === parent) throw error
    }
    suffix = join(basename(parent), suffix)
    parent = dirname(parent)
  }
}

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
  return resolveNewDatabase(absolute)
}

/**
 * Lock path for a database that may be a pending two-link publication.
 * Identity checks still reject unsupported hard links before opening it.
 */
export function physicalDatabasePathForLock(file: string): string {
  const absolute = resolve(file)
  try {
    return realpathSync(absolute)
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code
    if (code !== "ENOENT") throw error
  }
  return resolveNewDatabase(absolute)
}

/** The lock lives beside the resolved database, where SQLite creates WAL and SHM. */
export function databaseLockPath(file: string): string {
  return join(dirname(physicalDatabasePathForLock(file)), ".agenthub.lock")
}

export interface DatabaseFileIdentity { path: string; dev: number; ino: number }

export function databaseFileIdentity(file: string): DatabaseFileIdentity {
  const path = physicalDatabasePath(file)
  const info = statSync(path)
  if (!info.isFile()) throw new Error("database_identity_invalid")
  if (info.nlink > 1) throw new Error("database_hardlink_unsupported")
  return { path, dev: info.dev, ino: info.ino }
}

export function verifyDatabaseFileIdentity(identity: DatabaseFileIdentity): void {
  const info = statSync(identity.path)
  if (!info.isFile() || info.dev !== identity.dev || info.ino !== identity.ino || realpathSync(identity.path) !== identity.path) {
    throw new Error("database_identity_changed")
  }
  if (info.nlink > 1) throw new Error("database_hardlink_unsupported")
}