import { promisify } from "node:util"
import { execFile, spawnSync } from "node:child_process"
import { createHash, randomUUID } from "node:crypto"
import { closeSync, constants, createReadStream, createWriteStream, linkSync, lstatSync, mkdirSync, openSync, readFileSync, readSync, readdirSync, readlinkSync, realpathSync, rmSync, unlinkSync, writeFileSync } from "node:fs"
import { copyFile } from "node:fs/promises"
import { pipeline } from "node:stream/promises"
import { join, resolve } from "node:path"
import type { Vault } from "./config.js"
import { SqliteEngine } from "./database-engine.js"
import { MEMORY_FILE, PREVIOUS_MEMORY_FILE } from "./database-path.js"
import { fsyncDirectorySync, renameWithRetrySync } from "./durable-fs.js"
import { acquireFileLock, acquireFileLocks, probeLockState } from "./file-lock.js"
import { migrationBlockers } from "./legacy-postgres.js"
import { MemoryMigrationError, runMigrationChild } from "./migration-runner.js"
import { readMigrationVersions, validateMigrationVersions } from "./migration-state.js"
import { restoreStateBlock } from "./restore-state.js"
import { requireBackupSpace } from "./projects/backup-space.js"
import { SnapshotStore, discardProvisionalBackup, type ProvisionalBackup, withReplacementBackup, withUpgradeBackups } from "./snapshot.js"
import { logicalDigest } from "./upgrade-origin.js"
import { hubLog } from "./report.js"

const auxiliaries = ["-wal", "-shm", "-journal"]
const counted = ["entities", "sources", "versions", "fragments", "embeddings", "entity_embeddings",
  "links", "fragment_projects", "changes", "jobs", "shared_events", "interhub_events"]
const fail = (reason: string): never => { throw new MemoryMigrationError(reason) }

function stat(file: string) {
  try { return lstatSync(file, { bigint: true }) } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
  }
}
function stamp(file: string) {
  const info = stat(file)
  if (!info) return null
  if (!info.isFile()) return fail("upgrade_not_regular")
  return [info.dev, info.ino, info.size, info.mtimeNs].join("/")
}
function origin(file: string) {
  for (const suffix of ["", ...auxiliaries]) {
    const info = stat(file + suffix)
    if (info && (!info.isFile() || info.nlink !== 1n)) fail("upgrade_ambiguous_source")
  }
  if (stat(file + "-journal")) fail("upgrade_pending_journal")
  return JSON.stringify([stamp(file), stamp(file + "-wal")])
}

// A connection that has read a WAL database keeps shared locks on the file and
// its -shm until it closes. /proc/locks lists them even for processes whose
// descriptors are private. Other files, or an idle rollback-journal database,
// hold no lock and prove nothing. Only the inode is compared: on btrfs the
// device differs from stat, and a coincidence only delays the cut.
// Call only after ruling out this process: closing the file drops its own locks.
function walLockUse(path: string): "busy" | "free" | "unknown" {
  const header = Buffer.alloc(20)
  const fd = openSync(path, "r")
  try { readSync(fd, header, 0, header.length, 0) } finally { closeSync(fd) }
  if (header.toString("latin1", 0, 16) !== "SQLite format 3\0" || header[18] !== 2 || header[19] !== 2) return "unknown"
  const inodes = new Set(["", ...auxiliaries].flatMap(suffix => stat(path + suffix)?.ino.toString() ?? []))
  for (const line of readFileSync("/proc/locks", "utf8").split("\n")) {
    const inode = /\s[0-9a-f]+:[0-9a-f]+:(\d+)\s/.exec(line)?.[1]
    if (inode && inodes.has(inode)) return "busy"
  }
  return "free"
}

// The profile is local to this user. Ignore only processes and descriptors
// which vanished during enumeration. A permission error is not proof of idleness:
// systemd --user, (sd-pam) or ssh-agent are never readable, so ask the kernel locks.
function linuxFileUse(file: string): "busy" | "free" | "unknown" {
  try {
    const uid = process.geteuid?.()
    const path = realpathSync(file)
    const paths = new Set([path, ...auxiliaries.map(suffix => path + suffix)])
    const pids = readdirSync("/proc").filter(name => /^\d+$/.test(name))
    if (uid === undefined || !pids.includes(String(process.pid))) return "unknown"
    let hidden = false
    for (const pid of pids) {
      const root = join("/proc", pid)
      const skip = (error: unknown) => {
        const code = (error as NodeJS.ErrnoException).code
        if (code === "EACCES" && pid !== String(process.pid)) hidden = true
        else if (code !== "ENOENT") throw error
      }
      try {
        if (lstatSync(root).uid !== uid) continue
        const fds = join(root, "fd")
        for (const fd of readdirSync(fds)) {
          try {
            if (paths.has(readlinkSync(join(fds, fd)))) return "busy"
          } catch (error) { skip(error) }
        }
      } catch (error) {
        if (pid === String(process.pid)) throw error
        skip(error)
      }
    }
    return hidden ? walLockUse(path) : "free"
  } catch { return "unknown" }
}

// The old SQLite runtime predates admission locks. A busy or inconclusive OS probe blocks the cut.
function requireOffline(directory: string, file: string) {
  if (migrationBlockers(directory).length) fail("upgrade_legacy_busy")
  if (process.platform === "win32") {
    const probe = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command",
      "$ErrorActionPreference='Stop'; try { $f=[IO.File]::Open($env:AH_UPGRADE_FILE,'Open','Read','None'); $f.Dispose() } " +
      "catch { $e=$_.Exception.GetBaseException(); if (($e.HResult -band 65535) -in 32,33) { exit 32 }; throw }"],
    { env: { ...process.env, AH_UPGRADE_FILE: file }, windowsHide: true, timeout: 5000 })
    if (!probe.error && probe.status === 32) fail("upgrade_legacy_busy")
    if (probe.error || probe.status !== 0) fail("upgrade_runtime_unconfirmed")
  } else if (process.platform === "linux") {
    const usage = linuxFileUse(file)
    if (usage === "busy") fail("upgrade_legacy_busy")
    if (usage === "unknown") {
      // lsof also relies on procfs. An empty result cannot clear an incomplete scan.
      const probe = spawnSync("lsof", ["-nP", "-Fp", "--", file, ...auxiliaries.map(suffix => file + suffix).filter(path => stat(path))],
        { timeout: 5000, encoding: "utf8" })
      if (/^p\d+$/m.test(probe.stdout ?? "")) fail("upgrade_legacy_busy")
      fail("upgrade_proc_unavailable")
    }
  } else {
    const probe = spawnSync(process.platform === "darwin" ? "/usr/sbin/lsof" : "lsof", ["-nP", "-Fp", "--", file],
      { timeout: 5000, encoding: "utf8" })
    if (/^p\d+$/m.test(probe.stdout ?? "")) fail("upgrade_legacy_busy")
    if (probe.error || probe.status !== 1 || probe.stdout || probe.stderr) fail("upgrade_runtime_unconfirmed")
  }
}

