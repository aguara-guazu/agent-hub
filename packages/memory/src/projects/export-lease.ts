import { randomUUID } from "node:crypto"
import { basename, dirname, join } from "node:path"
import { lstat, readFile, readdir, unlink, writeFile } from "node:fs/promises"
import { acquireFileLock } from "../file-lock.js"
import { fsyncDirectory } from "../durable-fs.js"

export async function withExportLease<T>(directory: string, action: () => Promise<T>): Promise<T> {
  const release = await acquireFileLock(join(directory, ".portable-export.lock"), { timeoutMs: 30_000 })
  try { return await action() } finally { await release() }
}

export async function markExport(path: string, dev: bigint, ino: bigint) {
  const info = await lstat(path, { bigint: true })
  if (!info.isFile() || info.nlink !== 1n || info.dev !== dev || info.ino !== ino || !ino) throw new Error("export_identity_changed")
  const owner = { version: 1, name: basename(path), pid: process.pid, generation: randomUUID(),
    birth: String(info.birthtimeNs), dev: String(dev), ino: String(ino) }
  await writeFile(path + ".owner", JSON.stringify(owner), { mode: 0o600, flag: "wx", flush: true })
  await fsyncDirectory(dirname(path))
  return owner.generation
}

// The caller holds the export lease. An in-process failure supplies its own generation after closing the fd.
export async function discardExport(file: string, finished?: string) {
  const marker = file + ".owner"
  const info = await lstat(marker, { bigint: true })
  if (!info.isFile() || info.nlink !== 1n || info.size > 1024n) return
  const owner = JSON.parse(await readFile(marker, "utf8"))
  if (owner.version !== 1 || owner.name !== basename(file) || !Number.isSafeInteger(owner.pid) || owner.pid <= 0 ||
    typeof owner.generation !== "string" || !/^[0-9a-f-]{36}$/.test(owner.generation)) return
  if (finished !== undefined) {
    if (owner.generation !== finished || owner.pid !== process.pid) return
  } else {
    try { process.kill(owner.pid, 0); return } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ESRCH") return
    }
  }
  const unchanged = async () => {
    const current = await lstat(marker, { bigint: true })
    return current.isFile() && current.nlink === 1n && current.dev === info.dev && current.ino === info.ino
      && current.ctimeNs === info.ctimeNs
  }
  if (!await unchanged()) return
  const data = await lstat(file, { bigint: true })
  if (!data.isFile() || data.nlink !== 1n || !data.ino || !data.dev || !data.birthtimeNs ||
    String(data.birthtimeNs) !== owner.birth || String(data.dev) !== owner.dev || String(data.ino) !== owner.ino) return
  await unlink(file)
  if (await unchanged()) await unlink(marker)
  await fsyncDirectory(dirname(file))
}

export async function cleanOrphanExports(directory: string) {
  const root = join(directory, "backups")
  await withExportLease(directory, async () => {
    if (!(await lstat(root)).isDirectory()) return
    for (const name of await readdir(root)) {
      if (!/^[0-9a-f-]{36}\.json\.tmp\.owner$/.test(name)) continue
      try { await discardExport(join(root, name.slice(0, -6))) } catch { /* Keep unproven files. */ }
    }
  })
}
