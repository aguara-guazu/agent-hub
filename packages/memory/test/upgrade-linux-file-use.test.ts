import { spawn, type ChildProcess } from "node:child_process"
import { once } from "node:events"
import { accessSync, chmodSync, constants, copyFileSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { afterEach, beforeEach, describe, expect, it } from "vitest"
import { Vault } from "../src/config.js"
import { PREVIOUS_MEMORY_FILE } from "../src/database-path.js"
import { cleanLegacyBackupTemps, upgradeMemory } from "../src/upgrade.js"

// Linux no deja inspeccionar un proceso cuyo ejecutable no se puede leer. Es
// la misma condición de systemd --user, (sd-pam), ssh-agent o gpg-agent.
const supported = process.platform === "linux" && process.geteuid?.() !== 0

describe.runIf(supported)("uso de la base anterior en Linux", () => {
  let root: string, directory: string, source: string
  const children: ChildProcess[] = []

  async function unreadable(script: string, ...args: string[]) {
    const binary = join(root, "node-ilegible-" + children.length)
    copyFileSync(process.execPath, binary, constants.COPYFILE_FICLONE)
    chmodSync(binary, 0o111)
    const child = spawn(binary, ["-e", script, ...args], { stdio: ["ignore", "pipe", "inherit"] })
    children.push(child)
    await once(child.stdout!, "data")
    expect(() => accessSync(`/proc/${child.pid}/fd`, constants.R_OK)).toThrow(/EACCES/)
  }

  beforeEach(() => {
    root = mkdtempSync(join(tmpdir(), "agenthub-upgrade-proc-"))
    directory = join(root, "memory")
    source = join(directory, PREVIOUS_MEMORY_FILE)
    new Vault(directory).save("prueba", {})
    const db = new DatabaseSync(source)
    db.exec("PRAGMA journal_mode=WAL; CREATE TABLE ajena(id); INSERT INTO ajena VALUES(1)")
    db.close()
  })

  afterEach(async () => {
    for (const child of children.splice(0)) {
      if (child.exitCode !== null || child.signalCode !== null) continue
      child.kill("SIGKILL")
      await once(child, "exit")
    }
    rmSync(root, { recursive: true, force: true })
  })

  const hold = `const { DatabaseSync } = require("node:sqlite")
    const db = new DatabaseSync(process.argv[1])
    db.prepare("SELECT count(*) FROM ajena").get()
    console.log("listo"); setInterval(() => {}, 1000)`

  it("un proceso ilegible que no usa la base no impide actualizar", async () => {
    await unreadable(`console.log("listo"); setInterval(() => {}, 1000)`)
    // La base de prueba no tiene el esquema de 0.15: llegar a ese control
    // demuestra que la comprobación de uso terminó sin bloquear.
    await expect(upgradeMemory(directory, new Vault(directory))).rejects.toMatchObject({ detail: "upgrade_unknown_schema" })
  })

  it("un proceso ilegible con la base abierta impide actualizar", async () => {
    await unreadable(hold, source)
    await expect(upgradeMemory(directory, new Vault(directory))).rejects.toMatchObject({ detail: "upgrade_legacy_busy" })
  })

  it("un proceso legible con la base abierta impide actualizar", async () => {
    const child = spawn(process.execPath, ["-e", hold, source], { stdio: ["ignore", "pipe", "inherit"] })
    children.push(child)
    await once(child.stdout!, "data")
    await expect(upgradeMemory(directory, new Vault(directory))).rejects.toMatchObject({ detail: "upgrade_legacy_busy" })
  })

  it("conserva un temporal de respaldo que un proceso ilegible podría estar usando", async () => {
    const hub = join(root, "hub.db")
    new DatabaseSync(hub).close()
    const name = "11111111-1111-4111-8111-111111111111.json.tmp"
    const backups = join(directory, "backups")
    mkdirSync(backups)
    writeFileSync(join(backups, name), "parcial")
    await unreadable(`require("node:fs").openSync(process.argv[1], "r"); console.log("listo"); setInterval(() => {}, 1000)`, join(backups, name))
    const removed = await cleanLegacyBackupTemps(directory, hub, { ownsInstance: () => true, corePortFree: async () => true }).catch(() => 0n)
    expect(removed).toBe(0n)
    expect(readdirSync(backups)).toEqual([name])
  })
})