function inspect(file: string, compact: boolean, report?: Progress) {
  const engine = new SqliteEngine(file, compact ? "writer" : "maintenance")
  try {
    if (compact) {
      engine.exec("PRAGMA temp_store=FILE; PRAGMA mmap_size=0; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA page_size=4096; VACUUM")
      report?.("Verificando la base compactada", 93, file)
      if (engine.query("PRAGMA page_size")[0]?.page_size !== 4096) fail("upgrade_page_size")
      if (engine.query("PRAGMA quick_check(1)")[0]?.quick_check !== "ok" ||
        engine.query("SELECT 1 FROM pragma_foreign_key_check LIMIT 1").length) fail("upgrade_integrity")
    }
    const counts = new Map<string, number>()
    for (const table of counted) {
      if (engine.query("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=$1", [table]).length) {
        counts.set(table, Number(engine.query(`SELECT count(*) AS n FROM ${table}`)[0]!.n))
      }
    }
    return counts
  } finally { engine.close() }
}

const components = ["", "-wal", "-shm"]
type Archive = { name: string; stamps: (string | null)[] }
type DeferredBackup = ProvisionalBackup & { parent: string }
type Receipt = {
  attempt: string; source: string; sealed: string; backup: string; backupSource?: string
  published?: true; published_at?: string; source_sha256?: string
  failed_sha256?: string; failed_source?: string
  retired?: true; notice_shown_at?: string
  cleanup?: Record<string, string>; cleanup_done?: true
  abandoned?: Archive[]; replacing?: true; provisional?: ProvisionalBackup
  deferred_backups?: DeferredBackup[]
}
function checkReceipt(receipt: string, expected: Receipt | undefined) {
  const current = readReceipt(receipt)
  if (!expected && current) fail("upgrade_receipt_exists")
  if (JSON.stringify(current) !== JSON.stringify(expected)) fail("upgrade_receipt_changed")
}

function persistReceipt(directory: string, receipt: string, data: Receipt, expected: Receipt | undefined) {
  const temp = join(directory, ".upgrade-receipt-" + randomUUID())
  writeFileSync(temp, JSON.stringify(data), { flag: "wx", mode: 0o600, flush: true })
  const revalidate = () => checkReceipt(receipt, expected)
  revalidate()
  renameWithRetrySync(temp, receipt, revalidate)
  fsyncDirectorySync(directory)
}
function readReceipt(file: string): Receipt | undefined {
  const info = stat(file)
  if (!info) return
  if (!info.isFile() || info.nlink !== 1n || info.size > 1024n ** 2n) return fail("upgrade_receipt_invalid")
  const data = JSON.parse(readFileSync(file, "utf8"))
  if (![data.attempt, data.backup].every(value => typeof value === "string" && /^[0-9a-f-]{36}$/.test(value))
    || typeof data.source !== "string" || typeof data.sealed !== "string") return fail("upgrade_receipt_invalid")
  if (data.deferred_backups !== undefined && (!Array.isArray(data.deferred_backups) || data.deferred_backups.some((entry: DeferredBackup) =>
    ![entry?.parent, entry?.id, entry?.generation].every(id => typeof id === "string" && /^[0-9a-f-]{36}$/.test(id)) ||
    typeof entry.identity !== "string"))) return fail("upgrade_receipt_invalid")
  if (data.abandoned !== undefined && (!Array.isArray(data.abandoned) || data.abandoned.some((entry: Archive) =>
    !/^memory-abandoned-[0-9TZ.-]+-[a-f0-9-]{36}\.sqlite$/.test(entry?.name) ||
    !Array.isArray(entry.stamps) || entry.stamps.length !== components.length || !entry.stamps[0]))) return fail("upgrade_receipt_invalid")
  return data
}

// Under .upgrade.lock. Unmarked copies from older builds and sealed work
// referenced by an unfinished publication are never disposable by name.
function stageIdentity(work: string) {
  const info = stat(work)
  if (info?.isDirectory() && info.dev && info.ino && info.birthtimeNs) {
    return [info.dev, info.ino, info.birthtimeNs].join("/")
  }
}

// 0.15 wrote a randomUUID().json.tmp and renamed it to .json only after
// fsync. The desktop runs this before spawning a core, never from a worker.
const legacyTemporary = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}\.json\.tmp$/
export async function cleanLegacyBackupTemps(directory: string, hub: string, desktop: {
  ownsInstance: () => boolean
  corePortFree: () => Promise<boolean>
}): Promise<bigint> {
  const source = join(directory, PREVIOUS_MEMORY_FILE), target = join(directory, MEMORY_FILE)
  const backups = join(directory, "backups")
  if (!desktop.ownsInstance() || !stat(directory)?.isDirectory() || !stat(source)?.isFile()) return 0n
  const parent = stageIdentity(backups)
  if (!parent) return 0n
  const names = readdirSync(backups).filter(name => legacyTemporary.test(name))
  if (!names.length) return 0n
  const files = [source, target, hub]
  const release = await acquireFileLocks(files, { timeoutMs: 250 })
  let removed = 0n
  try {
    if (!desktop.ownsInstance() || !await desktop.corePortFree()) return 0n
    for (const path of files) {
      const info = stat(path)
      if (!info && path === target) continue
      if (!info?.isFile() || info.nlink !== 1n) return 0n
      requireOffline(directory, path)
    }
    for (const name of names) {
      if (stageIdentity(backups) !== parent || !desktop.ownsInstance()) break
      const path = join(backups, name)
      try {
        const info = stat(path)
        if (!info?.isFile() || info.nlink !== 1n || !info.dev || !info.ino) continue
        requireOffline(directory, path)
        const current = stat(path)
        if (!current?.isFile() || current.nlink !== 1n || info.dev !== current.dev || info.ino !== current.ino ||
            info.ctimeNs !== current.ctimeNs || info.size !== current.size || stageIdentity(backups) !== parent ||
            !desktop.ownsInstance()) continue
        unlinkSync(path)
        removed += info.size
      } catch { /* Keep open, replaced and unprovable entries. */ }
    }
    if (removed) fsyncDirectorySync(backups)
    return removed
  } finally { await release() }
}

