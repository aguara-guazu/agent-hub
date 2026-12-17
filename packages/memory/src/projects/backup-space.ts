import { lstat, opendir, statfs } from "node:fs/promises"
import { join } from "node:path"
import { MemoryError } from "../contracts.js"

const MiB = 1024n ** 2n

async function size(path: string, visited?: () => void): Promise<bigint> {
  const info = await lstat(path, { bigint: true }).catch((error: NodeJS.ErrnoException) => {
    if (error.code !== "ENOENT") throw error
    return null
  })
  if (!info) return 0n
  visited?.()
  if (info.isFile()) return info.size
  if (!info.isDirectory()) throw new MemoryError(409, "No se pudo comprobar el tamaño de los archivos del respaldo")
  let bytes = 0n
  for await (const entry of await opendir(path)) bytes += await size(join(path, entry.name), visited)
  return bytes
}

export async function requireBackupSpace(directory: string, databases: string[], roots: string[], portable = false, reserve = 0n,
  visited?: () => void) {
  let estimate = reserve
  // The database image, compressed payload and final archive may coexist.
  for (const file of databases) {
    if (file === ":memory:") continue
    // Portable JSON expands compact binary vectors to decimal strings.
    estimate += (portable ? 10n : 4n) * (await size(file, visited) + await size(file + "-wal", visited))
  }
  for (const root of roots) estimate += (portable ? 2n : 3n) * await size(root, visited)
  const needed = estimate + estimate / 10n + 128n * MiB
  const disk = await statfs(directory, { bigint: true })
  const available = disk.bavail * disk.bsize
  if (available < needed) {
    const missing = (needed - available + MiB - 1n) / MiB
    throw new MemoryError(507, `No hay espacio suficiente para el respaldo. Liberá al menos ${missing} MiB y volvé a intentarlo.`,
      false, "snapshot_insufficient_space")
  }
}

export function backupError(error: unknown) {
  if ((error as NodeJS.ErrnoException | null)?.code === "ENOSPC" ||
      (error instanceof Error && /\bENOSPC\b|database or disk is full/i.test(error.message))) {
    return new MemoryError(507, "Se agotó el espacio para el respaldo. Liberá espacio y volvé a intentarlo.",
      false, "snapshot_insufficient_space")
  }
  return error
}
