import { randomUUID } from "node:crypto"
import { join } from "node:path"
import { lstat, mkdir, readFile, readdir, rename, writeFile } from "node:fs/promises"
import { acquireFileLock } from "../file-lock.js"
import { fsyncDirectory } from "../durable-fs.js"

export async function withExportLease<T>(directory: string, action: () => Promise<T>): Promise<T> {
  const release = await acquireFileLock(join(directory, ".portable-export.lock"), { timeoutMs: 30_000 })
  try { return await action() } finally { await release() }
}

export async function markExport(path: string, dev: bigint, ino: bigint) {
  const owner = { pid: process.pid, generation: randomUUID(), dev: String(dev), ino: String(ino) }
  await writeFile(path + ".owner", JSON.stringify(owner), { mode: 0o600, flag: "wx", flush: true })
}

/** The lease excludes active exports. Unknown owners and pre-lease temporaries stay in place. */
export async function quarantineExports(directory: string) {
  const root = join(directory, "backups")
  await withExportLease(directory, async () => {
    if (!(await lstat(root)).isDirectory()) return
    for (const name of await readdir(root)) {
      if (!/^[0-9a-f-]{36}\.json\.tmp\.owner$/.test(name)) continue
      const marker = join(root, name), file = marker.slice(0, -6)
      try {
        const info = await lstat(marker)
        if (!info.isFile() || info.nlink !== 1 || info.size > 1024) continue
        const owner = JSON.parse(await readFile(marker, "utf8"))
        if (!Number.isSafeInteger(owner.pid) || owner.pid <= 0 || !/^[0-9a-f-]{36}$/.test(owner.generation)) continue
        try { process.kill(owner.pid, 0); continue } catch (error) {
          if ((error as NodeJS.ErrnoException).code !== "ESRCH") continue
        }
        const path = join(root, ".quarantine-export-" + owner.generation)
        const owned = async () => {
          const f = await lstat(file, { bigint: true })
          return f.isFile() && f.nlink === 1n && f.dev && f.ino && String(f.dev) === owner.dev && String(f.ino) === owner.ino
        }
        if (!await owned()) continue
        await mkdir(path, { mode: 0o700 })
        if (!await owned()) continue
        await rename(file, join(path, name.slice(0, -6)))
        await rename(marker, join(path, name))
        await fsyncDirectory(path)
        await fsyncDirectory(root)
      } catch { /* Keep any entry whose origin cannot be proved. */ }
    }
  })
}