function sweepStages(directory: string, finished?: string) {
  const receipt = readReceipt(join(directory, ".upgrade-v1.json"))
  for (const name of readdirSync(directory)) {
    const id = /^\.upgrade-([a-f0-9-]{36})$/.exec(name)?.[1]
    if (!id || (receipt?.attempt === id && !receipt.published)) continue
    const work = join(directory, name)
    try {
      const identity = stageIdentity(work)
      if (!identity) continue
      const marker = join(work, ".owner.json")
      const info = stat(marker)
      if (!info?.isFile() || info.nlink !== 1n || info.size > 1024n) continue
      const owner = JSON.parse(readFileSync(marker, "utf8"))
      if (owner.attempt !== id || owner.identity !== identity || !Number.isSafeInteger(owner.pid) || owner.pid < 1) continue
      if (!(id === finished && owner.pid === process.pid)) {
        try { process.kill(owner.pid, 0); continue } catch (error) {
          if ((error as NodeJS.ErrnoException).code !== "ESRCH") continue
        }
      }
      const lock = join(work, ".agenthub.lock")
      if (stat(lock + ".sqlite") && probeLockState(lock, { create: false }) !== "free") continue
      if (stageIdentity(work) === identity) rmSync(work, { recursive: true })
    } catch { /* Preserve ambiguous ownership, busy children and unreadable paths. */ }
  }
}

type Progress = (phase: string, percent: number, work?: string) => void

// Call only after real work. A blocked read or write must not extend the session deadline.
function meter(report: Progress) {
  let last = -Infinity
  return (phase: string, percent: number, bytes?: number, work?: string) => {
    if (performance.now() - last < 1000) return
    last = performance.now()
    report(bytes === undefined ? phase : phase + " · " + Math.floor(bytes / 2 ** 20) + " MiB", percent, work)
  }
}

async function copyForUpgrade(source: string, destination: string, progress: (bytes: number) => void) {
  if (process.platform === "darwin") {
    await promisify(execFile)("/bin/cp", ["-cn", source, destination])
    return
  }
  if (process.platform === "linux") {
    try {
      await copyFile(source, destination, constants.COPYFILE_EXCL | constants.COPYFILE_FICLONE_FORCE)
      return
    } catch (error) {
      if (!["ENOTSUP", "EOPNOTSUPP", "EXDEV", "ENOSYS", "EINVAL", "ENOTTY"].includes((error as NodeJS.ErrnoException).code ?? "")) throw error
    }
  }
  const output = createWriteStream(destination, { flags: "wx", mode: 0o600 })
  output.on("drain", () => progress(output.bytesWritten))
  await pipeline(createReadStream(source, { highWaterMark: 1024 ** 2 }), output)
  progress(output.bytesWritten)
}

// Hash the private image before SQLite opens it and can checkpoint its WAL.
async function backupFingerprint(stage: string, report: Progress, checkingSource = false) {
  const hash = createHash("sha256")
  const tick = meter(report)
  let bytes = 0
  for (const suffix of ["", "-wal"]) {
    const size = stat(stage + suffix)?.size ?? 0n
    hash.update(String(size) + ":")
    if (!size) continue
    for await (const chunk of createReadStream(stage + suffix, { highWaterMark: 1024 ** 2 })) {
      hash.update(chunk)
      bytes += (chunk as Buffer).length
      tick(checkingSource ? "Comprobando los datos previos" : "Comprobando la copia", checkingSource ? 1 : 5, bytes)
    }
  }
  return hash.digest("hex")
}

