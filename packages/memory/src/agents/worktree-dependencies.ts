import { createReadStream } from "node:fs"
import { createHash, randomUUID } from "node:crypto"
import { execFile } from "node:child_process"
import { chmod, lstat, mkdir, opendir, readFile, readlink, realpath, rename, rm } from "node:fs/promises"
import { dirname, isAbsolute, join, resolve, sep } from "node:path"
import { promisify } from "node:util"

const execute = promisify(execFile)

async function inspect(root: string, dir: string, mode: "source" | "seal" | "private") {
  for await (const entry of await opendir(dir)) {
    const path = join(dir, entry.name)
    if (/^\.env(?:\.|$)/.test(entry.name)) throw new Error("private_dependency_file")
    if (entry.isSymbolicLink()) {
      const target = await readlink(path)
      if (isAbsolute(target) || !resolve(dirname(path), target).startsWith(root + sep)) throw new Error("external_dependency")
      continue
    }
    if (entry.isDirectory()) await inspect(root, path, mode)
    else if (!entry.isFile()) throw new Error("unknown_dependency")
    if (mode !== "source") {
      const info = await lstat(path)
      if (info.isSymbolicLink()) throw new Error("changed_dependency")
      await chmod(path, mode === "seal" ? info.mode & 0o555 : (info.mode & 0o555) | 0o200)
    }
  }
}

/** Only APFS clones. A worktree can never write through to another installation or the template. */
export async function cloneWorktreeDependencies(directory: string, source: string, target: string) {
  if (process.platform !== "darwin") return false
  const modules = join(source, "node_modules")
  if (!(await lstat(modules)).isDirectory()) return false
  const { stdout } = await execute("/bin/df", ["-P", target], { timeout: 3000 })
  const device = stdout.split("\n")[1]?.split(/\s+/)[0]
  if (!device || !/^\/dev\/disk[0-9s]+$/.test(device)) return false
  const { stdout: volume } = await execute("/usr/sbin/diskutil", ["info", "-plist", device], { timeout: 3000 })
  if (!/<key>FilesystemType<\/key>\s*<string>apfs<\/string>/.test(volume)) return false
  const dst = join(target, "node_modules")
  if (await lstat(dst).then(() => true, error => error.code !== "ENOENT")) return false
  for (const path of [join(target, "package-lock.json"), join(source, "package-lock.json"), join(modules, ".package-lock.json")]) {
    if (!(await lstat(path)).isFile()) return false
  }
  const lock = await readFile(join(target, "package-lock.json"))
  if (!lock.equals(await readFile(join(source, "package-lock.json")))) return false
  const installed = JSON.parse(await readFile(join(modules, ".package-lock.json"), "utf8")).packages
  const expected = JSON.parse(lock.toString("utf8")).packages
  for (const [name, pkg] of Object.entries(installed) as [string, { version?: string; integrity?: string }][]) {
    if (!expected[name] || expected[name].version !== pkg.version || expected[name].integrity !== pkg.integrity) return false
  }
  const key = createHash("sha256").update(lock).update(JSON.stringify([source, process.platform, process.arch, process.versions.modules])).digest("hex")
  const templates = join(directory, "fleet-dependencies")
  await mkdir(templates, { recursive: true, mode: 0o700 })
  const root = await realpath(templates)
  const template = join(root, key)
  const clone = (from: string, to: string) => execute("/bin/cp", ["-cR", from, to], { timeout: 120_000 })
  if (!await lstat(template).then(info => info.isDirectory(), error => { if (error.code !== "ENOENT") throw error; return false })) {
    const stage = join(root, randomUUID())
    await inspect(source, modules, "source")
    try {
      await clone(modules, stage)
      await inspect(root, stage, "seal")
      await chmod(stage, 0o500)
      await rename(stage, template)
    } catch (error) {
      await execute("/bin/chmod", ["-R", "u+w", stage]).catch(() => undefined)
      await rm(stage, { recursive: true, force: true }).catch(() => undefined)
      throw error
    }
  }
  const info = await lstat(template)
  if (!info.isDirectory() || info.mode & 0o222) return false
  const temporary = join(dirname(target), ".dependencies-" + randomUUID())
  try {
    await clone(template, temporary)
    await chmod(temporary, 0o700)
    await inspect(dirname(target), temporary, "private")
    if (await lstat(dst).then(() => true, error => error.code !== "ENOENT")) return false
    await rename(temporary, dst)
    return key
  } finally { await rm(temporary, { recursive: true, force: true }).catch(() => undefined) }
}

async function fingerprint(dir: string): Promise<string> {
  const hash = createHash("sha256")
  const names = []
  for await (const entry of await opendir(dir)) names.push(entry.name)
  for (const name of names.sort()) {
    if (/^\.env(?:\.|$)/.test(name)) throw new Error("private_dependency_file")
    const path = join(dir, name)
    const info = await lstat(path)
    hash.update(JSON.stringify([name, info.mode & 0o555]))
    if (info.isSymbolicLink()) hash.update(JSON.stringify(["link", await readlink(path)]))
    else if (info.isDirectory()) hash.update(JSON.stringify(["dir", await fingerprint(path)]))
    else if (info.isFile() && info.nlink === 1) {
      hash.update(JSON.stringify(["file", info.size]))
      for await (const chunk of createReadStream(path)) hash.update(chunk)
    } else throw new Error("unknown_dependency")
  }
  return hash.digest("hex")
}

export async function matchesTemplate(directory: string, path: string, key: unknown) {
  if (typeof key !== "string" || !/^[0-9a-f]{64}$/.test(key)) return false
  const template = join(directory, "fleet-dependencies", key)
  const installed = join(path, "node_modules")
  if (!(await lstat(template)).isDirectory() || !(await lstat(installed)).isDirectory()) return false
  return await fingerprint(installed) === await fingerprint(template)
}
