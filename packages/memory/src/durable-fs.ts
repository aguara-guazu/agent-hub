import { closeSync, fsyncSync, openSync, renameSync } from "node:fs"
import { open, rename } from "node:fs/promises"
import { randomUUID } from "node:crypto"

/** Nonce shared by restore-related temporary names created by this process. */
export const RESTORE_TEMP_NONCE = randomUUID()
const currentRestoreNonces = new Set<string>([RESTORE_TEMP_NONCE])

export function restoreTempNonce(): string {
  const nonce = randomUUID()
  currentRestoreNonces.add(nonce)
  return nonce
}

export function isCurrentRestoreTempNonce(nonce: string): boolean {
  return currentRestoreNonces.has(nonce)
}

function retryable(error: unknown): boolean {
  const code = (error as NodeJS.ErrnoException)?.code
  return code === "EBUSY" || code === "EPERM"
}

/**
 * One retry policy for every rename: EBUSY/EPERM on Windows, no retry for EIO/ENOENT.
 *
 * Windows durability note: libuv implements uv_fs_rename with
 * MoveFileExW(old, new, MOVEFILE_REPLACE_EXISTING) and no MOVEFILE_WRITE_THROUGH
 * (https://github.com/libuv/libuv/blob/v1.x/src/win/fs.c, fs__rename). The rename is
 * atomic but is not a flush barrier. Callers fsync file contents first; directory
 * fsync is unavailable on Windows, so fsyncDirectorySync is a no-op there.
 */
export function renameWithRetrySync(source: string, destination: string, revalidate?: () => void): void {
  const attempts = process.platform === "win32" ? 5 : 1
  for (let attempt = 0; ; attempt++) {
    try { renameSync(source, destination); return } catch (error) {
      if (attempt + 1 >= attempts || !retryable(error)) throw error
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10 * (attempt + 1))
      // The state the caller checked may have changed while the handle was busy.
      revalidate?.()
    }
  }
}

export async function renameWithRetryAsync(source: string, destination: string): Promise<void> {
  const attempts = process.platform === "win32" ? 5 : 1
  for (let attempt = 0; ; attempt++) {
    try { await rename(source, destination); return } catch (error) {
      if (attempt + 1 >= attempts || !retryable(error)) throw error
      await new Promise(resolve => setTimeout(resolve, 10 * (attempt + 1)))
    }
  }
}

/** One directory-fsync policy: no directory handles on Windows, errors propagate on POSIX. */
export function fsyncDirectorySync(path: string): void {
  if (process.platform === "win32") return
  const fd = openSync(path, "r")
  try { fsyncSync(fd) } finally { closeSync(fd) }
}

export async function fsyncDirectory(path: string): Promise<void> {
  if (process.platform === "win32") return
  const handle = await open(path, "r")
  try { await handle.sync() } finally { await handle.close() }
}