async function prepare(directory: string, source: string, vault: Vault, fingerprint: string, report: Progress, attempt: string, pending?: Receipt, previous?: Receipt): Promise<Receipt> {
  const work = join(directory, ".upgrade-" + attempt)
  const stage = join(work, MEMORY_FILE)
  const size = stat(source)!.size + (stat(source + "-wal")?.size ?? 0n)
  const tick = meter(report)
  let verifying = false, looking = true
  const backups = new SnapshotStore(directory, vault, {
    cutTimeoutMs: 5 * 60_000,
    onSpaceEntry: () => tick(looking ? "Comprobando los archivos del respaldo" : "Calculando el espacio para el respaldo", looking ? 1 : 8),
    onSourceCheck: bytes => tick("Comprobando los datos del respaldo", looking ? 1 : 9, bytes),
    onTransfer: (operation, bytes) => {
      if (looking) tick("Verificando el respaldo anterior", 1, bytes)
      else if (operation === "write") tick("Escribiendo el respaldo", 46, bytes)
      else tick("Verificando el respaldo", verifying ? 48 : 47, bytes, operation === "extract" ? stage : undefined)
    },
    onVerifyArchive: () => report("Verificando el contenido del respaldo", 47, stage),
    onInspectCopy: path => report("Verificando la integridad de la copia", looking ? 1 : 10, path),
    // Sin ruta observada, el servidor solo renueva el plazo si se copiaron bytes.
    onBackupCopy: bytes => report("Copiando los datos para el respaldo · " + Math.floor(bytes / 2 ** 20) + " MiB", 9),
    onArchiveProgress: bytes => tick("Guardando el respaldo", 10 + Math.min(35, Math.floor(30 * bytes / Number(size))), bytes, stage),
    hubDatabase: process.env.AGENTHUB_DATABASE_PATH,
    desktopRecordings: process.env.AGENTHUB_RECORDINGS_DIR })
  const { hubDb, decisionsDb, originals, recordings, desktopRecordings } = backups.targets
  mkdirSync(work, { mode: 0o700 })
  writeFileSync(join(work, ".owner.json"), JSON.stringify({ attempt, pid: process.pid, identity: stageIdentity(work) }),
    { flag: "wx", mode: 0o600, flush: true })
  fsyncDirectorySync(work)
  report("Buscando un respaldo de estos datos", 1)
  const parent = previous?.attempt
  // Una captura que no pudimos retirar tampoco es candidata para reutilizar.
  let manifest = previous && pendingBackups(previous).length ? undefined
    : await backups.reusableUpgrade(work, () => backupFingerprint(source, report, true), pending?.backup, parent)
  looking = false
  if (origin(source) !== fingerprint) fail("upgrade_source_changed")
  // Si la memoria no cambió, la copia sellada ya pasó la migración y VACUUM.
  // El resto de los datos debe coincidir con el respaldo que vaya a publicarse.
  if (pending?.source_sha256 && pending.backupSource && manifest?.upgrade?.source === pending.backupSource) {
    return { ...pending, backup: manifest.id }
  }
  report("Calculando el espacio necesario", 1)
  if (manifest) {
    // Las verificaciones ya liberaron sus temporales. Solo quedan la copia y VACUUM.
    await requireBackupSpace(directory, [], [], false, size * 2n + 1024n ** 3n)
  } else {
    await requireBackupSpace(directory, [source, hubDb, decisionsDb],
      [originals, recordings, ...(desktopRecordings ? [desktopRecordings] : [])], false, size + 1024n ** 3n,
      () => tick("Calculando el espacio necesario", 1))
  }
  for (const suffix of ["", "-wal"]) {
    if (suffix && !stat(source + suffix)?.size) continue
    const phase = suffix ? "Copiando los últimos cambios" : "Copiando la base de datos"
    report(phase, suffix ? 4 : 2, stage)
    await copyForUpgrade(source + suffix, stage + suffix, bytes => tick(phase, suffix ? 4 : 2, bytes))
  }
  if (origin(source) !== fingerprint) fail("upgrade_source_changed")
  report("Comprobando la copia", 5, stage)
  const backupSource = await backupFingerprint(stage, report)
  const source_sha256 = logicalDigest(stage, bytes => tick("Comprobando la copia", 5, bytes))
  report("Comprobando la estructura de la base", 6, stage)
  const versions = readMigrationVersions(stage)
  if (!versions.length) fail("upgrade_unknown_schema")
  validateMigrationVersions(versions)
  const before = inspect(stage, false)
  if (!before.has("entities") || !before.has("fragments")) fail("upgrade_unknown_schema")
  // F1 takes its SQLite writer barrier on the private copy. Never checkpoint the rollback image.
  backups.targets.memoryDb = stage
  if (manifest && manifest.upgrade?.source !== backupSource) fail("upgrade_source_changed")
  if (!manifest) {
    report("Guardando el respaldo", 8, stage)
    backups.options.upgrade = { source: backupSource, attempt, ...(parent ? { parent } : {}) }
    const capture = await backups.create({ reason: "upgrade-v1" })
    verifying = true
    report("Verificando el respaldo", 48, stage)
    manifest = await backups.verify(capture.path)
    if (manifest.id !== capture.id || manifest.upgrade?.source !== backupSource) fail("upgrade_backup_changed")
  }
  for (const [name, count] of before) if (manifest.counts[name] !== count) fail("upgrade_snapshot_count")
  if (pending?.backupSource === backupSource) return { ...pending, backup: manifest.id, source_sha256 }
  report("Actualizando la memoria", 55, stage)
  await runMigrationChild(stage, 30 * 60_000)
  if (validateMigrationVersions(readMigrationVersions(stage)) !== "current") fail("upgrade_incomplete")
  report("Compactando la base", 85, stage)
  const after = inspect(stage, true, report)
  for (const [name, count] of before) if (after.get(name) !== count) fail("upgrade_count")
  const sealed = stamp(stage)
  if (!sealed) return fail("upgrade_missing_stage")
  fsyncDirectorySync(work)
  return { attempt, source: fingerprint, sealed, backup: manifest.id, backupSource, source_sha256 }
}

function logUpgrade(directory: string, event: string) {
  try { hubLog(directory).event("upgrade", event) } catch { /* El diagnóstico no bloquea el arranque. */ }
}

function published(item: Receipt): Receipt {
  const { replacing: _replacing, ...rest } = item
  return { ...rest, published: true, published_at: new Date().toISOString() }
}

// Con una base publicada, un origen ilegible o en uso nunca impide abrir 1.x.
// Solo un cambio de contenido comprobado inicia una segunda migración.
function changedAfterPublication(directory: string, saved: Receipt, report: Progress): { hash: string; identity: string } | undefined {
  if (saved.retired) return
  const source = join(directory, PREVIOUS_MEMORY_FILE)
  const receipt = join(directory, ".upgrade-v1.json")
  try {
    const published_at = saved.published_at ?? new Date().toISOString()
    if (!stat(source)) {
      persistReceipt(directory, receipt, { ...saved, published_at, retired: true }, saved)
      logUpgrade(directory, "previous_missing")
      return
    }
    const identity = origin(source)
    if (saved.failed_source === identity || (saved.source_sha256 && saved.source === identity && saved.published_at && !saved.failed_sha256)) return
    const tick = meter(report)
    const phase = "Comprobando los datos de la versión anterior"
    report(phase, 1)
    const hash = saved.source_sha256 && saved.source === identity ? saved.source_sha256
      : logicalDigest(source, bytes => tick(phase, 1, bytes))
    if (origin(source) !== identity) return
    if (saved.source_sha256 && hash !== saved.source_sha256) {
      if (saved.failed_sha256 === hash) {
        persistReceipt(directory, receipt, { ...saved, failed_source: identity }, saved)
        return
      }
      return { hash, identity }
    }
    const { failed_source: _source, failed_sha256: _hash, ...clean } = saved
    persistReceipt(directory, receipt, { ...clean, source: identity, source_sha256: hash, published_at }, saved)
    logUpgrade(directory, saved.source_sha256 ? "previous_identity_updated" : "previous_source_sealed")
  } catch (error) {
    logUpgrade(directory, error instanceof Error && error.message === "upgrade_wal_invalid" ? "previous_wal_damaged" : "previous_check_deferred")
  }
}

function needsOriginCheck(directory: string, saved: Receipt) {
  if (saved.retired) return false
  if (!saved.published_at || !saved.source_sha256) return true
  try {
    const identity = origin(join(directory, PREVIOUS_MEMORY_FILE))
    return identity !== (saved.failed_sha256 ? saved.failed_source : saved.source)
  } catch { return true }
}

// El proceso que aún no escucha HTTP solo comprueba identidades y locks.
// El worker del servidor de actualización es el único que compara contenidos.
export function needsStartupUpgrade(directory: string): boolean {
  try {
    const lock = join(directory, ".upgrade.lock")
    if (stat(lock + ".sqlite") && probeLockState(lock, { create: false }) !== "free") return true
    const saved = readReceipt(join(directory, ".upgrade-v1.json"))
    const source = join(directory, PREVIOUS_MEMORY_FILE)
    if (!saved) return Boolean(stat(source)?.size || auxiliaries.some(suffix => stat(source + suffix)))
    if (pendingBackups(saved).length || saved.replacing || !saved.published) return true
    const current = stat(join(directory, MEMORY_FILE))
    if (!current?.isFile() || current.nlink !== 1n || !current.size) return true
    return needsOriginCheck(directory, saved)
  } catch { return true }
}

// Fastify no puede sustituir una base ya publicada. Una nueva diferencia
// pertenece al siguiente arranque, incluso si aparece entre ambos controles.
export function publicationPending(directory: string) {
  const saved = readReceipt(join(directory, ".upgrade-v1.json"))
  if (saved?.replacing) return true
  if (!saved?.published) return needsStartupUpgrade(directory)
  if (needsOriginCheck(directory, saved)) logUpgrade(directory, "previous_deferred_until_restart")
  return false
}

function planArchive(target: string): Archive {
  origin(target)
  return {
    name: "memory-abandoned-" + new Date().toISOString().replaceAll(":", "-") + "-" + randomUUID() + ".sqlite",
    stamps: components.map(suffix => stamp(target + suffix)),
  }
}

// Primero se asegura otro nombre durable para la base activa. Después se
// trasladan sus auxiliares y un rename atómico reemplaza el nombre activo.
// El recibo ya identifica ambos lados, incluso tras un corte entre pasos.
function replaceActive(directory: string, target: string, stage: string, item: Receipt) {
  const archive = item.abandoned?.at(-1)
  if (!archive || stat(target + "-journal")) return fail("upgrade_archive_changed")
  const previous = join(directory, archive.name)
  const done = stamp(target) === item.sealed
  if (done) {
    if (stat(stage) || stat(target)?.nlink !== 1n) fail("upgrade_stage_changed")
  } else {
    if (stamp(stage) !== item.sealed || stat(stage)?.nlink !== 1n || stamp(target) !== archive.stamps[0]) fail("upgrade_stage_changed")
    if (!stat(previous)) {
      if (stat(target)?.nlink !== 1n) fail("upgrade_archive_changed")
      linkSync(target, previous)
    }
    fsyncDirectorySync(directory)
  }
  if (stamp(previous) !== archive.stamps[0] || stat(previous)?.nlink !== (done ? 1n : 2n)) fail("upgrade_archive_changed")
  for (const [i, suffix] of components.entries()) {
    if (!suffix) continue
    const from = target + suffix, to = previous + suffix
    const expected = archive.stamps[i]
    if (!stat(from) && stamp(to) === expected) continue
    if (done || !expected || stat(to) || stamp(from) !== expected || stat(from)?.nlink !== 1n) fail("upgrade_archive_changed")
    renameWithRetrySync(from, to)
    fsyncDirectorySync(directory)
  }
  if (!done) renameWithRetrySync(stage, target)
  fsyncDirectorySync(directory)
  fsyncDirectorySync(join(directory, ".upgrade-" + item.attempt))
  if (stamp(target) !== item.sealed || stamp(previous) !== archive.stamps[0]) fail("upgrade_archive_changed")
}

async function verifyReceiptBackup(directory: string, vault: Vault, item: Receipt, report: Progress) {
  const tick = meter(report)
  report("Verificando el respaldo anterior", 97)
  const staged = join(directory, ".upgrade-" + item.attempt, "backups", item.backup + ".ahb")
  const file = item.replacing && stat(staged) ? staged : join(directory, "backups", item.backup + ".ahb")
  const info = stat(file)
  if (!info?.isFile() || info.nlink !== 1n) fail("upgrade_backup_changed")
  const snapshot = await new SnapshotStore(directory, vault, {
    onTransfer: (_, bytes) => tick("Verificando el respaldo anterior", 97, bytes),
  }).verify(file)
  if (snapshot.id !== item.backup || (item.backupSource && snapshot.upgrade?.source !== item.backupSource))
    fail("upgrade_backup_changed")
}

// Si un renombre falla antes del intercambio, se puede conservar la base
// publicada. Solo deshacemos movimientos con identidad todavía comprobable.
function undoUnswapped(directory: string, item: Receipt, previous: Receipt) {
  const archive = item.abandoned?.at(-1)
  const target = join(directory, MEMORY_FILE)
  if (!archive || stamp(target) !== archive.stamps[0]) return
  const name = join(directory, archive.name)
  if (stat(name)) {
    if (stamp(name) !== archive.stamps[0] || stat(name)?.nlink !== 2n) fail("upgrade_archive_changed")
    for (const [i, suffix] of components.entries()) {
      if (!suffix || !stat(name + suffix)) continue
      if (stat(target + suffix) || stamp(name + suffix) !== archive.stamps[i]) fail("upgrade_archive_changed")
      renameWithRetrySync(name + suffix, target + suffix)
      fsyncDirectorySync(directory)
    }
    unlinkSync(name)
    fsyncDirectorySync(directory)
  }
  if (components.some((suffix, i) => stamp(target + suffix) !== archive.stamps[i])) fail("upgrade_archive_changed")
  persistReceipt(directory, join(directory, ".upgrade-v1.json"), previous, item)
}

// Con replacing el corte ya está sellado. Ninguna escritura posterior de
// 0.15 participa en la decisión de cómo completar esta publicación.
async function publishReplacement(directory: string, item: Receipt, previous?: Receipt) {
  const target = join(directory, MEMORY_FILE)
  const source = join(directory, PREVIOUS_MEMORY_FILE)
  const work = join(directory, ".upgrade-" + item.attempt), stage = join(work, MEMORY_FILE)
  const receipt = join(directory, ".upgrade-v1.json")
  return withReplacementBackup(directory, work, item.backup, async (publishBackup, provisional) => {
    const unlock = await acquireFileLocks([target], { timeoutMs: 60_000 })
    try {
      checkReceipt(receipt, previous ?? item)
      requireOffline(directory, target)
      if (restoreStateBlock(target) || !stat(work)?.isDirectory() || auxiliaries.some(suffix => stat(stage + suffix)))
        fail("upgrade_cut_changed")
      let rollback = previous
      if (previous) {
        requireOffline(directory, source)
        if (origin(source) !== item.source || restoreStateBlock(source) || stamp(stage) !== item.sealed)
          fail("upgrade_cut_changed")
        const deferred = pendingBackups(previous)
        if (deferred.length) {
          if (!samePublishedFile(target, previous)) fail("upgrade_published_changed")
          item.deferred_backups = deferred
        }
        if (provisional) {
          rollback = { ...previous, provisional, ...(deferred.length ? { deferred_backups: deferred } : {}) }
          persistReceipt(directory, receipt, rollback, previous)
        }
      }
      publishBackup()
      if (previous) {
        if (origin(source) !== item.source || stamp(stage) !== item.sealed) fail("upgrade_cut_changed")
        // Un restaurador externo pudo reemplazar la activa durante la publicación
        // del F1. Validar la misma identidad que replaceActive va a exigir.
        const archive = planArchive(target)
        if (!matchesPublication(archive.stamps[0], previous)) fail("upgrade_published_changed")
        item.abandoned = [...(previous.abandoned ?? []), archive]
        item.replacing = true
        persistReceipt(directory, receipt, item, rollback)
      } else fsyncDirectorySync(directory)
      try { replaceActive(directory, target, stage, item) } catch (error) {
        if (rollback) undoUnswapped(directory, item, rollback)
        throw error
      }
      const result = published(item)
      persistReceipt(directory, receipt, result, item)
      return result
    } finally { await unlock() }
  })
}

// El provisional en curso pertenece al intento actual. Los pendientes de
// intentos anteriores conservan su propio padre para comprobar el journal.
function pendingBackups(saved: Receipt): DeferredBackup[] {
  const pending = saved.deferred_backups ?? []
  return saved.provisional ? [...pending, { ...saved.provisional, parent: saved.attempt }] : pending
}

function matchesPublication(identity: string | null | undefined, saved: Receipt) {
  if (!identity || !saved.published || saved.replacing) return false
  // Los cambios normales de 1.x pueden modificar el tamaño y la fecha.
  const [dev, ino] = identity.split("/")
  return saved.sealed.startsWith(dev + "/" + ino + "/")
}

function samePublishedFile(target: string, saved: Receipt) {
  const info = stat(target)
  return info?.isFile() && info.nlink === 1n && info.size > 0n &&
    matchesPublication([info.dev, info.ino].join("/"), saved)
}

async function clearProvisional(directory: string, saved: Receipt) {
  const pending = pendingBackups(saved)
  // Si cambió la activa antes del intercambio, el recibo aún señala la
  // publicación anterior. Solo se descartan provisionales con identidad propia.
  if (!pending.length || !saved.published || saved.replacing) return saved
  const deferred: DeferredBackup[] = []
  for (const backup of pending) {
    try {
      if (backup.id === saved.backup) fail("upgrade_backup_changed")
      await discardProvisionalBackup(directory, backup, backup.parent)
    } catch {
      deferred.push(backup)
      logUpgrade(directory, "provisional_cleanup_deferred")
    }
  }
  if (deferred.length === pending.length) return saved
  const { provisional: _provisional, deferred_backups: _deferred, ...published } = saved
  const next = deferred.length ? { ...published, deferred_backups: deferred } : published
  persistReceipt(directory, join(directory, ".upgrade-v1.json"), next, saved)
  return next
}

async function migrateAgain(directory: string, vault: Vault, saved: Receipt, report: Progress, attempt: string) {
  const source = join(directory, PREVIOUS_MEMORY_FILE)
  const receipt = join(directory, ".upgrade-v1.json")
  const changed = changedAfterPublication(directory, saved, report)
  if (!changed) return
  try {
    requireOffline(directory, source)
    if (restoreStateBlock(source) || restoreStateBlock(join(directory, MEMORY_FILE))) fail("upgrade_not_admitted")
    const item = await prepare(directory, source, vault, changed.identity, report, attempt, undefined, saved)
    if (item.source_sha256 !== changed.hash) fail("upgrade_source_changed")
    report("Publicando tus datos", 98, join(directory, ".upgrade-" + attempt, MEMORY_FILE))
    await publishReplacement(directory, item, saved)
  } catch (error) {
    // Si ya empezó el intercambio, hay que reconciliarlo antes de abrir SQLite.
    // Hasta entonces los archivos activos y el recibo publicado son los anteriores.
    const current = readReceipt(receipt)
    if (current?.replacing) {
      await verifyReceiptBackup(directory, vault, current, report)
      await publishReplacement(directory, current)
      return
    }
    if (!current?.published) throw error
    if (current.attempt !== saved.attempt) return
    logUpgrade(directory, "previous_migration_failed")
    try {
      const failed = { ...current, failed_sha256: changed.hash, failed_source: changed.identity }
      persistReceipt(directory, receipt, failed, current)
      await clearProvisional(directory, failed)
    } catch { logUpgrade(directory, "previous_failure_record_deferred") }
  }
}

export function upgradeMemory(directory: string, vault: Vault, report: Progress = () => {}) {
  return runUpgrade(directory, vault, report, true)
}

async function runUpgrade(directory: string, vault: Vault, report: Progress, startup: boolean) {
  const source = join(directory, PREVIOUS_MEMORY_FILE), target = join(directory, MEMORY_FILE)
  const receipt = join(directory, ".upgrade-v1.json")
  if (!stat(receipt) && !stat(source)?.size) {
    if (auxiliaries.some(suffix => stat(source + suffix))) fail("upgrade_orphan_auxiliary")
    return
  }
  let nextReport = 0
  const release = await acquireFileLock(join(directory, ".upgrade.lock"), {
    timeoutMs: 10 * 60_000,
    onWait: elapsed => {
      if (elapsed < nextReport) return
      nextReport = elapsed + 4_000
      report("Esperando que otro proceso libere los datos", 1)
    },
  }).catch(error => {
    if (error instanceof Error && error.message === "snapshot_lock_timeout") return fail("upgrade_lock_timeout")
    throw error
  })
  const attempt = randomUUID()
  try {
    sweepStages(directory)
    let saved = readReceipt(receipt)
    if (!startup && saved?.replacing) fail("upgrade_replacement_pending")
    if (!startup && saved?.published) {
      if (needsOriginCheck(directory, saved)) logUpgrade(directory, "previous_deferred_until_restart")
      return
    }
    if (saved?.replacing) {
      await verifyReceiptBackup(directory, vault, saved, report)
      report("Publicando tus datos", 98)
      saved = await publishReplacement(directory, saved)
    }
    if (saved?.published && pendingBackups(saved).length) {
      try { saved = await clearProvisional(directory, saved) } catch {
        logUpgrade(directory, "provisional_cleanup_deferred")
        saved = readReceipt(receipt)
      }
      if (!saved || !samePublishedFile(target, saved)) {
        logUpgrade(directory, "provisional_active_identity_changed")
        return
      }
    }
    const current = stat(target)
    if (saved?.retired) {
      if (readdirSync(directory).includes(PREVIOUS_MEMORY_FILE)) logUpgrade(directory, "previous_ignored_after_retirement")
      return
    }
    if (saved?.published) {
      if (!current?.isFile() || current.nlink !== 1n || !current.size) fail("upgrade_published_missing")
      return await migrateAgain(directory, vault, saved, report, attempt)
    }
    const fingerprint = origin(source)
    if (saved && saved.source !== fingerprint) fail("upgrade_source_changed")
    if (current && !saved) fail("upgrade_ambiguous_destination")
    if (!stat(source)?.size || restoreStateBlock(source) || restoreStateBlock(target)) fail("upgrade_not_admitted")
    requireOffline(directory, source)
    const linked = current ? saved : undefined
    const item = linked ?? await prepare(directory, source, vault, fingerprint, report, attempt, saved)
    const work = join(directory, ".upgrade-" + item.attempt), stage = join(work, MEMORY_FILE)
    if (linked) await verifyReceiptBackup(directory, vault, item, report)
    report("Publicando tus datos", 98, stage)
    const unlock = await acquireFileLocks([target], { timeoutMs: 60_000 })
    try {
      requireOffline(directory, source)
      if (origin(source) !== item.source || restoreStateBlock(source) || restoreStateBlock(target)
        || !stat(work)?.isDirectory() || auxiliaries.some(suffix => stat(stage + suffix))) fail("upgrade_cut_changed")
      if (auxiliaries.some(suffix => stat(target + suffix))) fail("upgrade_cut_changed")
      if (linked && !stat(stage) && stamp(target) === item.sealed && stat(target)?.nlink === 1n) {
        fsyncDirectorySync(work)
        persistReceipt(directory, receipt, published(item), item)
        return
      }
      if (stamp(stage) !== item.sealed) fail("upgrade_stage_changed")
      if (linked) {
        checkReceipt(receipt, linked)
      } else {
        if (stat(target) || stat(stage)?.nlink !== 1n) fail("upgrade_destination_conflict")
        if (!saved || saved.backup !== item.backup || saved.attempt !== item.attempt) {
          persistReceipt(directory, receipt, item, saved)
        } else {
          checkReceipt(receipt, saved)
          // Un corte previo pudo ocurrir entre el rename del recibo y su fsync.
          fsyncDirectorySync(directory)
        }
        linkSync(stage, target)
      }
      fsyncDirectorySync(directory)
      if (stat(target)?.nlink !== 2n || stamp(target) !== item.sealed || stamp(stage) !== item.sealed) fail("upgrade_alias_unproven")
      unlinkSync(stage)
      fsyncDirectorySync(work)
      persistReceipt(directory, receipt, published(item), item)
    } finally { await unlock() }
  } finally {
    try { sweepStages(directory, attempt) } catch { /* Preserve unverified stages. */ }
    await release()
  }
}

const pending = new Map<string, Promise<void>>()
export function pendingUpgrade(directory: string, vault: Vault) {
  const key = resolve(directory)
  const active = pending.get(key)
  if (active) return active
  let names: string[]
  try { names = readdirSync(key) } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return
    throw error
  }
  if (!names.some(name => name === ".upgrade-v1.json" || name === PREVIOUS_MEMORY_FILE ||
    auxiliaries.some(suffix => name === PREVIOUS_MEMORY_FILE + suffix))) return
  const saved = readReceipt(join(key, ".upgrade-v1.json"))
  if (saved?.replacing) fail("upgrade_replacement_pending")
  if (saved?.published) {
    if (saved.retired && names.includes(PREVIOUS_MEMORY_FILE)) logUpgrade(key, "previous_ignored_after_retirement")
    if (needsOriginCheck(key, saved)) logUpgrade(key, "previous_deferred_until_restart")
    return
  }
  const operation = runUpgrade(key, vault, () => {}, false).finally(() => { pending.delete(key) })
  pending.set(key, operation)
  return operation
}

const day = 86_400_000
type RetirementAction = { kind: "status" | "automatic" } | { kind: "notice" | "retire"; attempt: string; confirmation?: string }

// Una confirmación de borrado normal no autoriza descartar cambios que se
// detectaron después. Solo vinculamos el diálogo a las identidades en disco,
// sin sellar como válido el contenido de un WAL dudoso.
function unverifiedConfirmation(source: string, attempt: string) {
  const files = ["", "-wal", "-journal"].map(suffix => stamp(source + suffix))
  return createHash("sha256").update(JSON.stringify([attempt, files])).digest("hex")
}

function retirementFile(directory: string, name: string) {
  const info = stat(join(directory, name))
  if (!info) return
  if (!info.isFile() || info.nlink !== 1n) return fail("upgrade_cleanup_ambiguous")
  return {
    name, bytes: Number(info.size),
    identity: [info.dev, info.ino, info.size, info.mtimeNs, info.birthtimeNs].join("/"),
  }
}

// Nunca se toman rutas del plan. Se reconstruyen desde el catálogo de F1 y
// los nombres validados del recibo. El origen se elimina al final, con sus
// auxiliares primero, para reconocer una reinstalación incluso tras un corte.
function retirementFiles(directory: string, saved: Receipt, backups: string[]) {
  const names = [...backups]
  for (const archive of saved.abandoned ?? []) {
    for (const suffix of [...auxiliaries, ""]) names.push(archive.name + suffix)
  }
  const source = PREVIOUS_MEMORY_FILE
  const originNames = [...auxiliaries, ""].map(suffix => source + suffix)
  const plan = saved.cleanup
  // Una nueva escritura en WAL también reemplaza el conjunto, aunque el
  // archivo principal siga teniendo la misma identidad.
  if (!saved.retired || (plan?.[source] && originNames.every(name => {
    const file = retirementFile(directory, name)
    return file ? plan[name] === file.identity : name !== source
  }))) names.push(...originNames)
  return names.flatMap(name => {
    const file = retirementFile(directory, name)
    return file && (!saved.cleanup || saved.cleanup[name] === file.identity) ? [file] : []
  })
}

export async function previousData(directory: string, action: RetirementAction) {
  const receipt = join(directory, ".upgrade-v1.json")
  if (!stat(receipt)) {
    if ("attempt" in action) fail("upgrade_attempt_changed")
    return null
  }
  const release = await acquireFileLock(join(directory, ".upgrade.lock"))
  try {
    const saved = readReceipt(receipt)
    if ("attempt" in action && (action.attempt !== saved?.attempt || !saved.published || saved.cleanup_done))
      fail("upgrade_attempt_changed")
    if (!saved?.published) return null
    const excluded = new Set(pendingBackups(saved).map(backup => backup.id))
    const cleanup_pending = excluded.size > 0
    const migration_failed = !!saved.failed_sha256 && !saved.retired
    if (cleanup_pending && action.kind === "status" && saved.cleanup_done)
      return { cleanup_pending, migration_failed, can_retire: false as const }
    if (saved.cleanup_done) return null
    // Un borrado manual ya confirmado se completa incluso tras un corte.
    if (cleanup_pending && !saved.cleanup && (action.kind === "automatic" || action.kind === "notice")) return null
    // Si la validación falló, se conserva la identidad anterior. Esa misma
    // diferencia vuelve a activar la comprobación en el siguiente arranque.
    const unverified = needsOriginCheck(directory, saved) || (cleanup_pending && migration_failed)
    if (unverified && (action.kind === "automatic" || action.kind === "notice")) return null
    if (!unverified && saved.failed_sha256 && !saved.retired) {
      if (action.kind === "retire") return fail("upgrade_source_changed")
      return { migration_failed: true as const }
    }
    const now = Date.now()
    const expires = (saved.published_at ? Date.parse(saved.published_at) : now) + 30 * day
    const warn = !cleanup_pending && !unverified && now >= expires - 3 * day
    const shown = saved.notice_shown_at ? Date.parse(saved.notice_shown_at) : undefined
    const deadline = Math.max(expires, (shown ?? now) + 3 * day)
    if (!Number.isFinite(deadline)) return fail("upgrade_receipt_invalid")
    if (action.kind === "automatic" && !saved.cleanup && (shown === undefined || now < deadline)) return null
    if (action.kind === "notice") {
      if (warn && shown === undefined && !saved.cleanup)
        persistReceipt(directory, receipt, { ...saved, notice_shown_at: new Date(now).toISOString() }, saved)
      return null
    }
    return await withUpgradeBackups(directory, excluded, backups => {
      const source = join(directory, PREVIOUS_MEMORY_FILE)
      const files = retirementFiles(directory, saved, backups)
      if (action.kind === "status") {
        if (!files.length && !cleanup_pending) return null
        return { cleanup_pending, migration_failed, can_retire: files.length > 0, attempt: saved.attempt, bytes: files.reduce((sum, file) => sum + file.bytes, 0),
          delete_at: unverified || cleanup_pending ? null : new Date(deadline).toISOString(), warn, acknowledged: shown !== undefined,
          retiring: !!saved.cleanup, unverified, ...(unverified ? { confirmation: unverifiedConfirmation(source, saved.attempt) } : {}) }
      }
      if (migrationBlockers(directory).length || restoreStateBlock(join(directory, MEMORY_FILE)) || restoreStateBlock(source))
        return fail("upgrade_retirement_blocked")
      if (!saved.retired && !files.some(file => file.name === PREVIOUS_MEMORY_FILE))
        return fail("upgrade_source_changed")
      if (files.some(file => file.name === PREVIOUS_MEMORY_FILE)) {
        requireOffline(directory, source)
        if (unverified) {
          if (action.kind !== "retire" || action.confirmation !== unverifiedConfirmation(source, saved.attempt))
            return fail("upgrade_attempt_changed")
        } else if (action.kind === "retire" && action.confirmation) return fail("upgrade_attempt_changed")
        else if (!saved.retired && origin(source) !== saved.source) return fail("upgrade_source_changed")
      }
      let plan = saved
      if (!saved.cleanup) {
        plan = { ...saved, retired: true, cleanup: Object.fromEntries(files.map(file => [file.name, file.identity])) }
        persistReceipt(directory, receipt, plan, saved)
      } else {
        // El corte pudo ocurrir después del rename y antes del fsync.
        fsyncDirectorySync(directory)
      }
      for (const file of files) {
        if (retirementFile(directory, file.name)?.identity !== file.identity) return fail("upgrade_cleanup_changed")
        unlinkSync(join(directory, file.name))
      }
      fsyncDirectorySync(join(directory, "backups"))
      fsyncDirectorySync(directory)
      const { cleanup: _cleanup, ...done } = plan
      persistReceipt(directory, receipt, { ...done, cleanup_done: true }, plan)
      logUpgrade(directory, "previous_retired")
      return null
    })
  } finally { await release() }
}
