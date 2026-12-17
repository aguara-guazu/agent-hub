import { backupError, requireBackupSpace } from "./projects/backup-space.js"
import { sequenceFloor, type SequenceFloor } from "./sharing/sequences.js"
import { createHash, createHmac, randomUUID, timingSafeEqual } from "node:crypto"
import { createReadStream, existsSync } from "node:fs"
import { lstat, mkdir, open, readFile, readdir, rm, stat, statfs, writeFile } from "node:fs/promises"
import { dirname, join, relative, resolve, sep, basename } from "node:path"
import { DatabaseSync, backup as sqliteBackup } from "node:sqlite"
import { Transform } from "node:stream"
import { Worker } from "node:worker_threads"
import { fileURLToPath, pathToFileURL } from "node:url"
import { constants as zlibConstants, createGunzip, createGzip, createZstdCompress, createZstdDecompress } from "node:zlib"
import type { Vault } from "./config.js"
import type { MemoryStore } from "./store.js"
import { canonical } from "./store.js"
import { backupAuthKey, backupAuthKeys, type BackupAuthKey } from "./os-secret.js"
import { hubLog } from "./report.js"
import type { SnapshotWorkerInput, SnapshotWorkerDone, SnapshotWorkerSource } from "./snapshot-worker.js"
import { acquireFileLock, acquireFileLockSync, acquireSharedLocks, acquireSharedLocksSync, acquireFileLocks, acquireFileLocksSync, dataAdmissionForLockPath, dataLockPaths, inspectPauseLock, isReservedRecordingsLockName, legacyRecordingsLockPath, lockFileIdentity, lockOwner, openDatabaseWithGate, probeLockState, recordingActivityPath, recordingsLockPath, restartRequiredError } from "./file-lock.js"
import { clearRestoreMarkers, removeRestoreMarker, restoreMarkerPathForFile, restorePendingReason, writeRestoreMarkers } from "./restore-state.js"
import { fsyncDirectory, fsyncDirectorySync, isCurrentRestoreTempNonce, renameWithRetryAsync, renameWithRetrySync, restoreTempNonce } from "./durable-fs.js"
import { databaseFileIdentity, MEMORY_FILE } from "./database-path.js"

const MAGIC = Buffer.from("AHUBSNAP1\n", "utf8")
const FORMAT = "agenthub-snapshot-v1"
const DEFAULT_CAP = 12 * 1024 ** 3
const KEEP = 3
const MAX_ENTRY_BYTES = 8 * 1024 ** 3
const MAX_TOTAL_BYTES = 64 * 1024 ** 3
const CUT_TIMEOUT_MS = 3_000
const BACKUP_TIMEOUT_MS = 10 * 60_000
const SNAPSHOT_DATABASES = ["memory.sqlite", "hub.db", "decisions.sqlite"] as const
const RECORDING_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/
const SNAPSHOT_ID = RECORDING_ID

export type SnapshotCompression = "zstd" | "gzip"
export type SnapshotEntryKind = "database" | "original" | "recording"

export interface SnapshotEntry {
  name: string
  kind: SnapshotEntryKind
  offset: number
  length: number
  sha256: string
  raw_sha256: string
  raw_bytes: number
}

export interface SnapshotDatabase {
  name: string
  entry: string
  sha256: string
  bytes: number
  raw_sha256: string
  quick_check: string
  foreign_key_check: number
  counts: Record<string, number>
  schema_version: number
  sqlite_version: string
  journal_mode: string
}

export interface SnapshotManifest {
  format: typeof FORMAT
  version: 1
  id: string
  generation: string
  created_at: string
  app_version: string
  sqlite_version: string
  compression: SnapshotCompression
  directories: Array<"originals" | "recordings" | "desktop-recordings">
  entries: SnapshotEntry[]
  databases: SnapshotDatabase[]
  counts: Record<string, number>
  total_bytes: number
  total_uncompressed: number
  excluded_recordings?: string[]
  absent_databases?: string[]
  signing_key?: { source: "vault" | "env" | "keychain"; id: string }
  upgrade?: { source: string; attempt: string; parent?: string; auxiliary?: Record<string, string> }
  auth?: { algorithm: "hmac-sha256"; value: string; key_id?: string }
}

export interface SnapshotRestoreWarning {
  /** Stable identifier used for idempotent delivery. */
  id?: string
  code: "restore_sidecar_quarantined" | "legacy_recordings_lock_busy"
  generation?: string
  database?: string
  component?: "wal" | "shm"
  component_name?: "wal" | "shm"
  source?: string
  quarantine_path?: string
  /** Alias for consumers that call the quarantine destination simply `path`. */
  path?: string
  bytes?: number
  sha256?: string
  status: "intent" | "completed" | "missing" | "invalid" | "blocked"
  updated_at: string
  /** First time this warning was recorded; starts the 30-day visibility window. */
  created_at?: string
  /** Set only by the explicit ack route; a logged warning is not acknowledged. */
  acknowledged_at?: string
  /** hub.log is written at most once per id; this is not an acknowledgement. */
  logged_at?: string
  message?: string
}

export interface SnapshotRecoveryResult {
  action: "none" | "discarded" | "restored" | "rolled_back"
  error?: string
  warnings?: SnapshotRestoreWarning[]
}

export interface SnapshotJournal {
  capture_owner?: { pid: number; dev: string; ino: string; birth: string }
  generation: string
  backup_id: string
  state: "preparing" | "published" | "restore_prepared" | "restoring" | "final_prepared" | "restore_complete" | "closed" | "rolled_back" | "failed" | "indeterminate"
  snapshot?: string
  staging?: string
  rollback?: string
  targets?: SnapshotTargets
  manifest?: SnapshotManifest
  restore_plan?: SnapshotRestorePlan
  restore_phases?: Record<string, RestorePhase>
  /** Intent and expected content hash persisted before a destination rename. */
  restore_intents?: Record<string, { action: "install" | "restore"; sha256: string }>
  /** Durable sidecar quarantine intents and completions. */
  restore_warnings?: SnapshotRestoreWarning[]
  /** Post-checkpoint hashes that must be durable before restore_complete is published. */
  restore_final_hashes?: Record<string, string>
  /** Private directory inventories prepared before publication. */
  restore_final_directories?: Record<string, { existed: boolean; inventory: SnapshotDirectoryInventory }>
  /** Private directory where final database images are prepared. */
  final_staging?: string
  /** Last durable component phase; recovery uses it with the on-disk group to converge. */
  restore_step?: {
    action: "install" | "rollback"
    key: string
    component: "database" | "wal" | "shm" | "directory" | "done"
    updated_at: string
  }
  error?: string
  reason?: string
  authenticated?: boolean
  updated_at: string
}

export interface SnapshotTargets {
  memoryDb: string
  hubDb: string
  decisionsDb: string
  originals: string
  recordings: string
  desktopRecordings?: string
}

export interface SnapshotRestoreDestination {
  /** The destination existed before applying; false is a durable absence. */
  existed: boolean
  /** The staged tree contains this component. */
  staged: boolean
  /** The snapshot records this database as absent; restore must remove it. */
  remove?: boolean
  /** Per-file presence for databases, or the directory itself. */
  components?: Record<string, boolean>
  /** Byte sizes captured before moving database components. */
  sizes?: Record<string, number>
  /** SHA-256 captured before moving file components. */
  hashes?: Record<string, string>
  /** Size and SHA-256 of the staged file that will replace a database. */
  staged_sizes?: Record<string, number>
  staged_hashes?: Record<string, string>
  /** Content inventory of the original and staged directory trees. */
  inventory?: SnapshotDirectoryInventory
  staged_inventory?: SnapshotDirectoryInventory
}

export type RestorePhase = "pending" | "saving" | "saved" | "installing" | "installed" | "restoring" | "restored" | "absent" | "rolled_back"
export type RestoreComponent = "database" | "wal" | "shm" | "directory"

export interface SnapshotFileInventoryEntry {
  path: string
  size: number
  sha256: string
}

export interface SnapshotDirectoryInventory {
  files: SnapshotFileInventoryEntry[]
  sha256: string
}

export interface SnapshotRestorePlan {
  destinations: Record<string, SnapshotRestoreDestination>
  /** Top-level entries present in each staged recordings directory. */
  recording_entries: Record<string, string[]>
}

export interface SnapshotOptions {
  upgrade?: SnapshotManifest["upgrade"]
  cutTimeoutMs?: number
  onVerifyArchive?: () => void
  onInspectCopy?: (path: string) => void
  onBackupCopy?: (bytes: number) => void
  onArchiveProgress?: (rawBytes: number) => void
  onSpaceEntry?: () => void
  onSourceCheck?: (bytes: number) => void
  onTransfer?: (operation: "write" | "verify" | "extract", bytes: number) => void
  hubDatabase?: string | undefined
  appVersion?: string | undefined
  retentionBytes?: number | undefined
  /** Pauses non-SQLite writers. The returned function resumes them. Throwing aborts before any copy. */
  barrier?: (() => Promise<() => Promise<void>>) | undefined
  method?: "vacuum" | "backup" | undefined
  /** Memory store used for the cross-process originals lock during capture. */
  store?: MemoryStore | undefined
  desktopRecordings?: string | undefined
  backupTimeoutMs?: number | undefined
  /** Identifies the reader of restore warnings so each startup surface receives them once. */
  consumer?: string | undefined
}

export interface SnapshotReceipt {
  id: string
  snapshot_id: string
  generation: string
  path: string
  download_url: string
  bytes: number
  created_at: string
  exported_at: string
  includes_credentials: false
  compression: SnapshotCompression
  databases: SnapshotDatabase[]
  counts: Record<string, number>
  retention: RetentionReport
}

export interface RetentionReport {
  kept: number
  removed: string[]
  bytes: number
  cap: number
  excess: number
  errors: string[]
  quarantined: string[]
}

interface PayloadState { report: SnapshotOptions["onArchiveProgress"]; bytes: number; handle: Awaited<ReturnType<typeof open>>; offset: number }

function now(): string { return new Date().toISOString() }
function compressionAvailable(): SnapshotCompression { return typeof createZstdCompress === "function" ? "zstd" : "gzip" }
function compressor(method: SnapshotCompression) {
  if (method === "zstd") return createZstdCompress({ params: { [zlibConstants.ZSTD_c_compressionLevel]: 3 } })
  return createGzip({ level: 6 })
}
function decompressor(method: SnapshotCompression) { return method === "zstd" ? createZstdDecompress() : createGunzip() }
function safeJoin(root: string, name: string): string {
  const target = resolve(root, name)
  if (target !== root && !target.startsWith(root + sep)) throw new Error("snapshot_path_escape")
  return target
}
function safeEntryName(name: string): string[] {
  if (!name || name.startsWith("/") || name.includes("\0") || name.includes("\\") || /^[a-zA-Z]:/.test(name)) throw new Error("snapshot_path_escape")
  const parts = name.split("/")
  if (parts.some(part => !part || part === "." || part === "..")) throw new Error("snapshot_path_escape")
  return parts
}
async function secureDirectory(root: string, parts: string[]): Promise<string> {
  let current = resolve(root)
  await mkdir(current, { recursive: true, mode: 0o700 })
  for (const part of parts) {
    current = join(current, part)
    const info = await lstat(current).catch(() => null)
    if (info) {
      if (!info.isDirectory() || info.isSymbolicLink()) throw new Error("snapshot_path_escape")
    } else await mkdir(current, { mode: 0o700 })
  }
  return current
}
function authKey(vault: Vault, create = false): BackupAuthKey | null { return backupAuthKey(vault, create) }
function signingSource(id: string) {
  return id.startsWith("local_") ? "vault" : id === "env" ? "env" : "keychain"
}
function signedPayload(manifest: Omit<SnapshotManifest, "auth">): string { return canonical(manifest) }
function authenticate(manifest: Omit<SnapshotManifest, "auth">, key: Buffer): string {
  return createHmac("sha256", key).update(signedPayload(manifest)).digest("hex")
}
function verifyAuth(manifest: SnapshotManifest, key: Buffer | null): boolean {
  if (!key || manifest.auth?.algorithm !== "hmac-sha256" || !manifest.auth.value) return false
  if (manifest.signing_key && (!manifest.auth.key_id || manifest.signing_key.id !== manifest.auth.key_id ||
      manifest.signing_key.source !== signingSource(manifest.auth.key_id))) return false
  const { auth: _auth, ...unsigned } = manifest
  const expected = authenticate(unsigned, key)
  const left = Buffer.from(expected), right = Buffer.from(manifest.auth.value)
  return left.length === right.length && timingSafeEqual(left, right)
}
async function readHeader(path: string, existing?: Awaited<ReturnType<typeof open>>): Promise<{ manifest: SnapshotManifest; dataStart: number }> {
  const handle = existing ?? await open(path, "r")
  try {
    const magic = Buffer.alloc(MAGIC.length)
    await handle.read(magic, 0, MAGIC.length, 0)
    if (!magic.equals(MAGIC)) throw new Error("snapshot_format_invalid")
    const size = Buffer.alloc(4)
    await handle.read(size, 0, 4, MAGIC.length)
    const length = size.readUInt32LE(0)
    if (length < 2 || length > 64 * 1024 * 1024) throw new Error("snapshot_manifest_invalid")
    const data = Buffer.alloc(length)
    await handle.read(data, 0, length, MAGIC.length + 4)
    const manifest = JSON.parse(data.toString("utf8")) as SnapshotManifest
    if (manifest.format !== FORMAT || manifest.version !== 1 || !Array.isArray(manifest.entries) || !Array.isArray(manifest.databases)) throw new Error("snapshot_manifest_invalid")
    if (manifest.compression !== "zstd" && manifest.compression !== "gzip") throw new Error("snapshot_manifest_invalid")
    if (!Array.isArray(manifest.directories)) throw new Error("snapshot_manifest_invalid")
    if (typeof manifest.id !== "string" || !SNAPSHOT_ID.test(manifest.id) || typeof manifest.generation !== "string" || !SNAPSHOT_ID.test(manifest.generation)) throw new Error("snapshot_manifest_invalid")
    if (typeof manifest.created_at !== "string" || !Number.isFinite(Date.parse(manifest.created_at))) throw new Error("snapshot_manifest_invalid")
    if (!Number.isSafeInteger(manifest.total_bytes) || manifest.total_bytes < 0 || !Number.isSafeInteger(manifest.total_uncompressed) || manifest.total_uncompressed < 0) throw new Error("snapshot_manifest_invalid")
    const allowedDirectories = new Set(["originals", "recordings", "desktop-recordings"])
    if (manifest.directories.some(directory => !allowedDirectories.has(directory)) || new Set(manifest.directories).size !== manifest.directories.length) throw new Error("snapshot_manifest_invalid")
    if (manifest.auth !== undefined) {
      if (manifest.auth?.algorithm !== "hmac-sha256" || typeof manifest.auth.value !== "string") throw new Error("snapshot_manifest_invalid")
      if (manifest.auth.key_id !== undefined && (typeof manifest.auth.key_id !== "string" || !/^[A-Za-z0-9_-]{1,64}$/.test(manifest.auth.key_id))) throw new Error("snapshot_manifest_invalid")
    }
    const entryNames = new Set<string>()
    for (const entry of manifest.entries) {
      if (!entry || typeof entry.name !== "string" || (entry.kind !== "database" && entry.kind !== "original" && entry.kind !== "recording")) throw new Error("snapshot_manifest_invalid")
      safeEntryName(entry.name)
      if (entry.kind === "database" && !entry.name.startsWith("databases/")) throw new Error("snapshot_manifest_invalid")
      if (entry.kind === "original" && !entry.name.startsWith("originals/")) throw new Error("snapshot_manifest_invalid")
      if (entry.kind === "recording" && !entry.name.startsWith("recordings/") && !entry.name.startsWith("desktop-recordings/")) throw new Error("snapshot_manifest_invalid")
      if (entry.kind !== "database" && !manifest.directories.some(directory => entry.name.startsWith(`${directory}/`))) throw new Error("snapshot_manifest_invalid")
      if (entryNames.has(entry.name)) throw new Error("snapshot_manifest_invalid")
      entryNames.add(entry.name)
      if (!Number.isSafeInteger(entry.length) || entry.length < 0 || !Number.isSafeInteger(entry.raw_bytes) || entry.raw_bytes < 0) throw new Error("snapshot_manifest_invalid")
      if (typeof entry.sha256 !== "string" || typeof entry.raw_sha256 !== "string") throw new Error("snapshot_manifest_invalid")
    }
    const absent = manifest.absent_databases ?? []
    if (!Array.isArray(absent) || absent.some(name => typeof name !== "string" || !SNAPSHOT_DATABASES.includes(name as typeof SNAPSHOT_DATABASES[number]))) throw new Error("snapshot_manifest_invalid")
    if (new Set(absent).size !== absent.length) throw new Error("snapshot_manifest_invalid")
    const presentNames = manifest.databases.map(db => db?.name)
    if (presentNames.some(name => typeof name !== "string" || !SNAPSHOT_DATABASES.includes(name as typeof SNAPSHOT_DATABASES[number]))) throw new Error("snapshot_manifest_invalid")
    if (new Set(presentNames).size !== presentNames.length) throw new Error("snapshot_manifest_invalid")
    if (presentNames.some(name => absent.includes(name as string))) throw new Error("snapshot_manifest_invalid")
    if (presentNames.length + absent.length !== SNAPSHOT_DATABASES.length) throw new Error("snapshot_manifest_invalid")
    for (const db of manifest.databases) {
      const entry = manifest.entries.find(item => item.name === db?.entry)
      if (!entry || entry.kind !== "database" || !db || typeof db.sha256 !== "string" || typeof db.raw_sha256 !== "string") throw new Error("snapshot_manifest_invalid")
      if (db.entry !== `databases/${db.name}`) throw new Error("snapshot_manifest_invalid")
    }
    return { manifest, dataStart: MAGIC.length + 4 + length }
  } finally { if (!existing) await handle.close() }
}
function journalFile(directory: string, generation: string): string {
  return join(directory, "backups", `journal-${generation}.json`)
}
const JOURNAL_PUBLISHED = Symbol("snapshot_journal_published")
function journalPublished(error: unknown): boolean {
  return typeof error === "object" && error !== null && (error as { [JOURNAL_PUBLISHED]?: boolean })[JOURNAL_PUBLISHED] === true
}
function restoreDurabilityUnknown(error: unknown): Error {
  const failure = restartRequiredError() as Error & { cause?: string; restorePending?: boolean; originalError?: unknown }
  failure.cause = "durability_unknown"
  failure.restorePending = true
  failure.originalError = error
  return failure
}
async function journal(directory: string, value: SnapshotJournal): Promise<void> {
  if (!SNAPSHOT_ID.test(value.generation) || !SNAPSHOT_ID.test(value.backup_id)) throw new Error("snapshot_journal_invalid")
  const dir = join(directory, "backups")
  await mkdir(dir, { recursive: true, mode: 0o700 })
  const path = journalFile(directory, value.generation), temp = `${path}.${process.pid}.${restoreTempNonce()}.tmp`
  let published = false
  try {
    const handle = await open(temp, "wx", 0o600)
    try { await handle.writeFile(JSON.stringify(value)); await handle.sync() } finally { await handle.close() }
    await renameWithRetryAsync(temp, path)
    published = true
    await fsyncDirectory(dir)
  } catch (error) {
    if (published) {
      if (typeof error === "object" && error !== null) (error as { [JOURNAL_PUBLISHED]?: boolean })[JOURNAL_PUBLISHED] = true
    } else {
      await rm(temp, { force: true }).catch(() => undefined)
    }
    throw error
  }
}
function journalSync(directory: string, value: SnapshotJournal): void {
  if (!SNAPSHOT_ID.test(value.generation) || !SNAPSHOT_ID.test(value.backup_id)) throw new Error("snapshot_journal_invalid")
  const dir = join(directory, "backups")
  mkdirSync(dir, { recursive: true, mode: 0o700 })
  const path = journalFile(directory, value.generation), temp = `${path}.${process.pid}.${restoreTempNonce()}.tmp`
  const fd = openSync(temp, "wx", 0o600)
  try { writeFileSync(fd, JSON.stringify(value)); fsyncSync(fd) } finally { closeSync(fd) }
  renameWithRetrySync(temp, path)
  fsyncDirectorySync(dir)
}
function readJournals(directory: string): Array<{ path: string; state: SnapshotJournal }> {
  const dir = join(directory, "backups")
  if (!existsSync(dir)) return []
  const names = readdirSync(dir).filter(name => name === "journal.json" || /^journal-[0-9a-f-]+\.json$/.test(name))
  const journals: Array<{ path: string; state: SnapshotJournal }> = []
  const states = new Set(["preparing", "published", "restore_prepared", "restoring", "final_prepared", "restore_complete", "closed", "rolled_back", "failed", "indeterminate"])
  for (const name of names) {
    const path = join(dir, name)
    let state: SnapshotJournal
    try { state = JSON.parse(readFileSync(path, "utf8")) as SnapshotJournal } catch { throw new Error("snapshot_journal_invalid") }
    if (!state || typeof state.generation !== "string" || !SNAPSHOT_ID.test(state.generation) || !states.has(state.state)) throw new Error("snapshot_journal_invalid")
    if (typeof state.backup_id !== "string" || !SNAPSHOT_ID.test(state.backup_id)) throw new Error("snapshot_journal_invalid")
    journals.push({ path, state })
  }
  return journals
}
function pendingRestore(directory: string): boolean {
  return restorePendingReason(directory) !== null
}
function snapshotLockPath(directory: string): string {
  return join(directory, "backups", ".snapshot.lock")
}

async function withSnapshotLock<T>(directory: string, action: () => Promise<T>): Promise<T> {
  await mkdir(join(directory, "backups"), { recursive: true, mode: 0o700 })
  const release = await acquireFileLock(snapshotLockPath(directory))
  try { return await action() } finally { await release() }
}

function withSnapshotLockSync<T>(directory: string, action: () => T): T {
  mkdirSync(join(directory, "backups"), { recursive: true, mode: 0o700 })
  const release = acquireFileLockSync(snapshotLockPath(directory))
  try { return action() } finally { release() }
}

function dataLockFiles(targets: SnapshotTargets): string[] {
  return [targets.memoryDb, targets.hubDb, targets.decisionsDb]
}

function snapshotWorkerSources(targets: SnapshotTargets): SnapshotWorkerSource[] {
  const files: Record<SnapshotWorkerSource["name"], string> = {
    "memory.sqlite": targets.memoryDb,
    "hub.db": targets.hubDb,
    "decisions.sqlite": targets.decisionsDb,
  }
  return SNAPSHOT_DATABASES.map(name => {
    const file = files[name]
    if (!existsSync(file)) return { name, path: file, identity: null }
    const identity = databaseFileIdentity(file)
    return { name, path: identity.path, identity }
  })
}

async function withSharedDataLocks<T>(targets: SnapshotTargets, action: () => Promise<T>): Promise<T> {
  const release = await acquireSharedLocks(dataLockFiles(targets))
  try { return await action() } finally { await release() }
}

async function withExclusiveDataLocks<T>(targets: SnapshotTargets, action: () => Promise<T>): Promise<T> {
  const release = await acquireFileLocks(dataLockFiles(targets))
  try { return await action() } finally { await release() }
}
const confirmedUpdateFile = "confirmed-update.json"

function protectedSnapshots(directory: string, memoryDatabase: string, verified: Map<string, SnapshotManifest>): Set<string> {
  const journals = readJournals(directory)
  const updates = journals
    .filter(({ state }) => state.reason === "update" && state.state === "published" && state.snapshot)
    .sort((a, b) => b.state.updated_at.localeCompare(a.state.updated_at))
  const protectedPaths = new Set(updates[0]?.state.snapshot ? [updates[0].state.snapshot] : [])
  // Los respaldos de la migración comparten un único vencimiento, incluso
  // cuando hay dos capturas equivalentes. Solo el retiro puede eliminarlos.
  for (const { state } of journals) {
    if (state.reason !== "upgrade-v1" && !verified.has(state.backup_id)) continue
    protectedPaths.add(join(directory, "backups", state.backup_id + ".ahb"))
  }
  let confirmed: string | undefined
  try {
    const path = join(directory, "backups", confirmedUpdateFile)
    if (lstatSync(path).isFile()) {
      const record = JSON.parse(readFileSync(path, "utf8"))
      const found = updates.find(({ state }) => state.backup_id === record.id && state.generation === record.generation)
      if (record.version === 1 && found && lstatSync(join(directory, "backups", record.id + ".ahb")).isFile()) confirmed = record.id
    }
  } catch { /* Sin evidencia durable se conservan todas las actualizaciones. */ }
  for (const { state } of updates) {
    if (!confirmed || confirmed === state.backup_id) protectedPaths.add(join(directory, "backups", state.backup_id + ".ahb"))
  }
  if (memoryDatabase && existsSync(memoryDatabase)) {
    const gated = openDatabaseWithGate(memoryDatabase, { readOnly: true })
    try {
      const db = gated.db
      const hasStops = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='hub_stops'").get()
      if (hasStops) {
        const applied = db.prepare("SELECT backup_id FROM hub_stops WHERE reason='update' AND state='applied' AND backup_id IS NOT NULL ORDER BY updated_at DESC LIMIT 1").get() as { backup_id?: string } | undefined
        if (applied?.backup_id && /^[0-9a-f-]{36}$/.test(applied.backup_id)) protectedPaths.add(join(directory, "backups", `${applied.backup_id}.ahb`))
      }
    } finally { gated.release() }
  }
  return protectedPaths
}

export type ProvisionalBackup = { id: string; generation: string; identity: string }

function archiveIdentity(path: string) {
  const info = lstatSync(path, { bigint: true })
  if (!info.isFile() || info.nlink !== 1n) throw new Error("upgrade_backup_changed")
  return [info.dev, info.ino, info.size, info.mtimeNs, info.birthtimeNs].join("/")
}

// Solo se deshace la captura identificada por el recibo anterior. Un corte
// entre los dos borrados deja ese mismo recibo para continuar al reiniciar.
export async function discardProvisionalBackup(directory: string, backup: ProvisionalBackup, parent: string) {
  return withSnapshotLock(directory, async () => {
    if (pendingRestore(directory) || !SNAPSHOT_ID.test(backup.id) || !SNAPSHOT_ID.test(backup.generation))
      throw new Error("upgrade_backup_changed")
    const path = join(directory, "backups", backup.id + ".ahb")
    const journalPath = journalFile(directory, backup.generation)
    const entry = readJournals(directory).find(item => item.path === journalPath)
    if (entry && (entry.state.backup_id !== backup.id || entry.state.reason !== "upgrade-v1" ||
        entry.state.generation !== backup.generation || entry.state.manifest?.upgrade?.parent !== parent ||
        !["preparing", "published", "failed"].includes(entry.state.state))) throw new Error("upgrade_backup_changed")
    if (existsSync(path)) {
      if (!entry || archiveIdentity(path) !== backup.identity) throw new Error("upgrade_backup_changed")
      removeDurableSync(path)
    }
    if (entry) removeDurableSync(journalPath)
  })
}

// El catálogo y su journal deben quedar firmes antes de tocar la activa.
// El recibo publicado identifica el F1 provisional hasta iniciar el intercambio.
export async function withReplacementBackup<T>(directory: string, work: string, id: string,
  action: (publish: () => void, provisional?: ProvisionalBackup) => Promise<T>) {
  return withSnapshotLock(directory, async () => {
    if (pendingRestore(directory)) throw new Error("snapshot_restore_pending")
    const from = join(work, "backups", id + ".ahb")
    const to = join(directory, "backups", id + ".ahb")
    if (!existsSync(from)) {
      if (!existsSync(to)) throw new Error("upgrade_backup_changed")
      return action(() => fsyncDirectorySync(dirname(to)))
    }
    const entry = readJournals(work).find(({ state }) => state.backup_id === id && state.state === "published" && state.reason === "upgrade-v1")
    if (!entry || existsSync(to) || !entry.state.manifest?.upgrade?.parent ||
        entry.state.manifest.id !== id || entry.state.generation !== entry.state.manifest.generation)
      throw new Error("upgrade_backup_changed")
    const staged = { ...entry.state, snapshot: to }
    const provisional = { id, generation: staged.generation, identity: archiveIdentity(from) }
    return action(() => {
      journalSync(directory, { ...staged, state: "preparing" })
      if (archiveIdentity(from) !== provisional.identity || existsSync(to)) throw new Error("upgrade_backup_changed")
      renameWithRetrySync(from, to)
      fsyncDirectorySync(dirname(to))
      fsyncDirectorySync(dirname(from))
      journalSync(directory, staged)
    }, provisional)
  })
}

export async function withUpgradeBackups<T>(directory: string, excluded: ReadonlySet<string>, action: (names: string[]) => T) {
  return withSnapshotLock(directory, async () => {
    const backups = join(directory, "backups")
    if (!(await lstat(backups)).isDirectory() || pendingRestore(directory)) throw new Error("upgrade_retirement_blocked")
    const names: string[] = []
    for (const { state } of readJournals(directory)) {
      if (excluded.has(state.backup_id) || state.reason !== "upgrade-v1" || !["published", "preparing"].includes(state.state)) continue
      const name = state.backup_id + ".ahb"
      const path = join(backups, name)
      const info = await lstat(path).catch((error: NodeJS.ErrnoException) => {
        if (error.code !== "ENOENT") throw error
        return null
      })
      if (!info) continue
      if (!info.isFile() || info.nlink !== 1) throw new Error("upgrade_backup_changed")
      const { manifest } = await readHeader(path)
      // Los primeros respaldos de 1.x solo registraban el motivo en el journal.
      if (manifest.id !== state.backup_id || manifest.generation !== state.generation)
        throw new Error("upgrade_backup_changed")
      names.push(join("backups", name))
    }
    return action(names)
  })
}

function targets(directory: string, hubDatabase?: string, desktopRecordings?: string): SnapshotTargets {
  return {
    memoryDb: join(directory, MEMORY_FILE),
    decisionsDb: join(directory, "decisions.sqlite"),
    hubDb: hubDatabase ?? process.env.AGENTHUB_DATABASE_PATH ?? join(dirname(directory), "hub.db"),
    originals: join(directory, "originals"),
    recordings: join(directory, "recordings"),
    ...(desktopRecordings ? { desktopRecordings } : {}),
  }
}
async function listFiles(root: string, visited?: () => void): Promise<string[]> {
  const files: string[] = []
  const walk = async (dir: string) => {
    for (const entry of await readdir(dir, { withFileTypes: true })) {
      visited?.()
      if (isReservedRecordingsLockName(entry.name)) continue
      const path = join(dir, entry.name)
      if (entry.isSymbolicLink()) throw new Error("snapshot_symlink_unsupported")
      if (entry.isDirectory()) await walk(path)
      else if (entry.isFile()) files.push(path)
    }
  }
  if (existsSync(root)) await walk(root)
  return files
}
function databaseCounts(db: DatabaseSync): Record<string, number> {
  const counts: Record<string, number> = {}
  const tables = db.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name").all() as Array<{ name: string }>
  for (const { name } of tables) counts[name] = Number((db.prepare(`SELECT count(*) AS n FROM "${name.replaceAll("\"", "\"\"")}"`).get() as { n: number }).n)
  return counts
}
function inspectDatabase(path: string): Omit<SnapshotDatabase, "name" | "entry" | "sha256" | "bytes" | "raw_sha256"> {
  // immutable=1 reads exactly the checkpointed file and never creates -wal/-shm in staging.
  const db = new DatabaseSync(`${pathToFileURL(path).href}?immutable=1`, { readOnly: true })
  try {
    const quick = db.prepare("PRAGMA quick_check").get() as Record<string, unknown>
    const fk = db.prepare("PRAGMA foreign_key_check").all()
    let schema = Number((db.prepare("PRAGMA user_version").get() as { user_version: number }).user_version)
    try { schema = Math.max(schema, Number((db.prepare("SELECT COALESCE(MAX(version),0) AS version FROM schema_versions").get() as { version: number }).version)) } catch { /* older schema */ }
    return {
      quick_check: String(Object.values(quick)[0] ?? ""),
      foreign_key_check: fk.length,
      counts: databaseCounts(db),
      schema_version: schema,
      sqlite_version: String((db.prepare("SELECT sqlite_version() AS version").get() as { version: string }).version),
      journal_mode: String((db.prepare("PRAGMA journal_mode").get() as { journal_mode: string }).journal_mode),
    }
  } finally { db.close() }
}
function compareCounts(expected: Record<string, number>, actual: Record<string, number>): boolean {
  const keys = new Set([...Object.keys(expected), ...Object.keys(actual)])
  for (const key of keys) if ((expected[key] ?? 0) !== (actual[key] ?? 0)) return false
  return true
}

function verifyDatabaseVersionReferences(path: string, originals: Set<string>): void {
  const db = new DatabaseSync(`${pathToFileURL(path).href}?immutable=1`, { readOnly: true })
  let rows: Array<{ original_path: string }>
  try {
    rows = db.prepare("SELECT DISTINCT original_path FROM versions").all() as Array<{ original_path: string }>
  } finally {
    db.close()
  }
  if (!rows.length) return
  if (!originals.size) throw new Error("snapshot_restore_originals_missing")
  for (const row of rows) {
    if (typeof row.original_path !== "string" || !row.original_path) throw new Error("snapshot_restore_integrity_failed")
    const parts = safeEntryName(`originals/${row.original_path}`)
    const entryName = parts.join("/")
    if (!originals.has(entryName)) throw new Error("snapshot_restore_originals_missing")
  }
}

/** Every version in the restored memory must have its original, and zero originals is invalid when versions exist. */
function verifyVersionReferences(staging: string, manifest: SnapshotManifest): void {
  const memory = manifest.databases.find(db => db.name === "memory.sqlite")
  if (!memory) throw new Error("snapshot_manifest_invalid")
  const originals = new Set(manifest.entries.filter(entry => entry.kind === "original").map(entry => entry.name))
  verifyDatabaseVersionReferences(safeJoin(staging, memory.entry), originals)
  for (const entryName of originals) {
    const staged = safeJoin(staging, entryName)
    if (!existsSync(staged)) throw new Error("snapshot_restore_originals_missing")
  }
}
async function writeAll(handle: Awaited<ReturnType<typeof open>>, data: Buffer): Promise<void> {
  let offset = 0
  while (offset < data.length) {
    const { bytesWritten } = await handle.write(data, offset, data.length - offset)
    if (bytesWritten <= 0) throw new Error("snapshot_short_write")
    offset += bytesWritten
  }
}
async function addFile(payload: PayloadState, name: string, source: string, kind: SnapshotEntryKind, method: SnapshotCompression): Promise<SnapshotEntry> {
  const raw = createHash("sha256"), compressed = createHash("sha256")
  let rawBytes = 0, length = 0
  const start = payload.offset
  const meter = new Transform({ transform(chunk: Buffer, _encoding, callback) { raw.update(chunk); rawBytes += chunk.length; payload.bytes += chunk.length; payload.report?.(payload.bytes); callback(null, chunk) } })
  const counter = new Transform({ transform(chunk: Buffer, _encoding, callback) { compressed.update(chunk); length += chunk.length; callback(null, chunk) } })
  const input = createReadStream(source)
  for await (const chunk of input.pipe(meter).pipe(compressor(method)).pipe(counter)) await writeAll(payload.handle, chunk as Buffer)
  payload.offset += length
  return { name, kind, offset: start, length, sha256: compressed.digest("hex"), raw_sha256: raw.digest("hex"), raw_bytes: rawBytes }
}
function sanitizeDatabase(path: string): void {
  const db = new DatabaseSync(path)
  try {
    const tables = new Set((db.prepare("SELECT name FROM sqlite_schema WHERE type='table'").all() as Array<{ name: string }>).map(row => row.name))
    const now = new Date().toISOString()
    if (tables.has("api_tokens")) db.prepare("UPDATE api_tokens SET token_hash='restored-'||id, revoked_at=COALESCE(revoked_at,?), last_used_at=NULL").run(now)
    if (tables.has("chat_sessions")) {
      const columns = new Set((db.prepare("PRAGMA table_info(chat_sessions)").all() as Array<{ name: string }>).map(row => row.name))
      const assignments = ["key_hash='restored-'||id", "state='offline'", "closed_at=COALESCE(closed_at,?)"]
      if (columns.has("native_id")) assignments.push("native_id=NULL")
      if (columns.has("process_id")) assignments.push("process_id=NULL")
      if (columns.has("process_started")) assignments.push("process_started=NULL")
      if (columns.has("lease_until")) assignments.push("lease_until=NULL")
      if (columns.has("gateway_session_id")) assignments.push("gateway_session_id=NULL")
      if (columns.has("capability")) assignments.push("capability='next_turn'")
      if (columns.has("orca_terminal")) assignments.push("orca_terminal=NULL")
      if (columns.has("team_seen")) assignments.push("team_seen=0")
      if (columns.has("bootstrap_sent_at")) assignments.push("bootstrap_sent_at=NULL")
      if (columns.has("bootstrap_attempts")) assignments.push("bootstrap_attempts=0")
      db.prepare(`UPDATE chat_sessions SET ${assignments.join(",")}`).run(now)
    }
    if (tables.has("settings")) db.prepare("DELETE FROM settings WHERE key IN ('update_admission','update_hint')").run()
    db.exec("PRAGMA wal_checkpoint(TRUNCATE)")
  } finally { db.close() }
}

// Called under the snapshot lock, after capture has stopped or the owner is known dead.
function ownedCapture(path: string, state: SnapshotJournal, finished = false): boolean {
  return basename(path) === ".tmp-" + state.generation && ownedDirectory(path, state.capture_owner, finished)
}

function ownedDirectory(path: string, owner: SnapshotJournal["capture_owner"], finished: boolean) {
  if (!owner || !Number.isSafeInteger(owner.pid) || owner.pid <= 0) return false
  if (finished) {
    if (owner.pid !== process.pid) return false
  } else {
    try { process.kill(owner.pid, 0); return false } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ESRCH") return false
    }
  }
  try {
    const info = lstatSync(path, { bigint: true })
    return info.isDirectory() && !!info.dev && !!info.ino && !!info.birthtimeNs &&
      owner.dev === String(info.dev) && owner.ino === String(info.ino) && owner.birth === String(info.birthtimeNs)
  } catch { return false }
}

function verificationName(name: string) {
  return name.startsWith(".verify-") && SNAPSHOT_ID.test(name.slice(".verify-".length))
}

// list() también verifica fuera del candado. Nunca retirar el trabajo de un proceso vivo.
function removeVerification(path: string, finishedOwner?: SnapshotJournal["capture_owner"]): boolean {
  try {
    if (!verificationName(basename(path)) || !lstatSync(path).isDirectory()) return false
    let owner = finishedOwner
    if (!owner) {
      const marker = join(path, ".owner.json")
      const info = lstatSync(marker)
      if (!info.isFile() || info.nlink !== 1 || info.size > 1024) return false
      const record = JSON.parse(readFileSync(marker, "utf8"))
      if (record.name !== basename(path)) return false
      owner = record
    }
    if (!ownedDirectory(path, owner, Boolean(finishedOwner))) return false
    for (const name of readdirSync(path)) {
      if (name !== ".owner.json" && name !== "database") return false
      const info = lstatSync(join(path, name))
      if (!info.isFile() || info.nlink !== 1) return false
    }
    removeDurableSync(path, true)
    return true
  } catch { return false }
}

export class SnapshotStore {
  readonly targets: SnapshotTargets
  constructor(readonly directory: string, readonly vault: Vault, readonly options: SnapshotOptions = {}) {
    this.targets = targets(directory, options.hubDatabase, options.desktopRecordings)
  }
  private get backups(): string { return join(this.directory, "backups") }

  private async sourceHash(path: string): Promise<string> {
    const hash = createHash("sha256")
    let bytes = 0
    for await (const chunk of createReadStream(path, { highWaterMark: 1024 ** 2 })) {
      hash.update(chunk)
      bytes += (chunk as Buffer).length
      this.options.onSourceCheck?.(bytes)
    }
    return hash.digest("hex")
  }

  // SQLite incorpora el WAL en la imagen. Comparar antes de sanear credenciales,
  // porque el saneamiento puede cambiar las fechas aunque el origen sea idéntico.
  private async sameAuxiliaryDatabases(manifest: SnapshotManifest, work: string): Promise<boolean> {
    const expected = manifest.upgrade?.auxiliary
    if (!expected) return false
    const paths = { "hub.db": this.targets.hubDb, "decisions.sqlite": this.targets.decisionsDb }
    for (const [name, path] of Object.entries(paths)) {
      if (!existsSync(path)) {
        if (!manifest.absent_databases?.includes(name)) return false
        continue
      }
      const entry = manifest.entries.find(item => item.name === "databases/" + name)
      if (!entry || !expected[name]) return false
      const temp = join(work, "compare-" + name)
      const gated = openDatabaseWithGate(path, { readOnly: true })
      try {
        const { db } = gated
        db.exec("BEGIN")
        const page = Number(db.prepare("PRAGMA page_size").get()!.page_size)
        const count = Number(db.prepare("PRAGMA page_count").get()!.page_count)
        await requireBackupSpace(this.directory, [], [], false, BigInt(page) * BigInt(count))
        await sqliteBackup(db, temp, {
          progress: ({ totalPages, remainingPages }) => this.options.onSourceCheck?.((totalPages - remainingPages) * page),
        })
        if (await this.sourceHash(temp) !== expected[name]) return false
      } finally {
        gated.release()
        await rm(temp, { force: true })
      }
    }
    return true
  }

  private async sameSourceFiles(manifest: SnapshotManifest): Promise<boolean> {
    const expected = new Map(manifest.entries.filter(entry => entry.kind !== "database").map(entry => [entry.name, entry]))
    const directories = new Set<string>(manifest.directories)
    const { originals, recordings, desktopRecordings } = this.targets
    for (const [prefix, root] of [["originals", originals], ["recordings", recordings], ["desktop-recordings", desktopRecordings]] as const) {
      if (!root || !existsSync(root)) {
        if (directories.has(prefix)) return false
        continue
      }
      if (!directories.has(prefix) || !(await lstat(root)).isDirectory()) return false
      const pause = prefix === "desktop-recordings" ? await this.pauseDesktopRecordings(randomUUID()) : undefined
      try {
        if (pause) {
          const included = new Set(pause.finalized)
          const excluded = (await readdir(root, { withFileTypes: true }))
            .filter(item => item.isDirectory() && RECORDING_ID.test(item.name) && !included.has(item.name))
            .map(item => item.name).sort()
          if (canonical(excluded) !== canonical(manifest.excluded_recordings ?? [])) return false
        }
        const roots = pause ? pause.finalized.map(id => join(root, id)) : [root]
        for (const folder of roots) {
          for (const path of await listFiles(folder, this.options.onSpaceEntry)) {
            const name = prefix + "/" + relative(root, path).split(sep).join("/")
            const entry = expected.get(name)
            if (!entry || (await lstat(path)).size !== entry.raw_bytes || await this.sourceHash(path) !== entry.raw_sha256) return false
            expected.delete(name)
            this.options.onSpaceEntry?.()
          }
        }
      } finally { await pause?.release() }
    }
    return expected.size === 0
  }

  async reusableUpgrade(work: string, fingerprint: () => Promise<string>, preferredId?: string, parent?: string): Promise<SnapshotManifest | undefined> {
    return withSnapshotLock(this.directory, async () => {
      let source: string | undefined
      const candidates = readJournals(this.directory).sort((a, b) =>
        Number(b.state.backup_id === preferredId) - Number(a.state.backup_id === preferredId) ||
        b.state.updated_at.localeCompare(a.state.updated_at))
      for (const { state } of candidates) {
        if (state.reason !== "upgrade-v1" || !["published", "preparing"].includes(state.state) || !state.manifest?.upgrade) continue
        if (parent && state.manifest.upgrade.parent !== parent) continue
        source ??= await fingerprint()
        if (state.manifest.upgrade.source !== source) continue
        const path = join(this.backups, state.backup_id + ".ahb")
        const info = await lstat(path).catch((error: NodeJS.ErrnoException) => {
          if (error.code !== "ENOENT") throw error
          return null
        })
        if (!info) continue
        if (!info.isFile() || info.nlink !== 1) throw new Error("upgrade_backup_changed")
        const manifest = await this.verifyGood(path, true)
        if (manifest.id !== state.backup_id || manifest.generation !== state.generation || manifest.upgrade?.source !== source)
          throw new Error("upgrade_backup_changed")
        if (!await this.sameAuxiliaryDatabases(manifest, work) || !await this.sameSourceFiles(manifest)) continue
        if (state.state === "preparing") {
          await fsyncDirectory(this.backups)
          await journal(this.directory, { ...state, state: "published", updated_at: now() })
        }
        return manifest
      }
      return undefined
    })
  }

  async create(opts: { method?: "vacuum" | "backup"; barrier?: () => Promise<() => Promise<void>>; reason?: string } = {}): Promise<SnapshotReceipt> {
    return withSnapshotLock<SnapshotReceipt>(this.directory, () => withSharedDataLocks(this.targets, async () => {
      if (pendingRestore(this.directory)) throw new Error("snapshot_restore_pending")
      // Una segunda migración puede fallar sin dejar un respaldo público.
      // El corte y sus locks siguen correspondiendo al perfil real.
      const root = this.options.upgrade?.parent ? dirname(this.targets.memoryDb) : this.directory
      const archiveDir = join(root, "backups")
      await mkdir(archiveDir, { recursive: true, mode: 0o700 })
      const { originals, recordings, desktopRecordings } = this.targets
      await requireBackupSpace(archiveDir, dataLockFiles(this.targets),
        [originals, recordings, ...(desktopRecordings ? [desktopRecordings] : [])], false, 0n, this.options.onSpaceEntry)
      const id = randomUUID(), generation = randomUUID(), createdAt = now()
      const finalPath = join(archiveDir, `${id}.ahb`)
      const journalState: SnapshotJournal = { generation, backup_id: id, state: "preparing", snapshot: finalPath, ...(opts.reason ? { reason: opts.reason } : {}), updated_at: createdAt }
      await journal(root, journalState)
      const temp = join(archiveDir, `.tmp-${generation}`)
      await mkdir(temp, { mode: 0o700 })
      try {
        const info = await lstat(temp, { bigint: true })
        if (!info.isDirectory()) throw new Error("snapshot_temp_changed")
        journalState.capture_owner = { pid: process.pid, dev: String(info.dev), ino: String(info.ino), birth: String(info.birthtimeNs) }
        await journal(root, journalState)
        const manifest = await this.capture(temp, id, generation, createdAt, opts.barrier ?? this.options.barrier)
        const tempArchive = join(temp, `${id}.ahb.tmp`)
        await this.writeArchive(temp, tempArchive, manifest)
        if (opts.reason === "upgrade-v1") {
          this.options.onVerifyArchive?.()
          await this.verifyGood(tempArchive)
          // Record the verified generation before the rename, including its signed origin.
          journalState.manifest = manifest
          await journal(root, journalState)
        } else await this.verify(tempArchive)
        await renameWithRetryAsync(tempArchive, finalPath)
        await fsyncDirectory(archiveDir)
        await journal(root, { ...journalState, state: "published", snapshot: finalPath, manifest, updated_at: now() })
        let retention: RetentionReport
        try {
          if (opts.reason === "upgrade-v1") {
            // Upgrade preserves all older archives. Retention needs only sizes,
            // not a second extraction and integrity scan of every old database.
            let kept = 0, bytes = 0
            for (const name of await readdir(archiveDir)) {
              if (!name.endsWith(".ahb")) continue
              const info = await lstat(join(archiveDir, name))
              if (info.isFile()) { kept++; bytes += info.size }
            }
            const cap = this.options.retentionBytes ?? DEFAULT_CAP
            retention = { kept, bytes, cap, excess: Math.max(0, bytes - cap), removed: [], errors: [], quarantined: [] }
          } else retention = await this.rotateLocked()
        }
        catch (error) { retention = { kept: 1, removed: [], bytes: 0, cap: this.options.retentionBytes ?? DEFAULT_CAP, excess: 0, errors: [error instanceof Error ? error.message : String(error)], quarantined: [] } }
        return { id, snapshot_id: id, generation, path: finalPath, download_url: `/api/memory/backups/${id}/download`, bytes: (await stat(finalPath)).size, created_at: createdAt, exported_at: createdAt, includes_credentials: false, compression: manifest.compression, databases: manifest.databases, counts: manifest.counts, retention }
      } catch (error) {
        // Si el archivo ya se publicó, conservar el journal para recuperarlo al reiniciar.
        if (journalState.manifest?.upgrade && existsSync(finalPath)) throw error
        await journal(root, { ...journalState, state: "failed", error: error instanceof Error ? error.message : String(error), updated_at: now() }).catch(() => undefined)
        throw error
      } finally {
        if (ownedCapture(temp, journalState, true)) await rm(temp, { recursive: true }).catch(() => undefined)
      }
    })).catch(error => { throw backupError(error) })
  }

  private async pauseDesktopRecordings(generation: string): Promise<{ release: () => Promise<void>; finalized: string[] }> {
    const directory = this.targets.desktopRecordings
    if (!directory) return { release: async () => {}, finalized: [] }
    await mkdir(directory, { recursive: true, mode: 0o700 })
    const releaseIdle = await acquireFileLock(recordingActivityPath(directory, this.directory), { timeoutMs: 50 })
      .catch(error => {
        if (error instanceof Error && error.message === "snapshot_lock_timeout") return null
        throw error
      })
    if (releaseIdle) {
      try {
        const finalized: string[] = []
        for (const entry of await readdir(directory, { withFileTypes: true })) {
          if (!entry.isDirectory() || !RECORDING_ID.test(entry.name)) continue
          const meta = join(directory, entry.name, "meta.json")
          if (!(await lstat(meta).catch(() => null))?.isFile()) continue
          const data = await readFile(meta, "utf8").then(text => JSON.parse(text)).catch(() => null)
          if (data?.ended_at) finalized.push(entry.name)
        }
        return { finalized: finalized.sort(), release: releaseIdle }
      } catch (error) {
        await releaseIdle()
        throw error
      }
    }
    const captureLock = join(this.backups, `.capture-${generation}.lock`)
    const releaseLock = await acquireFileLock(captureLock)
    const marker = join(directory, `.backup-pause-${generation}`)
    const ack = join(directory, `.backup-paused-${generation}`)
    const removeMarker = async () => {
      const releaseRecordings = await acquireFileLock(recordingsLockPath(directory, this.directory))
      try {
        await rm(marker, { force: true }).catch(() => undefined)
        await rm(ack, { force: true }).catch(() => undefined)
      } finally {
        await releaseRecordings()
      }
    }
    try {
      const owner = lockOwner(captureLock)
      const lockIdentity = lockFileIdentity(captureLock)
      if (!owner || !lockIdentity) throw new Error("desktop_recordings_pause_owner_missing")
      const releaseRecordings = await acquireFileLock(recordingsLockPath(directory, this.directory))
      try {
        await writeFile(marker, JSON.stringify({ pid: process.pid, generation, at: now(), lock: lockIdentity.path, lock_identity: lockIdentity, owner }), { mode: 0o600, flag: "wx" })
      } finally {
        await releaseRecordings()
      }
      const deadline = Date.now() + CUT_TIMEOUT_MS
      while (Date.now() < deadline) {
        if (existsSync(ack)) {
          const data = await readFile(ack, "utf8").then(text => JSON.parse(text) as { generation?: unknown; finalized?: unknown }).catch(() => null)
          if (!data || data.generation !== generation || !Array.isArray(data.finalized) || data.finalized.some(id => typeof id !== "string" || !RECORDING_ID.test(id))) {
            await removeMarker()
            throw new Error("desktop_recordings_pause_invalid")
          }
          return {
            finalized: [...new Set(data.finalized as string[])],
            release: async () => {
              await removeMarker()
              await releaseLock()
            },
          }
        }
        await new Promise(resolve => setTimeout(resolve, 25))
      }
      await removeMarker()
      throw new Error("desktop_recordings_pause_unconfirmed")
    } catch (error) {
      await releaseLock().catch(() => undefined)
      throw error
    }
  }

  private async capture(temp: string, id: string, generation: string, createdAt: string, barrier?: () => Promise<() => Promise<void>>): Promise<SnapshotManifest> {
    const compression = compressionAvailable()
    const payloadPath = join(temp, "payload.bin")
    const payloadHandle = await open(payloadPath, "w", 0o600)
    const payload: PayloadState = { report: this.options.onArchiveProgress, bytes: 0, handle: payloadHandle, offset: 0 }
    const entries: SnapshotEntry[] = []
    const databases: SnapshotDatabase[] = []
    let worker: Worker | undefined
    let timeout: NodeJS.Timeout | undefined
    let cutTimer: NodeJS.Timeout | undefined
    let cutResolve!: () => void, cutReject!: (error: Error) => void
    let doneResolve!: (value: SnapshotWorkerDone) => void, doneReject!: (error: Error) => void
    let exitedResolve!: () => void
    let settled = false
    let cutSettled = false
    const cut = new Promise<void>((resolve, reject) => { cutResolve = resolve; cutReject = reject })
    const done = new Promise<SnapshotWorkerDone>((resolve, reject) => { doneResolve = resolve; doneReject = reject })
    const exited = new Promise<void>(resolve => { exitedResolve = resolve })
    done.catch(() => undefined)
    cut.catch(() => undefined)
    let releaseBarrier = async () => {}
    let releaseRecordings = async () => {}
    try {
      const pause = await this.pauseDesktopRecordings(generation)
      releaseRecordings = pause.release
      releaseBarrier = barrier ? await barrier() : async () => {}
      const workerDatabases = snapshotWorkerSources(this.targets)
      const cutTimeout = this.options.cutTimeoutMs ?? CUT_TIMEOUT_MS
      this.options.onBackupCopy?.(0)
      const startWorker = async () => {
        worker = new Worker(fileURLToPath(new URL("./snapshot-worker.js", import.meta.url)), {
          workerData: { reportCopy: Boolean(this.options.onBackupCopy), targets: this.targets, databases: workerDatabases, temp, deadline: Date.now() + cutTimeout, desktopRecordingIds: pause.finalized } satisfies SnapshotWorkerInput,
        })
        timeout = setTimeout(() => {
          if (settled) return
          const error = new Error("snapshot_backup_timeout")
          cutReject(error); doneReject(error)
          void worker?.terminate()
        }, this.options.backupTimeoutMs ?? BACKUP_TIMEOUT_MS)
        cutTimer = setTimeout(() => {
          if (cutSettled) return
          const error = new Error("snapshot_cut_timeout")
          cutReject(error); doneReject(error)
          void worker?.terminate()
        }, cutTimeout)
        worker.on("message", message => {
          if (message.type === "copy") {
            this.options.onBackupCopy?.(message.bytes)
          } else if (message.type === "cut-complete") {
            cutSettled = true
            if (cutTimer) clearTimeout(cutTimer)
            cutResolve()
          } else if (message.type === "done") {
            settled = true
            if (timeout) clearTimeout(timeout)
            if (cutTimer) clearTimeout(cutTimer)
            doneResolve(message.result)
          } else if (message.type === "error") {
            const error = new Error(message.error)
            cutSettled = true
            if (cutTimer) clearTimeout(cutTimer)
            cutReject(error); doneReject(error)
            void worker?.terminate()
          }
        })
        worker.on("error", error => { cutSettled = true; cutReject(error); doneReject(error) })
        worker.on("exit", code => {
          exitedResolve()
          if (!settled) { const error = new Error(`snapshot_worker_exit:${code}`); cutReject(error); doneReject(error) }
        })
        try { await cut } catch (error) {
          // The originals lock must not be released while the worker can still touch the clones.
          await Promise.race([exited, new Promise(resolve => setTimeout(resolve, 1_000))])
          throw error
        } finally {
          if (cutTimer) clearTimeout(cutTimer)
        }
      }
      // The lock is taken before the worker exists and held until cut-complete (or confirmed exit).
      if (this.options.store) await this.options.store.db.withOriginals(startWorker)
      else await startWorker()
      await releaseBarrier()
      releaseBarrier = async () => {}
      await releaseRecordings()
      releaseRecordings = async () => {}
      const result = await done
      const auxiliary: Record<string, string> = {}
      for (const db of result.databases) {
        if (this.options.upgrade && db.name !== "memory.sqlite") auxiliary[db.name] = await this.sourceHash(db.path)
        sanitizeDatabase(db.path)
        if (db.name === "memory.sqlite") this.options.onInspectCopy?.(db.path)
        const info = inspectDatabase(db.path)
        const entry = await addFile(payload, `databases/${db.name}`, db.path, "database", compression)
        entries.push(entry)
        databases.push({ name: db.name, entry: entry.name, sha256: entry.sha256, bytes: entry.length, raw_sha256: entry.raw_sha256, ...info, journal_mode: db.journal_mode })
      }
      for (const clone of result.clones) {
        for (const file of await listFiles(clone.root)) {
          const name = `${clone.prefix}/${relative(clone.root, file).split(sep).join("/")}`
          entries.push(await addFile(payload, name, file, clone.kind === "original" ? "original" : "recording", compression))
        }
      }
      const memory = databases.find(db => db.name === "memory.sqlite")
      const directories = result.clones.map(clone => clone.prefix) as SnapshotManifest["directories"]
      const unsigned: Omit<SnapshotManifest, "auth"> = {
        format: FORMAT, version: 1, id, generation, created_at: createdAt, app_version: this.options.appVersion ?? "1.0.1",
        sqlite_version: memory?.sqlite_version ?? process.versions.sqlite ?? "unknown", compression, directories,
        entries, databases, counts: memory?.counts ?? {}, total_bytes: payload.offset,
        total_uncompressed: entries.reduce((sum, entry) => sum + entry.raw_bytes, 0),
        ...(result.absent_databases.length ? { absent_databases: result.absent_databases } : {}),
        ...(result.excluded_recordings.length ? { excluded_recordings: result.excluded_recordings } : {}),
      }
      const auth = authKey(this.vault, true)
      if (!auth) throw new Error("snapshot_auth_key_unavailable")
      if (this.options.upgrade) unsigned.upgrade = { ...this.options.upgrade, auxiliary }
      unsigned.signing_key = { source: signingSource(auth.generation), id: auth.generation }
      const manifest: SnapshotManifest = { ...unsigned, auth: { algorithm: "hmac-sha256", value: authenticate(unsigned, auth.key), key_id: auth.generation } }
      const memorySource = result.databases.find(db => db.name === "memory.sqlite")
      if (!memorySource) throw new Error("snapshot_manifest_invalid")
      verifyDatabaseVersionReferences(memorySource.path, new Set(entries.filter(entry => entry.kind === "original").map(entry => entry.name)))
      return manifest
    } finally {
      if (timeout) clearTimeout(timeout)
      if (cutTimer) clearTimeout(cutTimer)
      await releaseBarrier().catch(() => undefined)
      await releaseRecordings().catch(() => undefined)
      await worker?.terminate().catch(() => undefined)
      await payloadHandle.sync().catch(() => undefined)
      await payloadHandle.close().catch(() => undefined)
    }
  }

  private async writeArchive(temp: string, destination: string, manifest: SnapshotManifest): Promise<void> {
    const body = Buffer.from(JSON.stringify(manifest))
    const header = Buffer.alloc(MAGIC.length + 4)
    MAGIC.copy(header, 0)
    header.writeUInt32LE(body.length, MAGIC.length)
    const out = await open(destination, "wx", 0o600)
    try {
      await writeAll(out, header)
      await writeAll(out, body)
      let written = 0
      for await (const chunk of createReadStream(join(temp, "payload.bin"))) {
        await writeAll(out, chunk as Buffer)
        written += (chunk as Buffer).length
        this.options.onTransfer?.("write", written)
      }
      await out.sync()
    } finally { await out.close() }
  }

  async verify(path: string, requireAuth = true): Promise<SnapshotManifest> {
    const handle = await open(path, "r")
    try {
      const info = await handle.stat()
      if (!info.isFile()) throw new Error("snapshot_format_invalid")
      const named = await stat(path)
      if (info.dev !== named.dev || info.ino !== named.ino) throw new Error("snapshot_path_changed")
      const { manifest, dataStart } = await readHeader(path, handle)
      const keys = backupAuthKeys(this.vault, manifest.auth?.key_id)
      const candidates = manifest.auth?.key_id ? keys.filter(item => item.generation === manifest.auth!.key_id) : keys
      const authenticated = candidates.some(item => verifyAuth(manifest, item.key))
      if (requireAuth && !authenticated) throw new Error("snapshot_auth_invalid")
      let offset = 0
      for (const entry of manifest.entries) {
        safeEntryName(entry.name)
        if (!Number.isSafeInteger(entry.offset) || !Number.isSafeInteger(entry.length) || !Number.isSafeInteger(entry.raw_bytes)) throw new Error("snapshot_entry_invalid")
        if (entry.offset !== offset || entry.length < 0 || entry.raw_bytes < 0 || dataStart + offset + entry.length > info.size) throw new Error("snapshot_entry_invalid")
        const hash = createHash("sha256")
        let length = 0
        if (entry.length > 0) {
          for await (const chunk of createReadStream(path, { start: dataStart + entry.offset, end: dataStart + entry.offset + entry.length - 1 })) {
            hash.update(chunk); length += (chunk as Buffer).length
            this.options.onTransfer?.("verify", offset + length)
          }
        }
        if (length !== entry.length || hash.digest("hex") !== entry.sha256) throw new Error("snapshot_entry_hash_mismatch")
        offset += entry.length
      }
      if (dataStart + offset !== info.size) throw new Error("snapshot_trailing_data")
      return manifest
    } finally { await handle.close() }
  }

  private async verifyGood(path: string, checkSpace = false): Promise<SnapshotManifest> {
    const manifest = await this.verify(path, true)
    for (const db of manifest.databases) {
      const entry = manifest.entries.find(item => item.name === db.entry)
      if (!entry) throw new Error("snapshot_manifest_invalid")
      if (checkSpace) await requireBackupSpace(this.directory, [], [], false, BigInt(entry.raw_bytes))
      const name = ".verify-" + randomUUID()
      const work = join(this.backups, name)
      await mkdir(work, { mode: 0o700 })
      const identity = await lstat(work, { bigint: true })
      const owner = { name, pid: process.pid, dev: String(identity.dev), ino: String(identity.ino), birth: String(identity.birthtimeNs) }
      const temp = join(work, "database")
      try {
        await writeFile(join(work, ".owner.json"), JSON.stringify(owner), { flag: "wx", mode: 0o600, flush: true })
        await fsyncDirectory(work)
        await this.extractEntry(path, manifest, entry, temp)
        if (checkSpace) this.options.onInspectCopy?.(temp)
        const info = inspectDatabase(temp)
        if (info.quick_check !== "ok" || info.foreign_key_check !== 0 || !compareCounts(db.counts, info.counts)) throw new Error("snapshot_restore_integrity_failed")
        if (db.name === "memory.sqlite") {
          verifyDatabaseVersionReferences(temp, new Set(manifest.entries.filter(entry => entry.kind === "original").map(entry => entry.name)))
        }
      } finally { removeVerification(work, owner) }
    }
    return manifest
  }

  async list(): Promise<Array<{ id: string; path: string; bytes: number; created_at: string; header_valid: boolean; verified: boolean }>> {
    return this.listVerified()
  }

  private async listVerified(upgrades?: Map<string, SnapshotManifest>) {
    let files: string[]
    try { files = await readdir(this.backups) } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") return []
      throw error
    }
    const result: Array<{ id: string; path: string; bytes: number; created_at: string; header_valid: boolean; verified: boolean }> = []
    for (const name of files) {
      if (!name.endsWith(".ahb")) continue
      const path = join(this.backups, name)
      let headerValid = false, verified = false, id = name.slice(0, -4), createdAt = "", bytes = 0
      try {
        const info = await lstat(path)
        if (!info.isFile()) throw new Error("snapshot_format_invalid")
        bytes = info.size
        const { manifest } = await readHeader(path)
        headerValid = true
        id = manifest.id
        createdAt = manifest.created_at
        const checked = await this.verifyGood(path)
        if (checked.upgrade && checked.id === id && name === id + ".ahb" && info.nlink === 1) upgrades?.set(id, checked)
        verified = true
      } catch { /* header/body/auth/integrity not all valid */ }
      result.push({ id, path, bytes, created_at: createdAt, header_valid: headerValid, verified })
    }
    return result.sort((a, b) => b.created_at.localeCompare(a.created_at))
  }

  async confirmUpdate(id: string) {
    await withSnapshotLock(this.directory, async () => {
      const entry = readJournals(this.directory).find(({ state }) =>
        state.state === "published" && state.reason === "update" && state.backup_id === id)
      if (!entry || !SNAPSHOT_ID.test(id)) throw new Error("update_backup_unknown")
      const path = join(this.backups, id + ".ahb")
      if (!(await lstat(path)).isFile()) throw new Error("update_backup_missing")
      const { manifest } = await readHeader(path)
      if (manifest.id !== id || manifest.generation !== entry.state.generation) throw new Error("update_backup_changed")
      const destination = join(this.backups, confirmedUpdateFile)
      const temp = destination + "." + randomUUID() + ".tmp"
      const handle = await open(temp, "wx", 0o600)
      try {
        await handle.writeFile(JSON.stringify({ version: 1, id, generation: manifest.generation }))
        await handle.sync()
      } finally { await handle.close() }
      await renameWithRetryAsync(temp, destination)
      await fsyncDirectory(this.backups)
    })
  }

  async rotate(): Promise<RetentionReport> {
    return withSnapshotLock(this.directory, () => withSharedDataLocks(this.targets, () => this.rotateLocked()))
  }

  private async rotateLocked(): Promise<RetentionReport> {
    const cap = this.options.retentionBytes ?? DEFAULT_CAP
    const upgrades = new Map<string, SnapshotManifest>()
    const listed = await this.listVerified(upgrades)
    const errors: string[] = [], removed: string[] = []
    const protectedIds = protectedSnapshots(this.directory, this.targets.memoryDb, upgrades)
    const verified = listed.filter(item => item.verified)
    const keep = new Set(verified.slice(0, KEEP).map(item => item.path))
    for (const path of protectedIds) keep.add(path)
    const restoreSnapshots = readJournals(this.directory)
      .filter(({ state }) => (state.state === "restore_prepared" || state.state === "restoring" || state.state === "restore_complete" || state.state === "indeterminate") && state.snapshot)
      .map(({ state }) => state.snapshot!)
    for (const path of restoreSnapshots) keep.add(path)
    const published = new Set(readJournals(this.directory).filter(({ state }) => state.state === "published").map(({ state }) => state.backup_id))
    for (const item of listed) {
      if (!published.has(item.id) || item.path !== join(this.backups, item.id + ".ahb")) keep.add(item.path)
      if (keep.has(item.path)) continue
      if (!item.verified) { errors.push(`No se pudo verificar ${item.id}; se conserva`); continue }
      await rm(item.path, { force: true }).then(() => removed.push(item.id), error => errors.push(`${item.id}: ${error instanceof Error ? error.message : String(error)}`))
    }
    const bytes = verified.filter(item => keep.has(item.path)).reduce((sum, item) => sum + item.bytes, 0)
    const active = readJournals(this.directory).filter(({ state }) => state.state === "restore_prepared" || state.state === "restoring" || state.state === "restore_complete" || state.state === "indeterminate")
    const protectedNames = new Set<string>()
    for (const { state } of active) {
      protectedNames.add(`.restore-${state.generation}`)
      protectedNames.add(`.rollback-${state.generation}`)
      protectedNames.add(`.tmp-${state.generation}`)
      if (state.snapshot) protectedNames.add(state.snapshot.split(sep).at(-1)!)
    }
    const quarantined = await this.quarantineTemps(protectedNames)
    return { kept: keep.size, removed, bytes, cap, excess: Math.max(0, bytes - cap), errors, quarantined }
  }

  /** Quarantines abandoned temporary files. It never purges them automatically. */
  private async quarantineTemps(protectedNames: Set<string>): Promise<string[]> {
    const moved: string[] = []
    if (!existsSync(this.backups)) return moved
    const quarantine = join(this.backups, "quarantine")
    const uid = typeof process.getuid === "function" ? process.getuid() : null
    for (const name of await readdir(this.backups)) {
      if (!(name.endsWith(".tmp") || name.startsWith(".tmp-") || name.startsWith(".verify-") || name.startsWith(".restore-") || name.startsWith(".rollback-")) || name === ".lock") continue
      if (protectedNames.has(name) || name.endsWith(".json.tmp")) continue
      if (verificationName(name)) { removeVerification(join(this.backups, name)); continue }
      const path = join(this.backups, name)
      const info = await lstat(path).catch(() => null)
      if (!info || info.isSymbolicLink()) continue
      if (!info.isFile() && !info.isDirectory()) continue
      if (Date.now() - info.mtimeMs < 24 * 3600_000) continue
      if (uid !== null && info.uid !== uid) continue
      await mkdir(quarantine, { recursive: true, mode: 0o700 })
      const target = join(quarantine, `${Date.now()}-${name}`)
      await renameWithRetryAsync(path, target)
      moved.push(target)
    }
    return moved
  }

  private async extractEntry(snapshot: string, manifest: SnapshotManifest, entry: SnapshotEntry, target: string, stagingRoot?: string): Promise<void> {
    const { dataStart } = await readHeader(snapshot)
    const parts = safeEntryName(entry.name)
    const parent = stagingRoot ? await secureDirectory(stagingRoot, parts.slice(0, -1)) : await secureDirectory(dirname(target), [])
    const destination = stagingRoot ? join(parent, parts.at(-1)!) : target
    const raw = createHash("sha256")
    let bytes = 0
    const out = await open(destination, "wx", 0o600)
    try {
      if (entry.length > 0) {
        for await (const chunk of createReadStream(snapshot, { start: dataStart + entry.offset, end: dataStart + entry.offset + entry.length - 1 }).pipe(decompressor(manifest.compression))) {
          bytes += (chunk as Buffer).length
          if (bytes > entry.raw_bytes || bytes > MAX_ENTRY_BYTES) throw new Error("snapshot_entry_too_large")
          raw.update(chunk)
          await writeAll(out, chunk as Buffer)
          this.options.onTransfer?.("extract", bytes)
        }
      }
      await out.sync()
    } finally { await out.close() }
    if (bytes !== entry.raw_bytes || raw.digest("hex") !== entry.raw_sha256) throw new Error("snapshot_restore_hash_mismatch")
  }

  private async verifyStaged(staging: string, manifest: SnapshotManifest): Promise<void> {
    let total = 0
    const expected = new Set<string>()
    for (const entry of manifest.entries) {
      const parts = safeEntryName(entry.name)
      const path = safeJoin(staging, parts.join("/"))
      const handle = await open(path, "r").catch(() => null)
      if (!handle) throw new Error("snapshot_restore_hash_mismatch")
      try {
        const info = await handle.stat()
        const named = await lstat(path).catch(() => null)
        if (!info.isFile() || !named?.isFile() || named.isSymbolicLink() || info.dev !== named.dev || info.ino !== named.ino) throw new Error("snapshot_restore_hash_mismatch")
        total += entry.raw_bytes
        if (total > MAX_TOTAL_BYTES) throw new Error("snapshot_too_large")
        const raw = createHash("sha256")
        for await (const chunk of handle.createReadStream({ autoClose: false })) raw.update(chunk)
        if (raw.digest("hex") !== entry.raw_sha256) throw new Error("snapshot_restore_hash_mismatch")
        expected.add(entry.name)
      } finally { await handle.close() }
    }
    let found = 0
    const expectedDirectories = new Set<string>(manifest.directories)
    for (const entry of manifest.entries) {
      const parts = safeEntryName(entry.name)
      for (let index = 1; index < parts.length; index++) expectedDirectories.add(parts.slice(0, index).join("/"))
    }
    const walk = async (dir: string): Promise<void> => {
      for (const entry of await readdir(dir, { withFileTypes: true })) {
        const path = join(dir, entry.name)
        if (entry.isSymbolicLink()) throw new Error("snapshot_restore_hash_mismatch")
        if (entry.isDirectory()) {
          const name = relative(staging, path).split(sep).join("/")
          if (!expectedDirectories.has(name)) throw new Error("snapshot_restore_unexpected_entry")
          await walk(path)
        } else if (entry.isFile()) {
          const name = relative(staging, path).split(sep).join("/")
          if (!expected.has(name)) throw new Error("snapshot_restore_unexpected_entry")
          found++
        }
      }
    }
    await walk(staging)
    if (found !== expected.size) throw new Error("snapshot_restore_hash_mismatch")
    for (const db of manifest.databases) {
      const path = safeJoin(staging, db.entry)
      const info = inspectDatabase(path)
      if (info.quick_check !== "ok" || info.foreign_key_check !== 0 || !compareCounts(db.counts, info.counts)) throw new Error("snapshot_restore_integrity_failed")
    }
    verifyVersionReferences(staging, manifest)
  }

  private async stageSnapshotSource(snapshot: string): Promise<{ path: string; temporary: boolean }> {
    const target = resolve(snapshot)
    const root = resolve(this.backups)
    if (target === root || target.startsWith(root + sep)) return { path: target, temporary: false }
    await mkdir(this.backups, { recursive: true, mode: 0o700 })
    const local = join(this.backups, `.restore-source-${randomUUID()}`)
    const source = await open(target, "r")
    try {
      const info = await source.stat()
      if (!info.isFile()) throw new Error("snapshot_format_invalid")
      const out = await open(local, "wx", 0o600)
      try {
        for await (const chunk of source.createReadStream({ autoClose: false })) await writeAll(out, chunk as Buffer)
        await out.sync()
      } finally { await out.close() }
    } catch (error) {
      await rm(local, { force: true }).catch(() => undefined)
      throw error
    } finally { await source.close() }
    return { path: local, temporary: true }
  }

  private async assertDestinationSpace(manifest: SnapshotManifest): Promise<void> {
    const required = new Map<number, { probe: string; bytes: number }>()
    const add = async (target: string | undefined, bytes: number) => {
      if (!target || bytes <= 0) return
      const probe = existsSync(target) ? target : dirname(target)
      const info = await stat(probe)
      const current = required.get(info.dev) ?? { probe, bytes: 0 }
      current.bytes += bytes
      required.set(info.dev, current)
    }
    const databaseTargets: Record<string, string> = { "memory.sqlite": this.targets.memoryDb, "hub.db": this.targets.hubDb, "decisions.sqlite": this.targets.decisionsDb }
    for (const db of manifest.databases) {
      const entry = manifest.entries.find(item => item.name === db.entry)
      await add(databaseTargets[db.name], entry?.raw_bytes ?? 0)
    }
    const directoryTargets: Record<string, string | undefined> = { originals: this.targets.originals, recordings: this.targets.recordings, "desktop-recordings": this.targets.desktopRecordings }
    for (const directory of manifest.directories) {
      const bytes = manifest.entries.filter(entry => entry.name.startsWith(`${directory}/`)).reduce((sum, entry) => sum + entry.raw_bytes, 0)
      await add(directoryTargets[directory], bytes)
    }
    for (const { probe, bytes } of required.values()) {
      const free = await statfs(probe)
      if (free.bavail * free.bsize < bytes) throw new Error("snapshot_insufficient_space")
    }
  }

  /** Verifies, extracts and authenticates a snapshot into staging; activation happens on next startup. */
  /**
   * `precondition` is optional and runs under the data exclusive this method takes, right before anything is
   * written. It throws to refuse. Callers that pass none behave exactly as before.
   */
  async prepareRestore(snapshot: string, options: { allowUnauthenticated?: boolean; expectedId?: string; precondition?: () => void } = {}): Promise<{ restart_required: true; generation: string; staging: string }> {
    return withSnapshotLock(this.directory, async () => {
      // source I/O, authentication and archive hashes happen before any data handle is suspended.
      const source = await this.stageSnapshotSource(snapshot)
      let manifest: SnapshotManifest, authenticated = true
      try {
        try { manifest = await this.verify(source.path) }
        catch (error) {
          if (!(error instanceof Error) || error.message !== "snapshot_auth_invalid" ||
              options.expectedId !== undefined || backupAuthKeys(this.vault).length > 0) throw error
          manifest = await this.verify(source.path, false)
          if (!options.allowUnauthenticated) throw new Error("snapshot_auth_confirmation_required")
          authenticated = false
        }
        if (options.expectedId !== undefined && (!authenticated || manifest.id !== options.expectedId)) throw new Error("snapshot_identity_changed")
      } catch (error) {
        if (source.temporary) await rm(source.path, { force: true }).catch(() => undefined)
        throw error
      }
      let staging: string | undefined
      let published = false
      try {
        return await withExclusiveDataLocks(this.targets, async () => {
          options.precondition?.()
          if (pendingRestore(this.directory)) throw new Error("snapshot_restore_pending")
          const directoryTargets = [this.targets.originals, this.targets.recordings, this.targets.desktopRecordings]
            .filter((path): path is string => typeof path === "string")
          for (const path of directoryTargets) assertReservedLocksFree(path)
          for (const path of directoryTargets) retireReservedLocks(path)
          staging = join(this.backups, `.restore-${manifest.generation}`)
          if (existsSync(staging)) throw new Error("snapshot_restore_pending")
          let journalDurable = false
          try {
            await mkdir(staging, { recursive: true, mode: 0o700 })
            const free = await statfs(staging)
            const current = await this.currentSize()
            const needed = manifest.total_uncompressed + current
            if (manifest.total_uncompressed > MAX_TOTAL_BYTES || free.bavail * free.bsize < needed) throw new Error("snapshot_insufficient_space")
            await this.assertDestinationSpace(manifest)
            for (const directory of manifest.directories) await secureDirectory(staging, [directory])
            let total = 0
            for (const entry of manifest.entries) {
              if (entry.raw_bytes > MAX_ENTRY_BYTES) throw new Error("snapshot_entry_too_large")
              total += entry.raw_bytes
              if (total > MAX_TOTAL_BYTES) throw new Error("snapshot_too_large")
              const parts = safeEntryName(entry.name)
              const target = join(staging, ...parts)
              await this.extractEntry(source.path, manifest, entry, target, staging)
            }
            await this.verifyStaged(staging, manifest)
            await journal(this.directory, {
              generation: manifest.generation, backup_id: manifest.id, state: "restore_prepared", snapshot: source.path, staging,
              targets: this.targets, manifest, authenticated, updated_at: now(),
            })
            journalDurable = true
            // the marker is durable before startup can transform any destination.
            writeRestoreMarkers([this.targets.memoryDb, this.targets.hubDb, this.targets.decisionsDb], journalFile(this.directory, manifest.generation), manifest.generation)
            return { restart_required: true, generation: manifest.generation, staging }
          } catch (error) {
            if (journalDurable || journalPublished(error)) {
              published = true
              throw restoreDurabilityUnknown(error)
            }
            // Pre-publication failure: remove staging and temporary source while
            // the exclusive locks are still held, then let reopen providers.
            if (staging) await rm(staging, { recursive: true, force: true }).catch(() => undefined)
            if (source.temporary) await rm(source.path, { force: true }).catch(() => undefined)
            throw error
          }
        })
      } catch (error) {
        if (!published && source.temporary) await rm(source.path, { force: true }).catch(() => undefined)
        throw error
      }
    })
  }

  private async currentSize(): Promise<number> {
    let total = 0
    for (const path of [this.targets.memoryDb, this.targets.hubDb, this.targets.decisionsDb, this.targets.originals, this.targets.recordings, this.targets.desktopRecordings]) {
      if (!path || !existsSync(path)) continue
      const info = await lstat(path)
      if (info.isFile()) total += info.size
      else for (const file of await listFiles(path)) total += (await stat(file)).size
      if (info.isFile()) for (const suffix of ["-wal", "-shm"]) {
        const sidecar = `${path}${suffix}`
        if (existsSync(sidecar)) total += (await stat(sidecar)).size
      }
    }
    return total
  }
}

function quarantineTargetPath(directory: string, path: string): string {
  const quarantine = join(directory, "backups", "quarantine")
  return join(quarantine, `${Date.now()}-${randomUUID()}-${path.split(sep).at(-1)}`)
}

class LegacyRecordingsLockBusy extends Error {
  constructor(readonly path: string) {
    super("legacy_recordings_lock_busy")
    this.name = "LegacyRecordingsLockBusy"
  }
}

function reservedLockDirectories(root: string): string[] {
  const found: string[] = []
  const walk = (directory: string) => {
    let entries: import("node:fs").Dirent[]
    try { entries = readdirSync(directory, { withFileTypes: true }) } catch { return }
    if (entries.some(entry => isReservedRecordingsLockName(entry.name))) found.push(directory)
    for (const entry of entries) {
      if (entry.isDirectory() && !entry.isSymbolicLink()) walk(join(directory, entry.name))
    }
  }
  try {
    const info = lstatSync(root)
    if (info.isDirectory() && !info.isSymbolicLink()) walk(root)
  } catch { /* absent */ }
  return found
}

/** Probes without creating. A held or unreadable lock database blocks the mutation. */
function reservedLockBusy(directory: string): boolean {
  for (const dir of reservedLockDirectories(directory)) {
    const legacy = legacyRecordingsLockPath(dir)
    if (!existsSync(`${legacy}.sqlite`)) continue
    // The lock is the SQLite sidecar. The owner JSON is only diagnostic and may be copied
    // into private staging trees, so liveness of that copy must not block publication.
    if (probeLockState(legacy, { create: false, owner: false }) !== "free") return true
  }
  return false
}

function assertReservedLocksFree(path: string): void {
  if (reservedLockBusy(path)) throw new LegacyRecordingsLockBusy(path)
}

function retireReservedLocks(path: string): void {
  const directories = reservedLockDirectories(path).sort((a, b) => b.length - a.length)
  for (const directory of directories) {
    for (const name of readdirSync(directory)) {
      if (isReservedRecordingsLockName(name)) rmSync(join(directory, name), { recursive: true, force: true })
    }
    fsyncDirectorySync(directory)
  }
}

/** no tree containing a pre-lock is moved or removed while that lock is live. */
function prepareTreeMutation(path: string): void {
  if (!existsSync(path)) return
  const info = lstatSync(path)
  if (!info.isDirectory() || info.isSymbolicLink()) return
  assertReservedLocksFree(path)
  retireReservedLocks(path)
}

/** one durable publication path for every tree rename. */
function publishDurableTree(source: string, destination: string): void {
  if (!existsSync(source)) throw new Error("restore_saved_missing")
  const sourceInfo = lstatSync(source)
  if (!sourceInfo.isDirectory() || sourceInfo.isSymbolicLink()) throw new Error("restore_saved_invalid")
  assertReservedLocksFree(source)
  if (existsSync(destination)) assertReservedLocksFree(destination)
  retireReservedLocks(source)
  if (existsSync(destination)) retireReservedLocks(destination)
  fsyncTree(source)
  mkdirSync(dirname(destination), { recursive: true, mode: 0o700 })
  renameWithRetrySync(source, destination)
  fsyncDirectorySync(dirname(source))
  fsyncDirectorySync(dirname(destination))
}

function quarantineMoveSync(directory: string, path: string, target = quarantineTargetPath(directory, path)): string {
  const quarantine = join(directory, "backups", "quarantine")
  prepareTreeMutation(path)
  mkdirSync(quarantine, { recursive: true, mode: 0o700 })
  renameWithRetrySync(path, target)
  fsyncDirectorySync(dirname(path))
  fsyncDirectorySync(quarantine)
  return target
}

// restore warnings live outside the journal so deleting a terminal journal cannot lose them.
interface RestoreDiagnostics {
  version: 1
  warnings: SnapshotRestoreWarning[]
}

function restoreDiagnosticsFile(directory: string): string {
  return join(directory, "backups", "restore-diagnostics.json")
}

function readRestoreDiagnostics(directory: string): SnapshotRestoreWarning[] {
  const path = restoreDiagnosticsFile(directory)
  let parsed: unknown
  try { parsed = JSON.parse(readFileSync(path, "utf8")) } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return []
    throw new Error("restore_diagnostics_invalid")
  }
  const warnings = (parsed as Partial<RestoreDiagnostics> | null)?.warnings
  if (!Array.isArray(warnings)) throw new Error("restore_diagnostics_invalid")
  return warnings.filter((warning): warning is SnapshotRestoreWarning => !!warning && typeof warning === "object")
}

function writeRestoreDiagnostics(directory: string, warnings: SnapshotRestoreWarning[]): void {
  const dir = join(directory, "backups")
  mkdirSync(dir, { recursive: true, mode: 0o700 })
  const path = restoreDiagnosticsFile(directory)
  const temp = `${path}.${process.pid}.${restoreTempNonce()}.tmp`
  const body: RestoreDiagnostics = { version: 1, warnings }
  const fd = openSync(temp, "wx", 0o600)
  try { writeFileSync(fd, JSON.stringify(body)); fsyncSync(fd) } finally { closeSync(fd) }
  renameWithRetrySync(temp, path)
  fsyncDirectorySync(dir)
  restoreDiagnosticsState(directory).lastGood = warnings
}

// restore diagnostics writes are serialized by a dedicated
// file lock, never the data lock. Reads use the atomically published file, so
// they never wait for a writer. The lock name must not start with ".restore-":
// restore scans treat that prefix as orphan debris.
const RESTORE_DIAGNOSTICS_LOCK = "restore-diagnostics.lock"
const RESTORE_DIAGNOSTICS_LOCK_TIMEOUT_MS = 2_000
const RESTORE_DIAGNOSTICS_RECOVERY_WAIT_BUDGET_MS = 10_000
const RESTORE_DIAGNOSTICS_READ_RETRIES = 3
const RESTORE_DIAGNOSTICS_READ_RETRY_MS = 20

type RestoreDiagnosticsWriteStatus = "published" | "already_present" | "busy"
type RestoreDiagnosticsWriteResult =
  | { status: "published" | "already_present"; warning: SnapshotRestoreWarning }
  | { status: "busy" }

export class RestoreDiagnosticsBusyError extends Error {
  readonly code = "restore_diagnostics_busy"
  readonly statusCode = 503
  readonly retryAfter = 1
  constructor() {
    super("restore_diagnostics_busy")
    this.name = "RestoreDiagnosticsBusyError"
  }
}

interface RestoreDiagnosticsState {
  depth: number
  lastGood: SnapshotRestoreWarning[] | null
}

const restoreDiagnosticsStates = new Map<string, RestoreDiagnosticsState>()
let restoreDiagnosticsRecoveryActive = false
let restoreDiagnosticsRecoveryWaitMs = 0

function restoreDiagnosticsScope(directory: string): string {
  try { return realpathSync(directory) } catch { return resolve(directory) }
}

function restoreDiagnosticsState(directory: string): RestoreDiagnosticsState {
  const key = restoreDiagnosticsScope(directory)
  let state = restoreDiagnosticsStates.get(key)
  if (!state) {
    state = { depth: 0, lastGood: null }
    restoreDiagnosticsStates.set(key, state)
  }
  return state
}

function isRestoreDiagnosticsBusy(error: unknown): boolean {
  return error instanceof RestoreDiagnosticsBusyError
    || (typeof error === "object" && error !== null && (error as { code?: unknown }).code === "restore_diagnostics_busy")
}

function pauseSync(ms: number): void {
  if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms)
}

function restoreDiagnosticsLockBudgetMs(): number {
  if (!restoreDiagnosticsRecoveryActive) return RESTORE_DIAGNOSTICS_LOCK_TIMEOUT_MS
  return Math.max(0, Math.min(
    RESTORE_DIAGNOSTICS_LOCK_TIMEOUT_MS,
    RESTORE_DIAGNOSTICS_RECOVERY_WAIT_BUDGET_MS - restoreDiagnosticsRecoveryWaitMs,
  ))
}

// Retries with backoff. During recovery the cumulative wait is capped so several
// timed-out writes cannot add up to a 16 s startup.
function acquireRestoreDiagnosticsLock(directory: string): () => void {
  const budget = restoreDiagnosticsLockBudgetMs()
  if (budget <= 0) throw new RestoreDiagnosticsBusyError()
  const started = Date.now()
  const deadline = started + budget
  let delay = 10
  try {
    for (;;) {
      const remaining = deadline - Date.now()
      if (remaining <= 0) break
      try {
        return acquireFileLockSync(join(directory, "backups", RESTORE_DIAGNOSTICS_LOCK), {
          timeoutMs: Math.max(1, Math.min(50, remaining)),
          retryMs: 5,
        })
      } catch (error) {
        if (!(error instanceof Error) || error.message !== "snapshot_lock_timeout") throw error
        const left = deadline - Date.now()
        if (left <= 0) break
        pauseSync(Math.min(delay, left))
        delay = Math.min(delay * 2, 200)
      }
    }
  } finally {
    if (restoreDiagnosticsRecoveryActive) restoreDiagnosticsRecoveryWaitMs += Date.now() - started
  }
  throw new RestoreDiagnosticsBusyError()
}

function withRestoreDiagnosticsLock<T>(directory: string, action: () => T): T {
  const state = restoreDiagnosticsState(directory)
  if (state.depth > 0) {
    try {
      hubLog(directory).event("backup", "restore_diagnostics_reentrant", {})
    } catch { /* diagnostics are best effort */ }
    const error = new Error("restore_diagnostics_reentrant") as Error & { code?: string }
    error.code = "restore_diagnostics_reentrant"
    throw error
  }
  let release: (() => void) | null = null
  try {
    release = acquireRestoreDiagnosticsLock(directory)
  } catch (error) {
    if (isRestoreDiagnosticsBusy(error)) {
      try {
        hubLog(directory).event("backup", "restore_diagnostics_lock_timeout", {
          error: error instanceof Error ? error.message : String(error),
        })
      } catch { /* diagnostics are best effort */ }
    }
    throw error
  }
  state.depth += 1
  try { return action() } finally {
    state.depth -= 1
    release()
  }
}

function updateRestoreDiagnostics(directory: string, mutate: (warnings: SnapshotRestoreWarning[]) => SnapshotRestoreWarning[] | null): RestoreDiagnosticsWriteStatus {
  try {
    return withRestoreDiagnosticsLock(directory, () => {
      const warnings = mutate(loadRestoreWarnings(directory))
      if (!warnings) return "already_present"
      writeRestoreDiagnostics(directory, warnings)
      return "published"
    })
  } catch (error) {
    if (isRestoreDiagnosticsBusy(error)) return "busy"
    throw error
  }
}

// Reads never take the diagnostics lock: writers publish by atomic rename, so a
// reader sees a complete old or new version. A short retry covers Windows
// replace semantics; the last good in-memory copy is the final fallback.
function readRestoreWarningsPublished(directory: string): SnapshotRestoreWarning[] {
  const state = restoreDiagnosticsState(directory)
  let failure: unknown = null
  for (let attempt = 0; attempt < RESTORE_DIAGNOSTICS_READ_RETRIES; attempt++) {
    try {
      const warnings = readRestoreDiagnostics(directory)
      state.lastGood = warnings
      return mergeRestoreWarnings(warnings, [])
    } catch (error) {
      failure = error
      if (attempt + 1 < RESTORE_DIAGNOSTICS_READ_RETRIES) pauseSync(RESTORE_DIAGNOSTICS_READ_RETRY_MS)
    }
  }
  if (state.lastGood !== null) return mergeRestoreWarnings(state.lastGood, [])
  throw failure
}

const RESTORE_WARNING_TTL_MS = 30 * 24 * 60 * 60 * 1000

function restoreWarningIdentity(warning: SnapshotRestoreWarning): string {
  if (warning.code === "restore_sidecar_quarantined" && warning.generation && warning.source && warning.sha256) {
    return createHash("sha256").update(`restore-sidecar\u0000${warning.generation}\u0000${warning.source}\u0000${warning.sha256}`).digest("hex")
  }
  if (typeof warning.id === "string" && warning.id) return warning.id
  return createHash("sha256").update(restoreWarningKey(warning)).digest("hex")
}

function normalizeRestoreWarning(warning: SnapshotRestoreWarning): SnapshotRestoreWarning {
  const { delivered_to: _legacyDeliveredTo, ...rest } = warning as SnapshotRestoreWarning & { delivered_to?: unknown }
  const id = restoreWarningIdentity(warning)
  const fallback = warning.updated_at || new Date().toISOString()
  const parsedCreated = typeof warning.created_at === "string" ? Date.parse(warning.created_at) : NaN
  const created_at = Number.isFinite(parsedCreated) ? warning.created_at! : fallback
  return {
    ...rest,
    id,
    created_at,
    ...(typeof warning.acknowledged_at === "string" ? { acknowledged_at: warning.acknowledged_at } : {}),
    ...(typeof warning.logged_at === "string" ? { logged_at: warning.logged_at } : {}),
  }
}

function warningStatusRank(status: SnapshotRestoreWarning["status"]): number {
  if (status === "completed") return 4
  if (status === "invalid") return 3
  if (status === "missing") return 2
  if (status === "blocked") return 1
  return 0
}

function earliestTimestamp(...values: Array<string | undefined>): string | undefined {
  const valid = values.filter((value): value is string => typeof value === "string" && Number.isFinite(Date.parse(value)))
  return valid.sort((a, b) => Date.parse(a) - Date.parse(b))[0]
}

function mergeRestoreWarning(previous: SnapshotRestoreWarning, incoming: SnapshotRestoreWarning): SnapshotRestoreWarning {
  const previousRank = warningStatusRank(previous.status)
  const incomingRank = warningStatusRank(incoming.status)
  const merged: SnapshotRestoreWarning = previousRank > incomingRank ? { ...incoming, ...previous } : { ...previous, ...incoming }
  if (previousRank > incomingRank) merged.status = previous.status
  else merged.status = incoming.status
  const created = earliestTimestamp(previous.created_at, incoming.created_at)
  if (created) merged.created_at = created
  const acknowledged = earliestTimestamp(previous.acknowledged_at, incoming.acknowledged_at)
  if (acknowledged) merged.acknowledged_at = acknowledged
  else delete merged.acknowledged_at
  const logged = earliestTimestamp(previous.logged_at, incoming.logged_at)
  if (logged) merged.logged_at = logged
  else delete merged.logged_at
  return merged
}

function mergeRestoreWarnings(existing: SnapshotRestoreWarning[], incoming: SnapshotRestoreWarning[]): SnapshotRestoreWarning[] {
  const merged = new Map<string, SnapshotRestoreWarning>()
  for (const warning of existing) {
    const normalized = normalizeRestoreWarning(warning)
    const previous = merged.get(normalized.id!)
    merged.set(normalized.id!, previous ? mergeRestoreWarning(previous, normalized) : normalized)
  }
  for (const warning of incoming) {
    const normalized = normalizeRestoreWarning(warning)
    const previous = merged.get(normalized.id!)
    merged.set(normalized.id!, previous ? mergeRestoreWarning(previous, normalized) : normalized)
  }
  return [...merged.values()]
}

function loadRestoreWarnings(directory: string): SnapshotRestoreWarning[] {
  const warnings = readRestoreDiagnostics(directory)
  restoreDiagnosticsState(directory).lastGood = warnings
  return mergeRestoreWarnings(warnings, [])
}

function sameRestoreWarnings(a: readonly SnapshotRestoreWarning[], b: readonly SnapshotRestoreWarning[]): boolean {
  return JSON.stringify(a) === JSON.stringify(b)
}

function upsertRestoreDiagnosticWarning(directory: string, warning: SnapshotRestoreWarning): RestoreDiagnosticsWriteResult {
  const normalized = normalizeRestoreWarning(warning)
  let durable: SnapshotRestoreWarning | undefined
  let status: RestoreDiagnosticsWriteStatus
  try {
    status = withRestoreDiagnosticsLock(directory, () => {
      const current = loadRestoreWarnings(directory)
      const warnings = mergeRestoreWarnings(current, [normalized])
      durable = warnings.find(item => item.id === normalized.id) ?? normalized
      if (sameRestoreWarnings(current, warnings)) return "already_present"
      writeRestoreDiagnostics(directory, warnings)
      return "published"
    })
  } catch (error) {
    if (!isRestoreDiagnosticsBusy(error)) throw error
    status = "busy"
  }
  return status === "busy" ? { status } : { status, warning: durable! }
}

function requireRestoreDiagnosticsWrite(result: RestoreDiagnosticsWriteResult): SnapshotRestoreWarning {
  if (result.status === "busy") throw new RestoreDiagnosticsBusyError()
  return result.warning
}

/** journal warnings are imported once per id and never re-added. */
function importRestoreWarningOnce(directory: string, warning: SnapshotRestoreWarning): RestoreDiagnosticsWriteStatus {
  const normalized = normalizeRestoreWarning(warning)
  return updateRestoreDiagnostics(directory, warnings => {
    if (warnings.some(item => item.id === normalized.id)) return null
    return mergeRestoreWarnings(warnings, [normalized])
  })
}

function restoreWarningVisible(warning: SnapshotRestoreWarning, at = Date.now()): boolean {
  if (warning.acknowledged_at) return false
  const created = Date.parse(warning.created_at ?? warning.updated_at)
  return !Number.isFinite(created) || at - created < RESTORE_WARNING_TTL_MS
}

function pendingRestoreWarnings(directory: string, _consumer?: string): SnapshotRestoreWarning[] {
  return readRestoreWarningsPublished(directory).filter(warning => restoreWarningVisible(warning))
}

// only a durable pending intent is real recovery work. Visible warnings
// are diagnostics output and must not force the exclusive recovery path.
function hasPendingRestoreIntents(directory: string): boolean {
  return readRestoreWarningsPublished(directory).some(warning => warning.status === "intent")
}

export function visibleRestoreWarnings(directory: string): SnapshotRestoreWarning[] {
  return pendingRestoreWarnings(directory)
}

export function markRestoreWarningsLogged(directory: string, ids: readonly string[]): void {
  if (!ids.length) return
  const wanted = new Set(ids)
  updateRestoreDiagnostics(directory, warnings => {
    let changed = false
    for (const warning of warnings) {
      if (!wanted.has(warning.id!) || warning.logged_at) continue
      warning.logged_at = new Date().toISOString()
      changed = true
    }
    return changed ? warnings : null
  })
}

export function acknowledgeRestoreWarnings(directory: string, ids: readonly string[]): { acknowledged: string[]; already_acknowledged: string[] } {
  if (!ids.length) return { acknowledged: [], already_acknowledged: [] }
  const wanted = new Set(ids)
  const acknowledged: string[] = []
  const alreadyAcknowledged: string[] = []
  withRestoreDiagnosticsLock(directory, () => {
    const warnings = loadRestoreWarnings(directory)
    let changed = false
    for (const warning of warnings) {
      if (!wanted.has(warning.id!)) continue
      if (warning.acknowledged_at) {
        alreadyAcknowledged.push(warning.id!)
        continue
      }
      warning.acknowledged_at = new Date().toISOString()
      acknowledged.push(warning.id!)
      changed = true
    }
    if (changed) writeRestoreDiagnostics(directory, warnings)
  })
  return { acknowledged, already_acknowledged: alreadyAcknowledged }
}

function uniqueLockTargets(files: readonly string[]): string[] {
  const byLock = new Map<string, string>()
  for (const file of files) {
    const lock = dataLockPaths([file])[0] ?? resolve(file)
    if (!byLock.has(lock)) byLock.set(lock, file)
  }
  return [...byLock.values()]
}

function recoveryLockFiles(directory: string, options: SnapshotOptions): string[] {
  const configured = targets(directory, options.hubDatabase, options.desktopRecordings)
  const files = dataLockFiles(configured)
  for (const { state } of readJournals(directory)) {
    if (!state.targets) continue
    for (const file of [state.targets.memoryDb, state.targets.hubDb, state.targets.decisionsDb]) {
      if (typeof file === "string") files.push(file)
    }
  }
  return uniqueLockTargets(files)
}

function withRecoveryLocksSync<T>(files: readonly string[], action: () => T): T {
  const lockFiles = uniqueLockTargets(files)
  const owners = dataLockPaths(lockFiles).map(path => lockOwner(path)).filter(owner => owner !== null)
  const detail = owners.length ? `;owners=${owners.map(owner => owner!.pid).join(",")}` : ""
  let release: (() => void) | null = null
  try {
    // Recovery may close restore_complete/closed journals and remove their artifacts;
    // it must therefore hold the same exclusive admission gate as an open.
    release = acquireFileLocksSync(lockFiles)
  } catch (error) {
    const destination = (error as { lockPath?: unknown })?.lockPath
    const where = typeof destination === "string" ? `;destination=${destination}` : ""
    throw wrapRestoreError(error, `restore_pending:${error instanceof Error ? error.message : String(error)}${where}${detail}`)
  }
  let result: T | undefined
  let failure: unknown = null
  try { result = action() } catch (error) { failure = error }
  try { release() } catch (error) { failure ??= error }
  if (isRestoreDiagnosticsBusy(failure)) throw failure
  if (failure) throw wrapRestoreError(failure, `${failure instanceof Error ? failure.message : String(failure)}${detail}`)
  return result as T
}

/** Read-only triage under shared locks. A truly empty startup must not wait for exclusive access. */
function processAlive(pid: number): boolean {
  if (!Number.isSafeInteger(pid) || pid <= 0) return true
  try { process.kill(pid, 0); return true } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH"
  }
}

const TEMP_NONCE_PATTERN = String.raw`(?:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]+)`
const JOURNAL_TEMP_PATTERN = new RegExp(`^journal(?:-[0-9a-f-]+)?\\.json\\.(\\d+)\\.(${TEMP_NONCE_PATTERN})\\.tmp$`)
const DIAGNOSTICS_TEMP_PATTERN = new RegExp(`^restore-diagnostics\\.json\\.(\\d+)\\.(${TEMP_NONCE_PATTERN})\\.tmp$`)

function markerTempPattern(file: string): RegExp {
  const marker = restoreMarkerPathForFile(file)
  const escaped = basename(marker).replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
  return new RegExp(`^${escaped}\\.(\\d+)\\.(${TEMP_NONCE_PATTERN})\\.tmp$`)
}

function staleRestoreTemp(directory: string, pattern: RegExp): boolean {
  try {
    return readdirSync(directory).some(name => {
      const match = pattern.exec(name)
      if (!match) return false
      const pid = Number(match[1])
      if (!Number.isSafeInteger(pid) || pid <= 0 || pid === process.pid) return false
      if (isCurrentRestoreTempNonce(match[2]!)) return false
      return !processAlive(pid)
    })
  } catch { return false }
}

function cleanupStaleRestoreTemps(directory: string, lockFiles: readonly string[]): void {
  const locations = new Map<string, RegExp[]>()
  const add = (dir: string, pattern: RegExp) => {
    const patterns = locations.get(dir) ?? []
    patterns.push(pattern)
    locations.set(dir, patterns)
  }
  add(join(directory, "backups"), JOURNAL_TEMP_PATTERN)
  for (const file of lockFiles) {
    const marker = restoreMarkerPathForFile(file)
    add(dirname(marker), markerTempPattern(file))
  }
  for (const [dir, patterns] of locations) {
    let names: string[]
    try { names = readdirSync(dir) } catch { continue }
    for (const name of names) {
      const match = patterns.map(pattern => pattern.exec(name)).find(Boolean)
      if (!match) continue
      const pid = Number(match[1])
      if (!Number.isSafeInteger(pid) || pid <= 0 || pid === process.pid) continue
      if (isCurrentRestoreTempNonce(match[2]!)) continue
      if (processAlive(pid)) continue
      try { removeDurableSync(join(dir, name)) } catch { /* a live or racing temp is left alone */ }
    }
  }
}

/** diagnostics temporaries are cleaned only under the diagnostics lock. */
function cleanupRestoreDiagnosticsTemps(directory: string): void {
  const backups = join(directory, "backups")
  if (!staleRestoreTemp(backups, DIAGNOSTICS_TEMP_PATTERN)) return
  try {
    withRestoreDiagnosticsLock(directory, () => {
      let names: string[]
      try { names = readdirSync(backups) } catch { return }
      for (const name of names) {
        const match = DIAGNOSTICS_TEMP_PATTERN.exec(name)
        if (!match) continue
        const pid = Number(match[1])
        if (!Number.isSafeInteger(pid) || pid <= 0 || pid === process.pid) continue
        if (isCurrentRestoreTempNonce(match[2]!)) continue
        if (processAlive(pid)) continue
        try { removeDurableSync(join(backups, name)) } catch { /* a live or racing temp is left alone */ }
      }
    })
  } catch (error) {
    // diagnostics cleanup never forces the data-exclusive path. A busy
    // diagnostics lock leaves the temp for the next startup.
    if (!isRestoreDiagnosticsBusy(error)) throw error
  }
}

function recoveryNeeded(directory: string, options: SnapshotOptions, recoveryFiles?: readonly string[]): boolean {
  const backups = join(directory, "backups")
  const names = existsSync(backups) ? readdirSync(backups) : []
  const journals = readJournals(directory)
  for (const { state } of journals) {
    const generation = state.generation
    if (state.state === "restore_complete" || state.state === "closed" || state.state === "final_prepared" || state.state === "restore_prepared" || state.state === "restoring" || state.state === "indeterminate" || state.state === "preparing") return true
    if (state.state === "published" && existsSync(join(backups, `.tmp-${generation}`))) return true
    if ((state.state === "failed" || state.state === "rolled_back") && (existsSync(join(backups, `.restore-${generation}`)) || existsSync(join(backups, `.rollback-${generation}`)))) return true
  }
  if (names.some(name => verificationName(name) || /^\.(tmp|restore|rollback|final)-/.test(name) || name.startsWith(".restore-source-"))) return true
  if (staleRestoreTemp(backups, JOURNAL_TEMP_PATTERN)) return true
  const lockTargets = targets(directory, options.hubDatabase, options.desktopRecordings)
  const lockFiles = recoveryFiles ?? dataLockFiles(lockTargets)
  if (lockFiles.some(file => existsSync(restoreMarkerPathForFile(file)))) return true
  for (const file of lockFiles) {
    if (staleRestoreTemp(dirname(restoreMarkerPathForFile(file)), markerTempPattern(file))) return true
  }
  if (options.desktopRecordings && existsSync(options.desktopRecordings)
    && readdirSync(options.desktopRecordings).some(name => /^\.backup-pause-/.test(name) || isReservedRecordingsLockName(name))) return true
  // visible warnings are not recovery work; only a durable pending intent is.
  if (hasPendingRestoreIntents(directory)) return true
  return false
}

function recoverLegacyLockBusy(directory: string, _options: SnapshotOptions, error: LegacyRecordingsLockBusy): SnapshotRecoveryResult {
  const restorable = new Set(["restore_prepared", "restoring", "final_prepared", "restore_complete", "closed", "indeterminate"])
  const entry = readJournals(directory).find(item => restorable.has(item.state.state))
  const generation = entry?.state.generation ?? "unknown"
  const id = createHash("sha256").update(`legacy_recordings_lock_busy\u0000${generation}\u0000${error.path}`).digest("hex")
  const warning: SnapshotRestoreWarning = {
    id,
    code: "legacy_recordings_lock_busy",
    ...(entry ? { generation: entry.state.generation } : {}),
    path: error.path,
    message: "legacy_recordings_lock_busy",
    status: "blocked",
    updated_at: now(),
  }
  if (entry) {
    const next: SnapshotJournal = {
      ...entry.state,
      error: "legacy_recordings_lock_busy",
      updated_at: now(),
      restore_warnings: [...(entry.state.restore_warnings ?? [])],
    }
    upsertRestoreWarning(directory, next, warning)
    journalSync(directory, next)
  } else {
    const result = upsertRestoreDiagnosticWarning(directory, warning)
    if (result.status === "busy") throw new RestoreDiagnosticsBusyError()
  }
  const warnings = pendingRestoreWarnings(directory)
  return {
    action: "none",
    error: "legacy_recordings_lock_busy",
    ...(warnings.length ? { warnings } : {}),
  }
}

function recoverSnapshotsAtStartupWithLock(directory: string, vault: Vault, options: SnapshotOptions, recoveryFiles: readonly string[]): SnapshotRecoveryResult {
  try {
    return recoverSnapshotsAtStartupLocked(directory, vault, options, recoveryFiles)
  } catch (error) {
    if (error instanceof LegacyRecordingsLockBusy) return recoverLegacyLockBusy(directory, options, error)
    throw error
  }
}

/**
 * cheap startup triage. False only when recoveryNeeded and the
 * diagnostics cleanup would both find nothing to do, so a hot start skips the
 * snapshot lock and all diagnostics reads.
 */
export function snapshotRecoveryPending(directory: string, options: SnapshotOptions = {}): boolean {
  const backups = join(directory, "backups")
  let names: string[] = []
  try { names = readdirSync(backups) } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
  }
  if (names.some(name => name === "journal.json" || /^journal-[0-9a-f-]+\.json$/.test(name))) return true
  if (names.some(name => verificationName(name) || /^\.(tmp|restore|rollback|final)-/.test(name) || name.startsWith(".restore-source-"))) return true
  if (names.includes("restore-diagnostics.json")) return true
  if (staleRestoreTemp(backups, JOURNAL_TEMP_PATTERN)) return true
  if (staleRestoreTemp(backups, DIAGNOSTICS_TEMP_PATTERN)) return true
  const lockFiles = dataLockFiles(targets(directory, options.hubDatabase, options.desktopRecordings))
  if (dataLockPaths(lockFiles).some(path => dataAdmissionForLockPath(path) === "closed-pending")) return true
  for (const file of lockFiles) {
    const marker = restoreMarkerPathForFile(file)
    if (existsSync(marker)) return true
    if (staleRestoreTemp(dirname(marker), markerTempPattern(file))) return true
  }
  if (options.desktopRecordings && existsSync(options.desktopRecordings)
    && readdirSync(options.desktopRecordings).some(name => /^\.backup-pause-/.test(name) || isReservedRecordingsLockName(name))) return true
  return false
}

/** Startup recovery: discards interrupted captures and completes or rolls back a staged restore before services open. */
export function recoverSnapshotsAtStartup(directory: string, vault: Vault, options: SnapshotOptions = {}): SnapshotRecoveryResult {
  if (!snapshotRecoveryPending(directory, options)) return { action: "none" }
  const previousActive = restoreDiagnosticsRecoveryActive
  const previousWait = restoreDiagnosticsRecoveryWaitMs
  restoreDiagnosticsRecoveryActive = true
  restoreDiagnosticsRecoveryWaitMs = 0
  try {
    const lockTargets = targets(directory, options.hubDatabase, options.desktopRecordings)
    // diagnostics temps are cleaned with the diagnostics lock only and
    // never force the data-exclusive recovery path.
    cleanupRestoreDiagnosticsTemps(directory)
    return withSnapshotLockSync(directory, () => {
      const lockPaths = dataLockPaths(dataLockFiles(lockTargets))
      const closedPending = lockPaths.some(path => dataAdmissionForLockPath(path) === "closed-pending")
      // the journal can name destinations outside the current configuration.
      // Resolve the complete union before any marker is written.
      const recoveryFiles = recoveryLockFiles(directory, options)
      if (closedPending) {
        return withRecoveryLocksSync(recoveryFiles, () => recoverSnapshotsAtStartupWithLock(directory, vault, options, recoveryFiles))
      }
      const release = acquireSharedLocksSync(dataLockFiles(lockTargets))
      let needed = false
      try { needed = recoveryNeeded(directory, options, recoveryFiles) } finally { release() }
      if (!needed) {
        // no recovery work; still surface visible warnings, but never take
        // the database exclusive path just to read diagnostics.
        const warnings = pendingRestoreWarnings(directory)
        return { action: "none", ...(warnings.length ? { warnings } : {}) }
      }
      return withRecoveryLocksSync(recoveryFiles, () => recoverSnapshotsAtStartupWithLock(directory, vault, options, recoveryFiles))
    })
  } finally {
    restoreDiagnosticsRecoveryActive = previousActive
    restoreDiagnosticsRecoveryWaitMs = previousWait
  }
}

function recoverSnapshotsAtStartupLocked(directory: string, vault: Vault, options: SnapshotOptions = {}, recoveryFiles: readonly string[] = []): SnapshotRecoveryResult {
  cleanupStaleRestoreTemps(directory, recoveryFiles.length ? recoveryFiles : dataLockFiles(targets(directory, options.hubDatabase, options.desktopRecordings)))
  const pendingReason = restorePendingReason(directory)
  if (pendingReason === "restore_orphan_rollback" || pendingReason === "restore_pending" || pendingReason === "restore_final_pending" || pendingReason === "journal_invalid") {
    throw new Error(`snapshot_restore_pending:${pendingReason}`)
  }
  sweepOrphanPauses(options.desktopRecordings, directory)
  const journals = readJournals(directory)
  // detect a live pre-lock before any recovery step moves data.
  const preflight = new Set<string>()
  for (const { state } of journals) {
    if (state.targets) {
      for (const path of [state.targets.originals, state.targets.recordings, state.targets.desktopRecordings]) {
        if (typeof path === "string") preflight.add(path)
      }
    }
    for (const prefix of [".restore", ".rollback", ".final"]) preflight.add(join(directory, "backups", `${prefix}-${state.generation}`))
  }
  for (const path of preflight) assertReservedLocksFree(path)
  for (const entry of journals) {
    if (completePendingRestoreWarnings(directory, entry.state)) journalSync(directory, entry.state)
  }
  // A diagnostics file can outlive its journal; finish any intent it still carries.
  completePendingRestoreWarnings(directory, { generation: "", backup_id: "", state: "restoring", updated_at: now() })
  const recoveryResult = (action: SnapshotRecoveryResult["action"]): SnapshotRecoveryResult => {
    const list = pendingRestoreWarnings(directory)
    return { action, ...(list.length ? { warnings: list } : {}) }
  }
  for (const entry of journals) {
    const state = entry.state
    if (state.state !== "restore_prepared" && state.state !== "restoring" && state.state !== "final_prepared" && state.state !== "indeterminate") continue
    if (!state.targets) continue
    writeRestoreMarkers([state.targets.memoryDb, state.targets.hubDb, state.targets.decisionsDb], entry.path, state.generation)
  }
  const blocked = journals.find(entry => entry.state.state === "indeterminate")
  if (blocked) {
    const reason = blocked.state.error ?? "unknown"
    throw restoreFailure(reason.split(":", 1)[0] || "snapshot_restore_indeterminate", `snapshot_restore_indeterminate:${reason}`)
  }
  const expectedTargets = targets(directory, options.hubDatabase, options.desktopRecordings)
  const restores = journals.filter(entry => entry.state.state === "restore_prepared" || entry.state.state === "restoring" || entry.state.state === "final_prepared")
  const pendingRestores = restores
  if (pendingRestores.length > 1) throw new Error("snapshot_restore_pending")
  let changed = false
  for (const entry of journals) {
    const state = entry.state
    const temp = join(directory, "backups", `.tmp-${state.generation}`)
    const staging = join(directory, "backups", `.restore-${state.generation}`)
    if (["preparing", "failed", "published"].includes(state.state) && ownedCapture(temp, state)) {
      removeDurableSync(temp, true)
      changed = true
    }
    if (state.state === "preparing") {
      const plannedSnapshot = plannedCaptureSnapshot(directory, state)
      if (existsSync(temp)) { quarantineMoveSync(directory, temp); changed = true }
      if (state.reason === "upgrade-v1" && state.manifest?.upgrade && state.manifest.id === state.backup_id &&
          state.manifest.generation === state.generation && plannedSnapshot && existsSync(plannedSnapshot)) {
        // A retry must authenticate and inspect the archive again before using it.
        journalSync(directory, { ...state, state: "published", updated_at: now() })
        changed = true
        continue
      }
      if (plannedSnapshot && existsSync(plannedSnapshot)) { quarantineMoveSync(directory, plannedSnapshot); changed = true }
      journalSync(directory, { ...state, state: "failed", error: "capture_interrupted", updated_at: now() })
    } else if (state.state === "published") {
      if (existsSync(temp)) { quarantineMoveSync(directory, temp); changed = true }
    } else if (state.state === "restore_complete" || state.state === "closed") {
      try {
        // Terminal journals never re-trust the public path: if the image was
        // substituted after publication, the pending identity still rejects it.
        finalizeTerminalJournal(directory, state)
        changed = true
      } catch (error) {
        throw wrapRestoreError(error, `snapshot_restore_cleanup_pending:${error instanceof Error ? error.message : String(error)}`)
      }
    } else if (state.state === "failed" || state.state === "rolled_back") {
      if (existsSync(staging)) { quarantineMoveSync(directory, staging); changed = true }
      const rollback = join(directory, "backups", `.rollback-${state.generation}`)
      if (existsSync(rollback)) { quarantineMoveSync(directory, rollback); changed = true }
    }
  }
  if (sweepOrphanRestoreArtifacts(directory, journals)) changed = true
  const pending = pendingRestores[0]?.state
  if (!pending) {
    for (const file of [expectedTargets.memoryDb, expectedTargets.hubDb, expectedTargets.decisionsDb]) {
      if (removeRestoreMarker(file)) changed = true
    }
    return recoveryResult(changed ? "discarded" : "none")
  }
  if (!pending.targets || !pending.manifest || !pending.staging) throw new Error("snapshot_restore_pending")
  validateRestoreJournal(directory, pending, expectedTargets)
  if (pending.state === "restore_prepared" && !existsSync(pending.staging)) {
    // The intent survived but its staged payload did not. There is nothing safe
    // to apply, so keep the live generation instead of failing recovery.
    journalSync(directory, { ...pending, state: "rolled_back", error: "restore_staging_missing", updated_at: now() })
    clearRestoreMarkers([pending.targets.memoryDb, pending.targets.hubDb, pending.targets.decisionsDb], pending.generation)
    return recoveryResult("discarded")
  }
  if (pending.state === "restoring") {
    if (!pending.restore_plan) throw new Error("snapshot_restore_pending")
    try { rollbackStagedRestore(directory, pending) } catch (rollbackError) {
      if (rollbackError instanceof RestoreIndeterminate) throw wrapRestoreError(rollbackError, `snapshot_restore_indeterminate:${rollbackError.message}`)
      throw wrapRestoreError(rollbackError, `snapshot_recovery_failed:interrupted;rollback:${rollbackError instanceof Error ? rollbackError.message : String(rollbackError)}`)
    }
    journalSync(directory, { ...pending, state: "rolled_back", error: "restore_interrupted", updated_at: now() })
    if (pending.targets) clearRestoreMarkers([pending.targets.memoryDb, pending.targets.hubDb, pending.targets.decisionsDb], pending.generation)
    throw new Error("snapshot_recovery_failed:interrupted")
  }
  let active: SnapshotJournal = pending
  let finalPrepared = pending.state === "final_prepared"
  let completeDurable = false
  try {
    if (pending.state === "final_prepared") {
      if (!pending.restore_final_hashes || !pending.final_staging) throw new Error("snapshot_restore_pending")
      publishPreparedRestore(directory, active)
      completeRestoredJournal(directory, active)
      completeDurable = true
      return recoveryResult("restored")
    }
    if (pending.authenticated !== false) {
      const manifest = pending.manifest
      const keys = backupAuthKeys(vault, manifest.auth?.key_id)
      const candidates = manifest.auth?.key_id ? keys.filter(item => item.generation === manifest.auth!.key_id) : keys
      if (!candidates.some(item => verifyAuth(manifest, item.key))) throw new Error("snapshot_auth_invalid")
    }
    verifyStagedSync(pending.staging, pending.manifest)
    // consolidate legitimate WAL into the base before any intent, then save only the base.
    consolidateRestoreDatabases(pending.targets)
    const restorePlan = buildRestorePlan(pending)
    pending.restore_plan = restorePlan
    validateDestinationForOpen(directory, pending, "saved")
    active = { ...pending, state: "restoring", restore_plan: restorePlan, updated_at: now() }
    writeRestoreMarkers([pending.targets.memoryDb, pending.targets.hubDb, pending.targets.decisionsDb], journalFile(directory, pending.generation), pending.generation)
    journalSync(directory, active)
    vault.save("p2p-reconcile-pending", { at: now(), snapshot: pending.snapshot ?? null })
    preparePrivateRestore(directory, active, vault)
    const prepared: SnapshotJournal = { ...active, state: "final_prepared", updated_at: now() }
    journalSync(directory, prepared)
    active = prepared
    finalPrepared = true
    publishPreparedRestore(directory, active)
    completeRestoredJournal(directory, active)
    completeDurable = true
    return recoveryResult("restored")
  } catch (error) {
    if (completeDurable) throw error
    if (error instanceof RestoreDiagnosticsBusyError) throw error
    // once final_prepared is durable, an I/O failure is retried forward on
    // the next boot; rolling back here could discard a partially published final set.
    if (finalPrepared && !(error instanceof RestoreIndeterminate)) {
      throw wrapRestoreError(error, `snapshot_recovery_pending:${error instanceof Error ? error.message : String(error)}`)
    }
    if (error instanceof RestoreIndeterminate) throw wrapRestoreError(error, `snapshot_restore_indeterminate:${error.message}`)
    try { rollbackStagedRestore(directory, active) } catch (rollbackError) {
      if (rollbackError instanceof RestoreIndeterminate) throw wrapRestoreError(rollbackError, `snapshot_restore_indeterminate:${rollbackError.message}`)
      throw wrapRestoreError(rollbackError, `snapshot_recovery_failed:${error instanceof Error ? error.message : String(error)};rollback:${rollbackError instanceof Error ? rollbackError.message : String(rollbackError)}`)
    }
    journalSync(directory, { ...active, state: "rolled_back", error: error instanceof Error ? error.message : String(error), updated_at: now() })
    if (active.targets) clearRestoreMarkers([active.targets.memoryDb, active.targets.hubDb, active.targets.decisionsDb], active.generation)
    throw wrapRestoreError(error, `snapshot_recovery_failed:${error instanceof Error ? error.message : String(error)}`)
  }
}

function plannedCaptureSnapshot(directory: string, state: SnapshotJournal): string | null {
  if (!state.snapshot) return null
  const expected = join(directory, "backups", `${state.backup_id}.ahb`)
  if (resolve(state.snapshot) !== resolve(expected)) throw new Error("snapshot_restore_pending")
  return expected
}

function validateRestoreJournal(directory: string, state: SnapshotJournal, expected: SnapshotTargets): void {
  if (!state.targets || !state.staging) throw new Error("snapshot_restore_pending")
  const same = state.targets.memoryDb === expected.memoryDb && state.targets.hubDb === expected.hubDb && state.targets.decisionsDb === expected.decisionsDb
    && state.targets.originals === expected.originals && state.targets.recordings === expected.recordings
    && (state.targets.desktopRecordings ?? null) === (expected.desktopRecordings ?? null)
  if (!same) throw new Error("snapshot_restore_pending")
  const backups = join(directory, "backups")
  const local = (path: string) => {
    const target = resolve(path)
    return target === resolve(backups) || target.startsWith(resolve(backups) + sep)
  }
  if (resolve(state.staging) !== join(backups, `.restore-${state.generation}`)) throw new Error("snapshot_restore_pending")
  if (state.snapshot && !local(state.snapshot)) throw new Error("snapshot_restore_pending")
  if (state.final_staging && resolve(state.final_staging) !== join(backups, `.final-${state.generation}`)) throw new Error("snapshot_restore_pending")
  normalizeRestorePlan(state)
}

type MoveResult = "moved" | "missing"

/** Renames one component and persists both directory entries; file contents are synced first. */
function moveDurableSync(source: string, destination: string): MoveResult {
  if (!existsSync(source)) return "missing"
  const info = lstatSync(source)
  if (info.isDirectory() && !info.isSymbolicLink()) {
    publishDurableTree(source, destination)
    return "moved"
  }
  if (info.isFile()) {
    const fd = openSync(source, process.platform === "win32" ? "r+" : "r")
    try { fsyncSync(fd) } finally { closeSync(fd) }
  }
  mkdirSync(dirname(destination), { recursive: true, mode: 0o700 })
  renameWithRetrySync(source, destination)
  fsyncDirectorySync(dirname(source))
  fsyncDirectorySync(dirname(destination))
  return "moved"
}

function removeDurableSync(path: string, recursive = false): void {
  if (recursive) prepareTreeMutation(path)
  rmSync(path, { force: true, recursive })
  fsyncDirectorySync(dirname(path))
}

function hashFileSync(path: string): string {
  const fd = openSync(path, "r")
  try {
    if (!fstatSync(fd).isFile()) throw new Error("restore_rollback_saved_invalid")
    const hash = createHash("sha256")
    const buffer = Buffer.alloc(1024 * 1024)
    for (;;) {
      const read = readSync(fd, buffer, 0, buffer.length, null)
      if (read <= 0) break
      hash.update(buffer.subarray(0, read))
    }
    return hash.digest("hex")
  } finally { closeSync(fd) }
}

function restorePhaseId(key: string, component: RestoreComponent): string {
  return `${key}:${component}`
}

function setRestorePhase(directory: string, state: SnapshotJournal, key: string, component: RestoreComponent, phase: RestorePhase): void {
  state.restore_phases = { ...state.restore_phases, [restorePhaseId(key, component)]: phase }
  state.updated_at = now()
  journalSync(directory, state)
}

function setRestoreIntent(directory: string, state: SnapshotJournal, key: string, component: RestoreComponent, action: "install" | "restore", sha256: string): void {
  state.restore_intents = { ...state.restore_intents, [restorePhaseId(key, component)]: { action, sha256 } }
  state.updated_at = now()
  journalSync(directory, state)
}

class RestoreIndeterminate extends Error {}

function restoreFailure(code: string, message: string): Error {
  return Object.assign(new Error(message), { code })
}

function wrapRestoreError(error: unknown, message: string): Error {
  const wrapped = new Error(message)
  const code = (error as { code?: unknown })?.code
  if (typeof code === "string") (wrapped as Error & { code?: string }).code = code
  return wrapped
}

function indeterminate(directory: string, state: SnapshotJournal, reason: string): never {
  const next: SnapshotJournal = { ...state, state: "indeterminate", error: reason, updated_at: now() }
  journalSync(directory, next)
  const code = reason.split(":", 1)[0] || "restore_indeterminate"
  throw Object.assign(new RestoreIndeterminate(reason), { code, reason })
}

/** Consolidates committed WAL pages before any database file is moved. */
function consolidateRestoreDatabases(targets: SnapshotTargets): void {
  for (const path of [targets.memoryDb, targets.hubDb, targets.decisionsDb]) {
    if (!existsSync(path)) continue
    const db = new DatabaseSync(path, { timeout: 30_000 })
    try {
      db.exec("PRAGMA locking_mode=EXCLUSIVE")
      const result = db.prepare("PRAGMA wal_checkpoint(TRUNCATE)").get() as { busy?: number } | undefined
      if (Number(result?.busy ?? 0) !== 0) throw new Error("snapshot_restore_checkpoint_busy")
    } finally { db.close() }
  }
}

function cleanupRestoreArtifacts(directory: string, state: SnapshotJournal): void {
  const backups = join(directory, "backups")
  const paths = [
    join(backups, `.restore-${state.generation}`),
    join(backups, `.rollback-${state.generation}`),
    join(backups, `.final-${state.generation}`),
  ]
  if (state.snapshot && resolve(dirname(state.snapshot)) === resolve(backups) && state.snapshot.split(sep).at(-1)?.startsWith(".restore-source-")) paths.push(state.snapshot)
  for (const path of paths) assertReservedLocksFree(path)
  for (const path of paths) retireReservedLocks(path)
  for (const path of paths) {
    rmSync(path, { recursive: true, force: true })
  }
}

/** terminal close: only apartados are removed; public databases and sidecars are never touched. */
function finalizeTerminalJournal(directory: string, state: SnapshotJournal): void {
  // the journal is not retired while any of its warnings is unpublished.
  for (const warning of state.restore_warnings ?? []) {
    if (importRestoreWarningOnce(directory, warning) === "busy") throw new RestoreDiagnosticsBusyError()
  }
  if (readRestoreWarningsPublished(directory).some(warning => warning.status === "intent" && (warning.generation === state.generation || warning.generation === undefined))) {
    throw new Error("snapshot_restore_cleanup_pending:warnings")
  }
  cleanupRestoreArtifacts(directory, state)
  if (state.state === "restore_complete") {
    journalSync(directory, { ...state, state: "closed", updated_at: now() })
  } else if (state.state !== "closed") {
    throw new Error("snapshot_restore_terminal_invalid")
  }
  rmSync(journalFile(directory, state.generation), { force: true })
  fsyncDirectorySync(join(directory, "backups"))
  if (state.targets) {
    clearRestoreMarkers([state.targets.memoryDb, state.targets.hubDb, state.targets.decisionsDb], state.generation)
  }
}

function retireLegacyRecordingsLock(directory: string): void {
  const legacy = legacyRecordingsLockPath(directory)
  let present = false
  try { present = readdirSync(directory).some(name => isReservedRecordingsLockName(name)) } catch { return }
  if (!present) return
  // a pre-lock may still be active. Only a free probe permits removal.
  if (probeLockState(legacy, { create: false }) !== "free") return
  for (const name of readdirSync(directory)) {
    if (isReservedRecordingsLockName(name)) rmSync(join(directory, name), { recursive: true, force: true })
  }
  fsyncDirectorySync(directory)
}

function sweepOrphanPauses(directory: string | undefined, memoryDirectory: string): void {
  if (!directory || !existsSync(directory)) return
  const release = acquireFileLockSync(recordingsLockPath(directory, memoryDirectory))
  try { sweepOrphanPausesLocked(directory, memoryDirectory) } finally { release() }
}

function sweepOrphanPausesLocked(directory: string, memoryDirectory: string): void {
  const root = realpathSync(directory)
  const backups = join(memoryDirectory, "backups")
  retireLegacyRecordingsLock(directory)
  for (const name of readdirSync(directory)) {
    const match = /^\.backup-pause-(.+)$/.exec(name)
    if (!match) continue
    const generation = match[1]!
    const marker = join(directory, name)
    const ack = join(directory, `.backup-paused-${generation}`)
    try {
      const info = lstatSync(marker)
      const data = JSON.parse(readFileSync(marker, "utf8")) as { generation?: unknown; lock?: unknown; lock_identity?: unknown; owner?: { token?: unknown } }
      const ownerToken = typeof data.owner?.token === "string" ? data.owner.token : null
      const expectedLock = join(backups, `.capture-${generation}.lock`)
      if (!info.isFile() || info.isSymbolicLink()) continue
      if (realpathSync(marker) !== join(root, name)) continue
      if (data.generation !== generation) continue
      const inspection = inspectPauseLock(expectedLock, data.lock, data.lock_identity)
      if (!inspection.ok) {
        hubLog(memoryDirectory).event("backup", "pause_identity_mismatch", { generation, discrepancy: inspection.discrepancy })
        continue
      }
      if (!ownerToken || !inspection.identity.path.startsWith(`${realpathSync(backups)}${sep}`)) continue
      if (inspection.owner.token !== ownerToken) continue
      // Never creates the capture lock while checking an abandoned pause.
      if (inspection.probe !== "free") continue
      rmSync(marker, { force: true })
      rmSync(ack, { force: true })
    } catch {
      // Unreadable or ambiguous pause state is preserved; startup must not guess.
    }
  }
}

function sweepOrphanRestoreArtifacts(directory: string, entries: Array<{ state: SnapshotJournal }>): boolean {
  const journals = entries.map(entry => entry.state)
  const backups = join(directory, "backups")
  if (!existsSync(backups)) return false
  const restoreGenerations = new Set(journals.filter(state => state.state === "restore_prepared" || state.state === "restoring" || state.state === "final_prepared" || state.state === "indeterminate").map(state => state.generation))
  const journalGenerations = new Set(journals.map(state => state.generation))
  const sources = new Set(journals.map(state => state.snapshot).filter((path): path is string => Boolean(path && resolve(dirname(path)) === resolve(backups) && path.split(sep).at(-1)?.startsWith(".restore-source-"))))
  let moved = false
  for (const name of readdirSync(backups)) {
    const path = join(backups, name)
    if (verificationName(name)) { if (removeVerification(path)) moved = true; continue }
    let orphan = false
    const restore = /^\.restore-(.+)$/.exec(name)
    const rollback = /^\.rollback-(.+)$/.exec(name)
    const temp = /^\.tmp-(.+)$/.exec(name)
    const final = /^\.final-(.+)$/.exec(name)
    if (restore && !name.startsWith(".restore-source-")) orphan = !restoreGenerations.has(restore[1]!)
    else if (rollback) orphan = !restoreGenerations.has(rollback[1]!)
    else if (temp) orphan = !journalGenerations.has(temp[1]!)
    else if (final) orphan = !restoreGenerations.has(final[1]!)
    else if (name.startsWith(".restore-source-")) orphan = !sources.has(path)
    if (orphan) { quarantineMoveSync(directory, path); moved = true }
  }
  return moved
}

function verifyStagedSync(staging: string, manifest: SnapshotManifest): void {
  let total = 0
  const expected = new Set<string>()
  for (const entry of manifest.entries) {
    const parts = safeEntryName(entry.name)
    const path = safeJoin(staging, parts.join("/"))
    if (!existsSync(path)) throw new Error("snapshot_restore_hash_mismatch")
    const fd = openSync(path, "r")
    try {
      const info = fstatSync(fd)
      const named = lstatSync(path)
      if (!info.isFile() || !named.isFile() || named.isSymbolicLink() || info.dev !== named.dev || info.ino !== named.ino) throw new Error("snapshot_restore_hash_mismatch")
      total += entry.raw_bytes
      if (total > MAX_TOTAL_BYTES) throw new Error("snapshot_too_large")
      const raw = createHash("sha256")
      const buffer = Buffer.alloc(1024 * 1024)
      for (;;) {
        const read = readSync(fd, buffer, 0, buffer.length, null)
        if (read <= 0) break
        raw.update(buffer.subarray(0, read))
      }
      if (raw.digest("hex") !== entry.raw_sha256) throw new Error("snapshot_restore_hash_mismatch")
      expected.add(entry.name)
    } finally { closeSync(fd) }
  }
  let found = 0
  const expectedDirectories = new Set<string>(manifest.directories)
  for (const entry of manifest.entries) {
    const parts = safeEntryName(entry.name)
    for (let index = 1; index < parts.length; index++) expectedDirectories.add(parts.slice(0, index).join("/"))
  }
  const walk = (dir: string): void => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = join(dir, entry.name)
      if (entry.isSymbolicLink()) throw new Error("snapshot_restore_hash_mismatch")
      if (entry.isDirectory()) {
        const name = relative(staging, path).split(sep).join("/")
        if (!expectedDirectories.has(name)) throw new Error("snapshot_restore_unexpected_entry")
        walk(path)
      } else if (entry.isFile()) {
        const name = relative(staging, path).split(sep).join("/")
        if (!expected.has(name)) throw new Error("snapshot_restore_unexpected_entry")
        found++
      }
    }
  }
  walk(staging)
  if (found !== expected.size) throw new Error("snapshot_restore_hash_mismatch")
  for (const db of manifest.databases) {
    const path = safeJoin(staging, db.entry)
    const info = inspectDatabase(path)
    if (info.quick_check !== "ok" || info.foreign_key_check !== 0 || !compareCounts(db.counts, info.counts)) throw new Error("snapshot_restore_integrity_failed")
  }
  verifyVersionReferences(staging, manifest)
}

const DATABASE_TARGETS = [["memoryDb", "memory.sqlite"], ["hubDb", "hub.db"], ["decisionsDb", "decisions.sqlite"]] as const
type DatabaseTargetKey = typeof DATABASE_TARGETS[number][0]
type DirectoryTargetKey = "originals" | "recordings" | "desktopRecordings"
const DATABASE_RESTORE_COMPONENTS = [
  { component: "database", suffix: "" },
  { component: "wal", suffix: "-wal" },
  { component: "shm", suffix: "-shm" },
] as const

function restoreComponentPath(target: string, component: RestoreComponent): string {
  if (component === "directory") return target
  const suffix = DATABASE_RESTORE_COMPONENTS.find(item => item.component === component)?.suffix
  if (suffix === undefined) throw new Error("restore_journal_invalid")
  return `${target}${suffix}`
}

function savedRestoreGroupPath(rollback: string, key: string): string {
  return join(rollback, key)
}

function savedRestoreComponentPath(rollback: string, key: string, component: RestoreComponent): string {
  if (component === "directory") return join(rollback, key)
  return join(rollback, key, component)
}

function savedRestoreTempPath(rollback: string, key: string): string {
  return join(rollback, `.${key}.tmp`)
}

function normalizeRestorePlan(state: SnapshotJournal): void {
  if (!state.restore_plan) return
  for (const destination of Object.values(state.restore_plan.destinations)) {
    if (destination.components) destination.components.shm = false
    if (destination.sizes) delete destination.sizes.shm
    if (destination.hashes) delete destination.hashes.shm
    if (destination.staged_sizes) delete destination.staged_sizes.shm
    if (destination.staged_hashes) delete destination.staged_hashes.shm
  }
}

function restoreComponentExisted(destination: SnapshotRestoreDestination, component: RestoreComponent): boolean {
  if (component === "shm") return false
  if (destination.components) return destination.components[component] === true
  return destination.existed
}

function inventoryDirectorySync(root: string): SnapshotDirectoryInventory {
  const files: SnapshotFileInventoryEntry[] = []
  const walk = (directory: string): void => {
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      if (isReservedRecordingsLockName(entry.name)) continue
      const path = join(directory, entry.name)
      const info = lstatSync(path)
      if (info.isSymbolicLink()) throw new Error("snapshot_restore_unexpected_entry")
      if (info.isDirectory()) walk(path)
      else if (info.isFile()) {
        files.push({ path: relative(root, path).split(sep).join("/"), size: info.size, sha256: hashFileSync(path) })
      } else throw new Error("snapshot_restore_unexpected_entry")
    }
  }
  walk(root)
  files.sort((a, b) => a.path.localeCompare(b.path))
  return { files, sha256: createHash("sha256").update(JSON.stringify(files)).digest("hex") }
}

function sameInventory(left: SnapshotDirectoryInventory, right: SnapshotDirectoryInventory): boolean {
  const a = inventoryFromFiles(left.files)
  const b = inventoryFromFiles(right.files)
  return a.sha256 === b.sha256 && a.files.length === b.files.length
}

function inventoryContains(actual: SnapshotDirectoryInventory, required: SnapshotDirectoryInventory): boolean {
  const files = new Map(inventoryFromFiles(actual.files).files.map(file => [file.path, file]))
  return inventoryFromFiles(required.files).files.every(file => {
    const current = files.get(file.path)
    return current !== undefined && current.size === file.size && current.sha256 === file.sha256
  })
}

function inventoryCandidates(...inventories: Array<SnapshotDirectoryInventory | undefined>): Map<string, SnapshotFileInventoryEntry[]> {
  const candidates = new Map<string, SnapshotFileInventoryEntry[]>()
  for (const inventory of inventories) {
    for (const file of inventoryFromFiles(inventory?.files ?? []).files) {
      const list = candidates.get(file.path) ?? []
      if (!list.some(item => item.size === file.size && item.sha256 === file.sha256)) list.push(file)
      candidates.set(file.path, list)
    }
  }
  return candidates
}

function inventoryMatchesAny(actual: SnapshotDirectoryInventory, candidates: Map<string, SnapshotFileInventoryEntry[]>): boolean {
  return inventoryFromFiles(actual.files).files.every(file => candidates.get(file.path)?.some(item => item.size === file.size && item.sha256 === file.sha256))
}

type RestoreGeneration = "saved" | "staged" | "missing" | "unknown"

function fileGeneration(path: string, destination: SnapshotRestoreDestination, component: RestoreComponent): RestoreGeneration {
  if (!existsSync(path)) return "missing"
  try {
    const info = lstatSync(path)
    if (!info.isFile() || info.isSymbolicLink()) return "unknown"
    const size = destination.sizes?.[component]
    const hash = destination.hashes?.[component]
    if (size === info.size && hash && hashFileSync(path) === hash) return "saved"
    if (component === "database" && destination.staged_sizes?.database === info.size && destination.staged_hashes?.database && hashFileSync(path) === destination.staged_hashes.database) return "staged"
    return "unknown"
  } catch { return "unknown" }
}

function directoryInventoryMatches(path: string, expected: SnapshotDirectoryInventory): boolean {
  try {
    const info = lstatSync(path)
    if (!info.isDirectory() || info.isSymbolicLink()) return false
    return sameInventory(inventoryDirectorySync(path), expected)
  } catch { return false }
}

function savedComponentMatches(rollback: string, key: string, destination: SnapshotRestoreDestination, component: RestoreComponent): boolean {
  const saved = savedRestoreComponentPath(rollback, key, component)
  try {
    const info = lstatSync(saved)
    if (component === "directory") {
      if (!info.isDirectory() || info.isSymbolicLink()) return false
      if (destination.inventory) return sameInventory(inventoryDirectorySync(saved), destination.inventory)
      return true
    }
    if (!info.isFile() || info.isSymbolicLink()) return false
    const size = destination.sizes?.[component]
    const hash = destination.hashes?.[component]
    if (size !== undefined && info.size !== size) return false
    if (hash !== undefined && hashFileSync(saved) !== hash) return false
    return true
  } catch { return false }
}

function componentSavedInUnion(rollback: string, key: DatabaseTargetKey, target: string, destination: SnapshotRestoreDestination, component: RestoreComponent): boolean {
  const paths = [
    restoreComponentPath(target, component),
    join(savedRestoreTempPath(rollback, key), component),
    savedRestoreComponentPath(rollback, key, component),
  ]
  return paths.some(path => fileGeneration(path, destination, component) === "saved")
}

function directoryContainsInventory(path: string, expected: SnapshotDirectoryInventory | undefined): boolean {
  if (!expected) return true
  if (!existsSync(path)) return false
  try {
    return inventoryMatchesAny(expected, inventoryCandidates(inventoryDirectorySync(path)))
  } catch { return false }
}

function reconstructionCandidates(rollback: string, key: DirectoryTargetKey): string[] {
  const names = new Set([key, `.${key}.tmp`, `.${key}.rebuild`, `.${key}.rebuilt`, `.${key}.old`])
  if (existsSync(rollback)) {
    for (const name of readdirSync(rollback)) {
      if (name.startsWith(`.${key}.rebuilt.`) || name.startsWith(`.${key}.old.`)) names.add(name)
    }
  }
  return [...names].map(name => join(rollback, name)).filter(path => existsSync(path))
}

function directoryUnionContains(rollback: string, key: DirectoryTargetKey, target: string, destination: SnapshotRestoreDestination): boolean {
  if (!destination.inventory) return true
  const inventories = [target, ...reconstructionCandidates(rollback, key)]
    .filter(path => existsSync(path))
    .map(path => {
      const info = lstatSync(path)
      if (!info.isDirectory() || info.isSymbolicLink()) throw new Error("restore_saved_invalid")
      return inventoryDirectorySync(path)
    })
  return inventoryMatchesAny(destination.inventory, inventoryCandidates(...inventories))
}

function directoryGeneration(path: string, destination: SnapshotRestoreDestination, key?: DirectoryTargetKey): RestoreGeneration {
  if (!existsSync(path)) return "missing"
  try {
    const info = lstatSync(path)
    if (!info.isDirectory() || info.isSymbolicLink()) return "unknown"
    const actual = inventoryDirectorySync(path)
    if (destination.inventory && sameInventory(actual, destination.inventory)) return "saved"
    if (key === "recordings" || key === "desktopRecordings") {
      const allowed = inventoryCandidates(destination.staged_inventory, destination.inventory)
      const required = destination.staged ? destination.staged_inventory ?? { files: [], sha256: "" } : { files: [], sha256: "" }
      if (inventoryMatchesAny(actual, allowed) && inventoryContains(actual, required)) return "staged"
      return "unknown"
    }
    if (destination.staged_inventory && sameInventory(actual, destination.staged_inventory)) return "staged"
    return "unknown"
  } catch { return "unknown" }
}

function buildRestorePlan(state: SnapshotJournal): SnapshotRestorePlan {
  if (!state.staging || !state.targets) throw new Error("restore_journal_invalid")
  const destinations: Record<string, SnapshotRestoreDestination> = {}
  const recordingEntries: Record<string, string[]> = {}
  for (const [key, name] of DATABASE_TARGETS) {
    const target = state.targets[key]
    const components: Record<string, boolean> = {}
    const sizes: Record<string, number> = {}
    const hashes: Record<string, string> = {}
    for (const { component } of DATABASE_RESTORE_COMPONENTS) {
      const path = restoreComponentPath(target, component)
      if (component !== "database") {
        // WAL and SHM are never part of the saved set or its evidence.
        components[component] = false
        continue
      }
      const present = existsSync(path)
      components[component] = present
      if (!present) continue
      const info = lstatSync(path)
      if (!info.isFile() || info.isSymbolicLink()) throw new Error("restore_destination_invalid")
      sizes[component] = info.size
      hashes[component] = hashFileSync(path)
    }
    const stagedPath = join(state.staging, "databases", name)
    const staged = existsSync(stagedPath)
    const staged_sizes: Record<string, number> = {}
    const staged_hashes: Record<string, string> = {}
    if (staged) {
      const info = lstatSync(stagedPath)
      if (!info.isFile() || info.isSymbolicLink()) throw new Error("restore_destination_invalid")
      staged_sizes.database = info.size
      staged_hashes.database = hashFileSync(stagedPath)
    }
    destinations[key] = {
      existed: Object.values(components).some(Boolean),
      staged,
      remove: !staged && !(state.manifest?.databases.some(db => db.name === name) ?? true),
      components,
      sizes,
      hashes,
      staged_sizes,
      staged_hashes,
    }
  }
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    const target = state.targets[key]
    const prefix = key === "desktopRecordings" ? "desktop-recordings" : key
    const staged = join(state.staging, prefix)
    const stagedExists = existsSync(staged)
    const present = target ? existsSync(target) : false
    if (present && target) {
      const info = lstatSync(target)
      if (!info.isDirectory() || info.isSymbolicLink()) throw new Error("restore_destination_invalid")
    }
    if (stagedExists) {
      const info = lstatSync(staged)
      if (!info.isDirectory() || info.isSymbolicLink()) throw new Error("restore_destination_invalid")
    }
    destinations[key] = {
      existed: present,
      staged: stagedExists,
      components: { directory: present },
      ...(present && target ? { inventory: inventoryDirectorySync(target) } : {}),
      ...(stagedExists ? { staged_inventory: inventoryDirectorySync(staged) } : {}),
    }
    if (key === "recordings" || key === "desktopRecordings") {
      recordingEntries[key] = stagedExists ? readdirSync(staged).filter(name => !isReservedRecordingsLockName(name)).sort() : []
    }
  }
  return { destinations, recording_entries: recordingEntries }
}

function quarantineUnexpectedSidecars(directory: string, state: SnapshotJournal): void {
  if (!state.targets || !state.restore_plan) return
  for (const [key] of DATABASE_TARGETS) {
    const destination = state.restore_plan.destinations[key]
    if (!destination) continue
    const target = state.targets[key]
    const group = savedRestoreGroupPath(join(directory, "backups", `.rollback-${state.generation}`), key)
    const temp = savedRestoreTempPath(join(directory, "backups", `.rollback-${state.generation}`), key)
    const baseSaved = [join(temp, "database"), join(group, "database"), restoreComponentPath(target, "database")]
      .some(path => fileGeneration(path, destination, "database") === "saved")
    for (const component of ["wal", "shm"] as const) {
      const path = restoreComponentPath(target, component)
      if (!existsSync(path)) continue
      if (component === "shm") {
        quarantineSidecar(directory, key, component, path, state)
        continue
      }
      const generation = fileGeneration(path, destination, component)
      if (baseSaved && generation === "saved") continue
      quarantineSidecar(directory, key, component, path, state)
    }
  }
}

function saveDatabaseGroup(directory: string, state: SnapshotJournal, rollback: string, key: DatabaseTargetKey, destination: SnapshotRestoreDestination): void {
  const target = state.targets![key]
  const existing = DATABASE_RESTORE_COMPONENTS.filter(({ component }) => restoreComponentExisted(destination, component))
  if (!existing.length) return
  const group = savedRestoreGroupPath(rollback, key)
  const temp = savedRestoreTempPath(rollback, key)
  if (existsSync(group) || existsSync(temp)) throw new Error("restore_rollback_pending")
  for (const { component } of existing) setRestorePhase(directory, state, key, component, "saving")
  mkdirSync(temp, { recursive: true, mode: 0o700 })
  for (const { component } of existing) {
    const source = restoreComponentPath(target, component)
    if (moveDurableSync(source, join(temp, component)) === "missing") throw new Error("restore_component_missing")
  }
  fsyncDirectorySync(temp)
  if (moveDurableSync(temp, group) === "missing") throw new Error("restore_component_missing")
  fsyncDirectorySync(rollback)
  for (const { component } of existing) {
    if (!savedComponentMatches(rollback, key, destination, component)) throw new Error("restore_saved_verification_failed")
  }
  for (const { component } of existing) setRestorePhase(directory, state, key, component, "saved")
}

function saveDirectory(directory: string, state: SnapshotJournal, rollback: string, key: DirectoryTargetKey, destination: SnapshotRestoreDestination): void {
  if (!destination.existed) return
  const target = state.targets![key]
  if (!target) return
  const saved = savedRestoreGroupPath(rollback, key)
  setRestorePhase(directory, state, key, "directory", "saving")
  if (moveDurableSync(target, saved) === "missing") throw new Error("restore_component_missing")
  if (!savedComponentMatches(rollback, key, destination, "directory")) throw new Error("restore_saved_verification_failed")
  setRestorePhase(directory, state, key, "directory", "saved")
}

function prepareSavedGroups(directory: string, state: SnapshotJournal, rollback: string): Map<string, boolean> {
  const originalInPlace = new Map<string, boolean>()
  for (const [key] of DATABASE_TARGETS) {
    const destination = state.restore_plan!.destinations[key]
    if (!destination) continue
    const target = state.targets![key]
    const expected = DATABASE_RESTORE_COMPONENTS.filter(({ component }) => restoreComponentExisted(destination, component))
    const group = savedRestoreGroupPath(rollback, key)
    const temp = savedRestoreTempPath(rollback, key)
    let inPlace = false
    if (!expected.length) {
      inPlace = DATABASE_RESTORE_COMPONENTS.every(({ component }) => fileGeneration(restoreComponentPath(target, component), destination, component) === "missing")
    } else if (existsSync(group)) {
      inPlace = false
    } else if (existsSync(temp)) {
      for (const { component } of expected) {
        const saved = join(temp, component)
        if (existsSync(saved)) continue
        const source = restoreComponentPath(target, component)
        if (fileGeneration(source, destination, component) !== "saved") indeterminate(directory, state, `restore_saved_missing:${key}:${component}`)
        if (moveDurableSync(source, saved) === "missing") indeterminate(directory, state, `restore_saved_missing:${key}:${component}`)
      }
      fsyncDirectorySync(temp)
      if (moveDurableSync(temp, group) === "missing") indeterminate(directory, state, `restore_saved_missing:${key}`)
      fsyncDirectorySync(rollback)
    } else {
      const original = expected.every(({ component }) => fileGeneration(restoreComponentPath(target, component), destination, component) === "saved")
        && DATABASE_RESTORE_COMPONENTS.filter(({ component }) => component !== "shm" && !restoreComponentExisted(destination, component))
          .every(({ component }) => fileGeneration(restoreComponentPath(target, component), destination, component) === "missing")
      if (!original) indeterminate(directory, state, `restore_saved_missing:${key}`)
      inPlace = true
    }
    originalInPlace.set(key, inPlace)
  }
  return originalInPlace
}

function prepareSavedDirectories(directory: string, state: SnapshotJournal, rollback: string): Map<string, boolean> {
  const originalInPlace = new Map<string, boolean>()
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    const destination = state.restore_plan!.destinations[key]
    if (!destination?.existed) { originalInPlace.set(key, false); continue }
    const target = state.targets![key]
    if (!target) { originalInPlace.set(key, false); continue }
    const saved = savedRestoreGroupPath(rollback, key)
    if (existsSync(saved)) { originalInPlace.set(key, false); continue }
    if (!existsSync(target)) { originalInPlace.set(key, false); continue }
    const inPlace = key === "recordings" || key === "desktopRecordings"
      ? directoryContainsInventory(target, destination.inventory)
      : directoryGeneration(target, destination, key) === "saved"
    if (inPlace) {
      originalInPlace.set(key, true)
      continue
    }
    indeterminate(directory, state, `restore_saved_missing:${key}`)
  }
  return originalInPlace
}

function prevalidateSavedSets(directory: string, state: SnapshotJournal, rollback: string, dbInPlace: Map<string, boolean>, dirInPlace: Map<string, boolean>): void {
  for (const [key] of DATABASE_TARGETS) {
    if (dbInPlace.get(key)) continue
    const destination = state.restore_plan!.destinations[key]
    if (!destination) continue
    const expected = DATABASE_RESTORE_COMPONENTS.filter(({ component }) => restoreComponentExisted(destination, component))
    if (!expected.length) continue
    for (const { component } of expected) {
      if (!componentSavedInUnion(rollback, key, state.targets![key], destination, component)) {
        indeterminate(directory, state, `restore_saved_missing:${key}:${component}`)
      }
    }
  }
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    if (dirInPlace.get(key)) continue
    const destination = state.restore_plan!.destinations[key]
    if (!destination?.existed) continue
    const target = state.targets![key]
    if (!target) continue
    if (!directoryUnionContains(rollback, key, target, destination)) {
      indeterminate(directory, state, `restore_saved_invalid:${key}`)
    }
  }
}

function restoreDatabaseComponent(directory: string, state: SnapshotJournal, rollback: string, key: DatabaseTargetKey, component: RestoreComponent, destination: SnapshotRestoreDestination): void {
  const target = state.targets![key]
  const path = restoreComponentPath(target, component)
  if (component === "shm") {
    if (existsSync(path)) quarantineSidecar(directory, key, component, path, state)
    setRestorePhase(directory, state, key, component, "absent")
    return
  }
  const existed = restoreComponentExisted(destination, component)
  let generation = fileGeneration(path, destination, component)
  if (component === "wal") {
    // once the base verifies as saved, an unexpected auxiliary is evidence
    // to quarantine, not a reason to block the component.
    const baseSaved = fileGeneration(restoreComponentPath(target, "database"), destination, "database") === "saved"
    if (baseSaved && (generation === "staged" || generation === "unknown")) {
      if (existsSync(path)) quarantineSidecar(directory, key, component, path, state)
      generation = "missing"
    }
  }
  if (!existed) {
    if (generation === "staged") {
      setRestorePhase(directory, state, key, component, "restoring")
      removeDurableSync(path)
      if (fileGeneration(path, destination, component) !== "missing") indeterminate(directory, state, `restore_destination_invalid:${key}:${component}`)
      setRestorePhase(directory, state, key, component, "restored")
    } else if (generation !== "missing") {
      indeterminate(directory, state, `restore_destination_unknown:${key}:${component}`)
    } else {
      setRestorePhase(directory, state, key, component, "absent")
    }
    return
  }
  if (generation === "saved") {
    setRestorePhase(directory, state, key, component, "restored")
    return
  }
  if (generation === "unknown") indeterminate(directory, state, `restore_destination_unknown:${key}:${component}`)
  const source = [
    savedRestoreComponentPath(rollback, key, component),
    join(savedRestoreTempPath(rollback, key), component),
    path,
  ].find(candidate => fileGeneration(candidate, destination, component) === "saved")
  if (!source) indeterminate(directory, state, `restore_saved_missing:${key}:${component}`)
  const hash = destination.hashes?.[component] ?? ""
  setRestoreIntent(directory, state, key, component, "restore", hash)
  setRestorePhase(directory, state, key, component, "restoring")
  if (existsSync(path)) removeDurableSync(path)
  if (moveDurableSync(source, path) === "missing") indeterminate(directory, state, `restore_saved_missing:${key}:${component}`)
  if (fileGeneration(path, destination, component) !== "saved") indeterminate(directory, state, `restore_destination_invalid:${key}:${component}`)
  setRestorePhase(directory, state, key, component, "restored")
}

interface DirectoryIdentity { path: string; dev: number; ino: number }

function directoryIdentity(path: string): DirectoryIdentity | null {
  try {
    const physical = realpathSync(path)
    const info = statSync(physical)
    return { path: physical, dev: info.dev, ino: info.ino }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
}

function ancestorIdentities(path: string): DirectoryIdentity[] {
  const identities: DirectoryIdentity[] = []
  let current = realpathSync(path)
  for (;;) {
    const info = statSync(current)
    identities.push({ path: current, dev: info.dev, ino: info.ino })
    const parent = dirname(current)
    if (parent === current) break
    current = parent
  }
  return identities
}

/** reject a rebuild whose destination is, or is inside, any source directory. */
function assertDirectoryNotNested(source: string, destination: string): void {
  const sourceId = directoryIdentity(source)
  if (!sourceId) return
  const destinationId = directoryIdentity(destination)
  if (destinationId) {
    const sourceAncestors = ancestorIdentities(sourceId.path)
    const destinationAncestors = ancestorIdentities(destinationId.path)
    if (sourceAncestors.some(item => item.dev === destinationId.dev && item.ino === destinationId.ino)
      || destinationAncestors.some(item => item.dev === sourceId.dev && item.ino === sourceId.ino)) {
      throw new Error("restore_rebuild_nested")
    }
    return
  }
  const parent = realpathSync(dirname(destination))
  if (ancestorIdentities(parent).some(item => item.dev === sourceId.dev && item.ino === sourceId.ino)) {
    throw new Error("restore_rebuild_nested")
  }
}

function rebuildDirectoryFromSources(sources: string[], destination: string, expected: SnapshotDirectoryInventory): void {
  const uniqueSources = [...new Set(sources)].filter(path => existsSync(path))
  for (const source of uniqueSources) assertDirectoryNotNested(source, destination)
  prepareTreeMutation(destination)
  rmSync(destination, { recursive: true, force: true })
  mkdirSync(destination, { recursive: true, mode: 0o700 })
  for (const file of expected.files) {
    if (isReservedRecordingsLockName(file.path.split("/").at(-1)!)) continue
    const relative = file.path.split("/")
    let source: string | null = null
    for (const root of uniqueSources) {
      const candidate = join(root, ...relative)
      if (!existsSync(candidate)) continue
      const info = lstatSync(candidate)
      if (info.isFile() && !info.isSymbolicLink() && info.size === file.size && hashFileSync(candidate) === file.sha256) {
        source = candidate
        break
      }
    }
    if (!source) throw new Error("restore_saved_missing")
    const target = join(destination, ...relative)
    mkdirSync(dirname(target), { recursive: true, mode: 0o700 })
    copyFileSync(source, target)
  }
  if (!directoryInventoryMatches(destination, expected)) throw new Error("restore_saved_invalid")
  fsyncTree(destination)
  fsyncDirectorySync(dirname(destination))
}

function cleanupReconstructionArtifacts(rollback: string, key: DirectoryTargetKey, removeSaved = false): void {
  if (!existsSync(rollback)) return
  const paths: string[] = []
  for (const name of readdirSync(rollback)) {
    if (name === `.${key}.tmp` || name === `.${key}.rebuild` || name === `.${key}.rebuilt` || name.startsWith(`.${key}.rebuilt.`) || name === `.${key}.old` || name.startsWith(`.${key}.old.`)) {
      paths.push(join(rollback, name))
    }
  }
  if (removeSaved) paths.push(join(rollback, key))
  for (const path of paths) assertReservedLocksFree(path)
  for (const path of paths) retireReservedLocks(path)
  for (const path of paths) rmSync(path, { recursive: true, force: true })
  fsyncDirectorySync(rollback)
}

function restoreDirectoryComponent(directory: string, state: SnapshotJournal, rollback: string, key: DirectoryTargetKey, destination: SnapshotRestoreDestination): void {
  const target = state.targets![key]
  if (!target) return
  if (!destination.existed) {
    const generation = directoryGeneration(target, destination, key)
    if (generation === "staged") {
      setRestorePhase(directory, state, key, "directory", "restoring")
      removeDurableSync(target, true)
      if (directoryGeneration(target, destination, key) !== "missing") indeterminate(directory, state, `restore_destination_invalid:${key}`)
      setRestorePhase(directory, state, key, "directory", "restored")
    } else if (generation !== "missing") {
      indeterminate(directory, state, `restore_destination_unknown:${key}`)
    } else {
      setRestorePhase(directory, state, key, "directory", "absent")
    }
    return
  }
  if (directoryGeneration(target, destination, key) === "saved") {
    cleanupReconstructionArtifacts(rollback, key, true)
    setRestorePhase(directory, state, key, "directory", "restored")
    return
  }
  const expected = destination.inventory
  if (!expected) indeterminate(directory, state, `restore_saved_invalid:${key}`)
  if (!directoryUnionContains(rollback, key, target, destination)) indeterminate(directory, state, `restore_saved_invalid:${key}`)
  const candidates = reconstructionCandidates(rollback, key)
  const direct = candidates.find(path => directoryInventoryMatches(path, expected))
  if (direct) {
    // a completed private reconstruction is published by rename, never copied over.
    setRestoreIntent(directory, state, key, "directory", "restore", expected.sha256)
    setRestorePhase(directory, state, key, "directory", "restoring")
    assertReservedLocksFree(direct)
    assertReservedLocksFree(target)
    if (existsSync(target)) removeDurableSync(target, true)
    if (moveDurableSync(direct, target) === "missing") indeterminate(directory, state, `restore_saved_missing:${key}`)
    if (!directoryInventoryMatches(target, expected)) indeterminate(directory, state, `restore_destination_invalid:${key}`)
    cleanupReconstructionArtifacts(rollback, key, true)
    setRestorePhase(directory, state, key, "directory", "restored")
    return
  }
  const rebuilt = join(rollback, `.${key}.rebuilt.${randomUUID()}`)
  try {
    rebuildDirectoryFromSources([target, ...candidates], rebuilt, expected)
  } catch (error) {
    if (error instanceof Error && error.message === "restore_saved_missing") indeterminate(directory, state, `restore_saved_missing:${key}`)
    throw error
  }
  setRestoreIntent(directory, state, key, "directory", "restore", expected.sha256)
  setRestorePhase(directory, state, key, "directory", "restoring")
  if (existsSync(target)) removeDurableSync(target, true)
  if (moveDurableSync(rebuilt, target) === "missing") indeterminate(directory, state, `restore_saved_missing:${key}`)
  if (!directoryInventoryMatches(target, expected)) indeterminate(directory, state, `restore_destination_invalid:${key}`)
  cleanupReconstructionArtifacts(rollback, key, true)
  setRestorePhase(directory, state, key, "directory", "restored")
}

function verifyRollbackDestinations(directory: string, state: SnapshotJournal): void {
  for (const [key] of DATABASE_TARGETS) {
    const destination = state.restore_plan!.destinations[key]
    if (!destination) continue
    const target = state.targets![key]
    for (const { component } of DATABASE_RESTORE_COMPONENTS) {
      if (component === "shm") {
        const path = restoreComponentPath(target, component)
        if (existsSync(path)) quarantineSidecar(directory, key, component, path, state)
        continue
      }
      const generation = fileGeneration(restoreComponentPath(target, component), destination, component)
      if (restoreComponentExisted(destination, component)) {
        if (generation !== "saved") indeterminate(directory, state, `restore_destination_invalid:${key}:${component}`)
      } else if (generation !== "missing") {
        indeterminate(directory, state, `restore_destination_invalid:${key}:${component}`)
      }
    }
  }
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    const destination = state.restore_plan!.destinations[key]
    if (!destination) continue
    const target = state.targets![key]
    if (!target) continue
    const generation = directoryGeneration(target, destination, key)
    if (destination.existed) {
      if (!destination.inventory || !directoryInventoryMatches(target, destination.inventory)) {
        indeterminate(directory, state, `restore_destination_invalid:${key}`)
      }
    } else if (generation !== "missing") {
      indeterminate(directory, state, `restore_destination_invalid:${key}`)
    }
  }
}

function restoreWarningKey(warning: Pick<SnapshotRestoreWarning, "code" | "database" | "component" | "source" | "quarantine_path">): string {
  return `${warning.code}\u0000${warning.database}\u0000${warning.component}\u0000${warning.source}\u0000${warning.quarantine_path}`
}

function upsertRestoreWarning(directory: string, state: SnapshotJournal, warning: SnapshotRestoreWarning): SnapshotRestoreWarning {
  const durable = requireRestoreDiagnosticsWrite(upsertRestoreDiagnosticWarning(directory, warning))
  const warnings = state.restore_warnings ?? (state.restore_warnings = [])
  const index = warnings.findIndex(item => restoreWarningIdentity(item) === durable.id)
  if (index >= 0) warnings[index] = { ...warnings[index], ...durable }
  else warnings.push(durable)
  return durable
}

function warningFileDetail(path: string): { bytes: number; sha256: string } {
  try {
    const info = lstatSync(path)
    if (!info.isFile() || info.isSymbolicLink()) return { bytes: 0, sha256: "" }
    return { bytes: info.size, sha256: hashFileSync(path) }
  } catch { return { bytes: 0, sha256: "" } }
}

function logSidecarQuarantine(directory: string, key: string, component: string, detail?: { path: string; bytes: number; sha256: string }): void {
  try {
    hubLog(directory).event("backup", "restore_sidecar_quarantined", {
      database: key,
      sidecar_component: component,
      component_name: component,
      ...(detail ? { quarantine_path: detail.path, bytes: detail.bytes, sha256: detail.sha256 } : {}),
    })
  } catch { /* diagnostics are best effort */ }
}

function quarantineSidecar(directory: string, key: string, component: "wal" | "shm", path: string, state: SnapshotJournal): void {
  if (!existsSync(path)) return
  const target = quarantineTargetPath(directory, path)
  const sourceDetail = warningFileDetail(path)
  const warning: SnapshotRestoreWarning = {
    id: randomUUID(),
    code: "restore_sidecar_quarantined",
    generation: state.generation,
    database: key,
    component,
    component_name: component,
    source: path,
    quarantine_path: target,
    path: target,
    bytes: sourceDetail.bytes,
    sha256: sourceDetail.sha256,
    status: "intent",
    updated_at: now(),
  }
  // the intent is durable in the diagnostics file before the public sidecar moves.
  const durable = upsertRestoreWarning(directory, state, warning)
  state.updated_at = now()
  journalSync(directory, state)
  quarantineMoveSync(directory, path, target)
  const detail = warningFileDetail(target)
  const completed: SnapshotRestoreWarning = {
    ...durable,
    bytes: detail.bytes,
    sha256: detail.sha256,
    status: "completed",
    updated_at: now(),
  }
  upsertRestoreWarning(directory, state, completed)
  state.updated_at = now()
  journalSync(directory, state)
  logSidecarQuarantine(directory, key, component, { path: target, bytes: detail.bytes, sha256: detail.sha256 })
}

function updateStateWarning(state: SnapshotJournal, warning: SnapshotRestoreWarning): void {
  const warnings = state.restore_warnings ?? (state.restore_warnings = [])
  const index = warnings.findIndex(item => restoreWarningIdentity(item) === restoreWarningIdentity(warning))
  if (index >= 0) warnings[index] = { ...warnings[index], ...warning }
}

function findRestoreWarning(directory: string, predicate: (warning: SnapshotRestoreWarning) => boolean): SnapshotRestoreWarning | undefined {
  return readRestoreWarningsPublished(directory).find(predicate)
}

function findSidecarWarning(directory: string, generation: string | undefined, source: string, sha256: string): SnapshotRestoreWarning | undefined {
  return findRestoreWarning(directory, warning => warning.code === "restore_sidecar_quarantined"
    && warning.generation === generation && warning.source === source && warning.sha256 === sha256
    && (warning.status === "intent" || warning.status === "completed"))
}

function findQuarantinedFile(directory: string, sha256: string, bytes: number | undefined): string | null {
  if (!sha256) return null
  const root = join(directory, "backups", "quarantine")
  const walk = (dir: string): string | null => {
    let entries: import("node:fs").Dirent[]
    try { entries = readdirSync(dir, { withFileTypes: true }) } catch { return null }
    for (const entry of entries) {
      const path = join(dir, entry.name)
      if (entry.isDirectory() && !entry.isSymbolicLink()) {
        const found = walk(path)
        if (found) return found
      } else if (entry.isFile() && !entry.isSymbolicLink()) {
        const detail = warningFileDetail(path)
        if (detail.sha256 === sha256 && (bytes === undefined || detail.bytes === bytes)) return path
      }
    }
    return null
  }
  return walk(root)
}

function mergeStateWarning(state: SnapshotJournal, warning: SnapshotRestoreWarning): void {
  const warnings = state.restore_warnings ?? (state.restore_warnings = [])
  const index = warnings.findIndex(item => restoreWarningIdentity(item) === restoreWarningIdentity(warning))
  if (index >= 0) warnings[index] = { ...warnings[index], ...warning }
  else warnings.push(warning)
}

/** completes quarantine intents that were durable before a crash. */
function completePendingRestoreWarnings(directory: string, state: SnapshotJournal): boolean {
  // journal warnings are imported once per id and must be durable
  // before recovery moves files or retires the journal.
  for (const warning of state.restore_warnings ?? []) {
    if (importRestoreWarningOnce(directory, warning) === "busy") throw new RestoreDiagnosticsBusyError()
  }
  let changed = false
  const diagnostics = readRestoreWarningsPublished(directory)
  for (const stored of diagnostics) {
    if (stored.code !== "restore_sidecar_quarantined" || stored.status !== "intent") continue
    const warning = normalizeRestoreWarning(stored)
    const source = warning.source ?? ""
    const target = warning.quarantine_path ?? ""
    const inState = (state.restore_warnings ?? []).some(item => restoreWarningIdentity(item) === warning.id)
    const sourceExists = source !== "" && existsSync(source)
    const targetExists = target !== "" && existsSync(target)
    if (targetExists) {
      const detail = warningFileDetail(target)
      warning.status = detail.bytes === warning.bytes && detail.sha256 === warning.sha256 ? "completed" : "invalid"
      if (sourceExists) {
        // The recorded move landed and a new sidecar appeared at the source.
        // reuse the intent for this (generation, source, SHA) instead of duplicating it.
        const extra = warningFileDetail(source)
        const existing = findSidecarWarning(directory, warning.generation, source, extra.sha256)
        if (existing) {
          const reuseTarget = existing.quarantine_path || quarantineTargetPath(directory, source)
          if (existsSync(reuseTarget) && warningFileDetail(reuseTarget).sha256 === extra.sha256) {
            removeDurableSync(source)
          } else {
            if (existsSync(reuseTarget)) {
              rmSync(reuseTarget, { force: true })
              fsyncDirectorySync(dirname(reuseTarget))
            }
            quarantineMoveSync(directory, source, reuseTarget)
          }
          const reused: SnapshotRestoreWarning = {
            ...existing,
            quarantine_path: reuseTarget,
            path: reuseTarget,
            bytes: extra.bytes,
            sha256: extra.sha256,
            status: "completed",
            updated_at: now(),
          }
          const durableExtra = requireRestoreDiagnosticsWrite(upsertRestoreDiagnosticWarning(directory, reused))
          if (inState) mergeStateWarning(state, durableExtra)
        } else {
          const extraTarget = quarantineTargetPath(directory, source)
          const extraWarning: SnapshotRestoreWarning = {
            code: "restore_sidecar_quarantined",
            generation: warning.generation ?? state.generation,
            database: warning.database ?? "",
            component: warning.component ?? "wal",
            component_name: warning.component_name ?? warning.component ?? "wal",
            source,
            quarantine_path: extraTarget,
            path: extraTarget,
            bytes: extra.bytes,
            sha256: extra.sha256,
            status: "intent",
            updated_at: now(),
          }
          const durableExtra = requireRestoreDiagnosticsWrite(upsertRestoreDiagnosticWarning(directory, extraWarning))
          if (inState) mergeStateWarning(state, durableExtra)
          // the intent is durable before the new sidecar moves.
          quarantineMoveSync(directory, source, extraTarget)
          durableExtra.status = "completed"
          durableExtra.updated_at = now()
          const completed = requireRestoreDiagnosticsWrite(upsertRestoreDiagnosticWarning(directory, durableExtra))
          if (inState) mergeStateWarning(state, completed)
        }
      }
    } else if (sourceExists) {
      const detail = warningFileDetail(source)
      if (detail.bytes !== warning.bytes || detail.sha256 !== warning.sha256) {
        warning.status = "invalid"
      } else {
        // The intent came from the published diagnostics file, so the move is durable.
        quarantineMoveSync(directory, source, target)
        warning.status = "completed"
      }
    } else {
      // a missing source is only missing when no quarantined copy has its SHA.
      const found = findQuarantinedFile(directory, warning.sha256 ?? "", warning.bytes)
      if (found) {
        warning.status = "completed"
        warning.quarantine_path = found
        warning.path = found
      } else {
        warning.status = "missing"
      }
    }
    warning.updated_at = now()
    const durableWarning = requireRestoreDiagnosticsWrite(upsertRestoreDiagnosticWarning(directory, warning))
    if (inState) updateStateWarning(state, durableWarning)
    changed = true
  }
  return changed
}

function validateDestinationForOpen(directory: string, state: SnapshotJournal, mode: "staged" | "saved" | "final"): void {
  if (!state.targets || !state.restore_plan) return
  for (const [key] of DATABASE_TARGETS) {
    const destination = state.restore_plan.destinations[key]
    if (!destination) continue
    const target = state.targets[key]
    const base = restoreComponentPath(target, "database")
    const expected = mode === "staged" ? destination.staged_hashes?.database
      : mode === "saved" ? destination.hashes?.database
      : state.restore_final_hashes?.[key]
    if (mode === "final" ? !state.restore_final_hashes?.[key] : !destination.staged) continue
    if (expected) {
      if (!existsSync(base) || hashFileSync(base) !== expected) {
        indeterminate(directory, state, `restore_destination_invalid:${key}:database`)
      }
    }
    for (const component of ["wal", "shm"] as const) {
      const path = restoreComponentPath(target, component)
      if (!existsSync(path)) continue
      let expectedSidecar = false
      if (mode === "saved" && restoreComponentExisted(destination, component)) {
        const size = destination.sizes?.[component]
        const hash = destination.hashes?.[component]
        const info = lstatSync(path)
        expectedSidecar = size !== undefined && hash !== undefined && info.isFile() && !info.isSymbolicLink() && info.size === size && hashFileSync(path) === hash
      }
      if (expectedSidecar) continue
      quarantineSidecar(directory, key, component, path, state)
    }
  }
}

function fsyncFileSync(path: string): void {
  const fd = openSync(path, process.platform === "win32" ? "r+" : "r")
  try { fsyncSync(fd) } finally { closeSync(fd) }
}

/** every file, then every directory bottom-up, before a tree is published. */
function fsyncTree(directory: string): void {
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name)
    if (entry.isDirectory() && !entry.isSymbolicLink()) fsyncTree(path)
    else if (entry.isFile() && !entry.isSymbolicLink()) fsyncFileSync(path)
    else throw new Error("snapshot_restore_unexpected_entry")
  }
  fsyncDirectorySync(directory)
}

function copyPriorExtras(source: string, destination: string, excluded: ReadonlySet<string>, allowed?: ReadonlySet<string>): void {
  if (!existsSync(source)) return
  const walk = (directory: string, prefix: string): void => {
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      if (isReservedRecordingsLockName(entry.name)) continue
      const relativePath = prefix ? `${prefix}/${entry.name}` : entry.name
      const path = join(directory, entry.name)
      const info = lstatSync(path)
      if (info.isSymbolicLink()) throw new Error("snapshot_restore_unexpected_entry")
      if (info.isDirectory()) {
        walk(path, relativePath)
      } else if (info.isFile()) {
        if (excluded.has(relativePath) || (allowed && !allowed.has(relativePath))) continue
        const target = join(destination, ...relativePath.split("/"))
        mkdirSync(dirname(target), { recursive: true, mode: 0o700 })
        copyFileSync(path, target)
      } else throw new Error("snapshot_restore_unexpected_entry")
    }
  }
  walk(source, "")
}

function finalDirectoryPath(state: SnapshotJournal, key: DirectoryTargetKey): string {
  const prefix = key === "desktopRecordings" ? "desktop-recordings" : key
  return join(state.final_staging!, "trees", prefix)
}

function inventoryFromFiles(files: SnapshotFileInventoryEntry[]): SnapshotDirectoryInventory {
  const sorted = files
    .filter(file => !isReservedRecordingsLockName(file.path.split("/").at(-1)!))
    .sort((a, b) => a.path.localeCompare(b.path))
  return { files: sorted, sha256: createHash("sha256").update(JSON.stringify(sorted)).digest("hex") }
}

function expectedFinalDirectoryInventory(destination: SnapshotRestoreDestination): SnapshotDirectoryInventory {
  const staged = destination.staged_inventory?.files ?? []
  const stagedPaths = new Set(staged.map(file => file.path))
  const prior = destination.existed ? destination.inventory?.files ?? [] : []
  return inventoryFromFiles([...prior.filter(file => !stagedPaths.has(file.path)), ...staged])
}

/** /c: transforms staged databases and directory trees privately, then persists final hashes. */
function preparePrivateRestore(directory: string, state: SnapshotJournal, vault: Vault): void {
  if (!state.staging || !state.targets || !state.restore_plan || !state.manifest) throw new Error("restore_journal_invalid")
  const backups = join(directory, "backups")
  const finalRoot = join(backups, `.final-${state.generation}`)
  prepareTreeMutation(finalRoot)
  rmSync(finalRoot, { recursive: true, force: true })
  const databases = join(finalRoot, "databases")
  mkdirSync(databases, { recursive: true, mode: 0o700 })
  for (const [key, name] of DATABASE_TARGETS) {
    const destination = state.restore_plan.destinations[key]
    if (!destination?.staged) continue
    const staged = join(state.staging, "databases", name)
    if (!existsSync(staged)) throw new Error("restore_journal_invalid")
    const expected = destination.staged_hashes?.database
    if (expected && hashFileSync(staged) !== expected) throw new Error("restore_staged_hash_mismatch")
    const prepared = join(databases, name)
    copyFileSync(staged, prepared)
    fsyncFileSync(prepared)
  }
  const memory = join(databases, "memory.sqlite")
  if (existsSync(memory)) {
    applySequenceFloor(memory, sequenceFloor(vault))
    reconcileRestoredMemory(memory, state.manifest.created_at)
  }
  const hashes: Record<string, string> = {}
  for (const [key, name] of DATABASE_TARGETS) {
    const destination = state.restore_plan.destinations[key]
    if (!destination?.staged) continue
    const prepared = join(databases, name)
    for (const suffix of ["-wal", "-shm"]) rmSync(`${prepared}${suffix}`, { force: true })
    if (!existsSync(prepared)) throw new Error("restore_verify_failed")
    fsyncFileSync(prepared)
    hashes[key] = hashFileSync(prepared)
  }
  const finalDirectories: Record<string, { existed: boolean; inventory: SnapshotDirectoryInventory }> = {}
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    const destination = state.restore_plan.destinations[key]
    if (!destination?.staged) continue
    const target = state.targets[key]
    if (!target) continue
    const prefix = key === "desktopRecordings" ? "desktop-recordings" : key
    const staged = join(state.staging, prefix)
    if (!existsSync(staged)) throw new Error("restore_journal_invalid")
    const stagedInventory = destination.staged_inventory ?? inventoryDirectorySync(staged)
    const expectedInventory = destination.existed && !destination.inventory ? null : expectedFinalDirectoryInventory(destination)
    const finalDirectory = join(finalRoot, "trees", prefix)
    prepareTreeMutation(finalDirectory)
    rmSync(finalDirectory, { recursive: true, force: true })
    mkdirSync(finalDirectory, { recursive: true, mode: 0o700 })
    cpSync(staged, finalDirectory, { recursive: true, force: true })
    if (destination.existed) {
      const allowed = destination.inventory ? new Set(destination.inventory.files.map(file => file.path)) : undefined
      const excluded = new Set(stagedInventory.files.map(file => file.path))
      const rollback = join(backups, `.rollback-${state.generation}`)
      const sources = [target, savedRestoreGroupPath(rollback, key), savedRestoreTempPath(rollback, key)]
      for (const source of sources) copyPriorExtras(source, finalDirectory, excluded, allowed)
    }
    assertReservedLocksFree(finalDirectory)
    retireReservedLocks(finalDirectory)
    const actual = inventoryDirectorySync(finalDirectory)
    if (expectedInventory && !sameInventory(actual, expectedInventory)) throw new Error(`restore_saved_missing:${key}`)
    finalDirectories[key] = { existed: true, inventory: expectedInventory ?? actual }
    fsyncTree(finalDirectory)
  }
  state.final_staging = finalRoot
  state.restore_final_hashes = hashes
  state.restore_final_directories = finalDirectories
  state.updated_at = now()
  fsyncDirectorySync(databases)
  fsyncDirectorySync(finalRoot)
  fsyncDirectorySync(backups)
}

function verifyFinalDirectories(state: SnapshotJournal): void {
  if (!state.restore_final_directories || !state.targets) return
  for (const [key, expected] of Object.entries(state.restore_final_directories)) {
    const target = state.targets[key as DirectoryTargetKey]
    if (!target) continue
    if (!expected.existed) {
      if (existsSync(target)) throw new Error(`restore_destination_invalid:${key}`)
      continue
    }
    if (!directoryInventoryMatches(target, expected.inventory)) throw new Error(`restore_destination_invalid:${key}`)
  }
}

function verifyFinalDatabases(directory: string, state: SnapshotJournal): void {
  if (!state.restore_plan || !state.targets) return
  for (const [key] of DATABASE_TARGETS) {
    const destination = state.restore_plan.destinations[key]
    if (!destination?.remove) continue
    const target = state.targets[key]
    for (const component of ["wal", "shm"] as const) {
      const path = restoreComponentPath(target, component)
      if (existsSync(path)) quarantineSidecar(directory, key, component, path, state)
    }
    if (existsSync(target)) {
      throw new Error(`restore_destination_invalid:${key}:database`)
    }
  }
}

function ensureSavedDirectory(directory: string, state: SnapshotJournal, rollback: string, key: DirectoryTargetKey, destination: SnapshotRestoreDestination): void {
  if (!destination.existed) return
  const target = state.targets![key]
  if (!target) return
  const saved = savedRestoreGroupPath(rollback, key)
  const expected = destination.inventory
  if (!expected) indeterminate(directory, state, `restore_saved_invalid:${key}`)
  if (existsSync(saved) && directoryInventoryMatches(saved, expected)) {
    cleanupReconstructionArtifacts(rollback, key)
    return
  }
  const candidates = reconstructionCandidates(rollback, key)
  const direct = candidates.find(path => path !== saved && directoryInventoryMatches(path, expected))
  if (direct) {
    const old = join(rollback, `.${key}.old.${randomUUID()}`)
    assertReservedLocksFree(saved)
    assertReservedLocksFree(direct)
    if (existsSync(saved) && moveDurableSync(saved, old) === "missing") indeterminate(directory, state, `restore_saved_missing:${key}`)
    if (moveDurableSync(direct, saved) === "missing") {
      if (existsSync(old)) moveDurableSync(old, saved)
      indeterminate(directory, state, `restore_saved_missing:${key}`)
    }
    if (!directoryInventoryMatches(saved, expected)) {
      rmSync(saved, { recursive: true, force: true })
      if (existsSync(old)) moveDurableSync(old, saved)
      indeterminate(directory, state, `restore_saved_invalid:${key}`)
    }
    if (existsSync(old)) rmSync(old, { recursive: true, force: true })
    cleanupReconstructionArtifacts(rollback, key)
    return
  }
  if (!directoryUnionContains(rollback, key, target, destination)) indeterminate(directory, state, `restore_saved_invalid:${key}`)
  if (!existsSync(saved) && existsSync(target) && directoryInventoryMatches(target, expected)) {
    saveDirectory(directory, state, rollback, key, destination)
    cleanupReconstructionArtifacts(rollback, key)
    return
  }
  const rebuilt = join(rollback, `.${key}.rebuilt.${randomUUID()}`)
  try {
    rebuildDirectoryFromSources([target, ...candidates], rebuilt, expected)
  } catch (error) {
    if (error instanceof Error && error.message === "restore_saved_missing") indeterminate(directory, state, `restore_saved_missing:${key}`)
    throw error
  }
  const old = join(rollback, `.${key}.old.${randomUUID()}`)
  assertReservedLocksFree(saved)
  assertReservedLocksFree(rebuilt)
  if (existsSync(saved) && moveDurableSync(saved, old) === "missing") indeterminate(directory, state, `restore_saved_missing:${key}`)
  if (moveDurableSync(rebuilt, saved) === "missing") {
    if (existsSync(old)) moveDurableSync(old, saved)
    indeterminate(directory, state, `restore_saved_missing:${key}`)
  }
  if (!directoryInventoryMatches(saved, expected)) {
    rmSync(saved, { recursive: true, force: true })
    if (existsSync(old)) moveDurableSync(old, saved)
    indeterminate(directory, state, `restore_saved_invalid:${key}`)
  }
  if (existsSync(old)) rmSync(old, { recursive: true, force: true })
  cleanupReconstructionArtifacts(rollback, key)
}

function ensureSavedDatabaseGroup(directory: string, state: SnapshotJournal, rollback: string, key: DatabaseTargetKey, destination: SnapshotRestoreDestination): void {
  const target = state.targets![key]
  const group = savedRestoreGroupPath(rollback, key)
  const temp = savedRestoreTempPath(rollback, key)
  const expected = DATABASE_RESTORE_COMPONENTS.filter(({ component }) => restoreComponentExisted(destination, component))
  if (existsSync(group)) {
    for (const { component } of expected) {
      if (!savedComponentMatches(rollback, key, destination, component)) indeterminate(directory, state, `restore_saved_invalid:${key}:${component}`)
    }
    return
  }
  if (existsSync(temp)) {
    for (const { component } of expected) {
      if (fileGeneration(join(temp, component), destination, component) === "saved") continue
      const source = restoreComponentPath(target, component)
      if (fileGeneration(source, destination, component) !== "saved") indeterminate(directory, state, `restore_saved_missing:${key}:${component}`)
      if (moveDurableSync(source, join(temp, component)) === "missing") indeterminate(directory, state, `restore_saved_missing:${key}:${component}`)
    }
    fsyncDirectorySync(temp)
    if (moveDurableSync(temp, group) === "missing") indeterminate(directory, state, `restore_saved_missing:${key}`)
    return
  }
  if (!expected.length) return
  if (!existsSync(target)) indeterminate(directory, state, `restore_saved_missing:${key}:database`)
  for (const { component } of expected) {
    if (fileGeneration(restoreComponentPath(target, component), destination, component) !== "saved") {
      indeterminate(directory, state, `restore_destination_unknown:${key}:${component}`)
    }
  }
  saveDatabaseGroup(directory, state, rollback, key, destination)
}

/** Publishes private final images. Idempotent: public components already at final hashes are left alone. */
function publishPreparedRestore(directory: string, state: SnapshotJournal): void {
  if (!state.targets || !state.restore_plan || !state.final_staging || !state.manifest) throw new Error("restore_journal_invalid")
  normalizeRestorePlan(state)
  const rollback = join(directory, "backups", `.rollback-${state.generation}`)
  // Verify every private final image before touching a public name.
  for (const [key, name] of DATABASE_TARGETS) {
    const destination = state.restore_plan.destinations[key]
    if (!destination?.staged) continue
    const expected = state.restore_final_hashes?.[key]
    if (!expected) throw new Error("restore_final_hashes_missing")
    const target = state.targets[key]
    if (existsSync(target) && hashFileSync(target) === expected) continue
    const prepared = join(state.final_staging, "databases", name)
    if (!existsSync(prepared) || hashFileSync(prepared) !== expected) indeterminate(directory, state, `restore_final_missing:${key}`)
  }
  quarantineUnexpectedSidecars(directory, state)
  for (const [key, name] of DATABASE_TARGETS) {
    const destination = state.restore_plan.destinations[key]
    if (destination?.remove) {
      const target = state.targets[key]
      const present = existsSync(target) || existsSync(`${target}-wal`) || existsSync(`${target}-shm`)
      if (!present) {
        setRestorePhase(directory, state, key, "database", "absent")
        continue
      }
      if (!destination.existed) indeterminate(directory, state, `restore_destination_unknown:${key}:database`)
      ensureSavedDatabaseGroup(directory, state, rollback, key, destination)
      if (existsSync(target)) removeDurableSync(target)
      setRestorePhase(directory, state, key, "database", "absent")
      continue
    }
    if (!destination?.staged) continue
    const expected = state.restore_final_hashes![key]!
    const target = state.targets[key]
    if (existsSync(target) && hashFileSync(target) === expected) continue
    ensureSavedDatabaseGroup(directory, state, rollback, key, destination)
    if (existsSync(target)) indeterminate(directory, state, `restore_destination_unknown:${key}:database`)
    const prepared = join(state.final_staging, "databases", name)
    if (moveDurableSync(prepared, target) === "missing") indeterminate(directory, state, `restore_final_missing:${key}`)
    if (hashFileSync(target) !== expected) indeterminate(directory, state, `restore_destination_invalid:${key}:database`)
    setRestorePhase(directory, state, key, "database", "installed")
  }
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    const destination = state.restore_plan.destinations[key]
    if (!destination?.staged) continue
    const target = state.targets[key]
    if (!target) continue
    const expected = state.restore_final_directories?.[key]
    if (!expected) throw new Error("restore_final_directories_missing")
    const current = existsSync(target) ? inventoryDirectorySync(target) : null
    if (expected.existed ? current && sameInventory(current, expected.inventory) : !existsSync(target)) continue
    const prepared = finalDirectoryPath(state, key)
    assertReservedLocksFree(prepared)
    assertReservedLocksFree(target)
    if (destination.existed) ensureSavedDirectory(directory, state, rollback, key, destination)
    if (existsSync(target)) indeterminate(directory, state, `restore_destination_unknown:${key}`)
    if (expected.existed) {
      if (!directoryInventoryMatches(prepared, expected.inventory)) indeterminate(directory, state, `restore_final_missing:${key}`)
      mkdirSync(dirname(target), { recursive: true, mode: 0o700 })
      if (moveDurableSync(prepared, target) === "missing") indeterminate(directory, state, `restore_final_missing:${key}`)
      if (!directoryInventoryMatches(target, expected.inventory)) indeterminate(directory, state, `restore_destination_invalid:${key}`)
    }
    setRestorePhase(directory, state, key, "directory", "installed")
  }
  validateDestinationForOpen(directory, state, "final")
  verifyFinalDatabases(directory, state)
  verifyFinalDirectories(state)
  for (const db of state.manifest.databases) {
    const target = db.name === "memory.sqlite" ? state.targets.memoryDb : db.name === "hub.db" ? state.targets.hubDb : state.targets.decisionsDb
    const info = inspectDatabase(target)
    if (info.quick_check !== "ok" || info.foreign_key_check !== 0) throw new Error("restore_verify_failed")
  }
}

/** durable close after the final images are public and verified. */
function completeRestoredJournal(directory: string, state: SnapshotJournal): void {
  if (state.state !== "final_prepared") throw new Error("restore_journal_invalid")
  const complete: SnapshotJournal = { ...state, state: "restore_complete", updated_at: now() }
  journalSync(directory, complete)
  finalizeTerminalJournal(directory, complete)
}

function rollbackStagedRestore(directory: string, state: SnapshotJournal): void {
  const rollback = join(directory, "backups", `.rollback-${state.generation}`)
  if (!state.targets || !state.restore_plan) return
  normalizeRestorePlan(state)
  const plan = state.restore_plan
  if (!existsSync(rollback)) {
    let touched = false
    for (const [key] of DATABASE_TARGETS) {
      const destination = plan.destinations[key]
      if (!destination) continue
      const target = state.targets[key]
      for (const { component } of DATABASE_RESTORE_COMPONENTS) {
        if (component === "shm") continue
        const generation = fileGeneration(restoreComponentPath(target, component), destination, component)
        if (generation === "staged" || generation === "unknown") touched = true
        if (restoreComponentExisted(destination, component) && generation === "missing") touched = true
      }
    }
    for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
      const destination = plan.destinations[key]
      if (!destination) continue
      const target = state.targets[key]
      if (!target) continue
      const generation = directoryGeneration(target, destination, key)
      if (generation === "staged" || generation === "unknown") touched = true
      if (destination.existed && generation === "missing") touched = true
    }
    if (touched) indeterminate(directory, state, "restore_rollback_missing")
    return
  }
  quarantineUnexpectedSidecars(directory, state)
  const dbInPlace = prepareSavedGroups(directory, state, rollback)
  const dirInPlace = prepareSavedDirectories(directory, state, rollback)
  prevalidateSavedSets(directory, state, rollback, dbInPlace, dirInPlace)
  for (const [key] of DATABASE_TARGETS) {
    const destination = plan.destinations[key]
    if (!destination) continue
    for (const { component } of DATABASE_RESTORE_COMPONENTS) {
      restoreDatabaseComponent(directory, state, rollback, key, component, destination)
    }
  }
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    const destination = plan.destinations[key]
    if (!destination) continue
    restoreDirectoryComponent(directory, state, rollback, key, destination)
  }
  // after the saved bases are back, a WAL/SHM that appeared while restoring is
  // quarantined; only a base that does not verify blocks.
  quarantineUnexpectedSidecars(directory, state)
  verifyRollbackDestinations(directory, state)
}

function checkpointDatabase(db: DatabaseSync): void {
  const result = db.prepare("PRAGMA wal_checkpoint(TRUNCATE)").get() as { busy?: number } | undefined
  if (Number(result?.busy ?? 0) !== 0) throw new Error("snapshot_restore_checkpoint_busy")
}

function reconcileRestoredMemory(path: string, exportedAt: string): void {
  if (!existsSync(path)) return
  const db = new DatabaseSync(path)
  try {
    db.exec("BEGIN IMMEDIATE")
    const run = (table: string, sql: string) => {
      if (db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?").get(table)) db.exec(sql)
    }
    const quoted = exportedAt.replaceAll("'", "''")
    run("chat_sessions", `UPDATE chat_sessions SET key_hash='restored-'||id,lease_until=NULL,process_id=NULL,process_started=NULL,gateway_session_id=NULL,
      native_id=NULL,state='offline',closed_at=COALESCE(closed_at,'${quoted}'),capability='next_turn'`)
    run("chat_deliveries", `UPDATE chat_deliveries SET attempts=5,next_attempt_at='9999-12-31T23:59:59.999Z',
      error='restored_delivery_uncertain' WHERE handled_at IS NULL AND cancelled_at IS NULL`)
    run("chat_team_members", `UPDATE chat_team_members SET runtime=NULL,invitation_hash=NULL,invitation_expires_at=NULL,
      state=CASE WHEN state IN ('prepared','workspace_intent','workspace_created','launch_intent','accepted','unknown') THEN 'paused' ELSE state END`)
    run("chat_team_plans", `UPDATE chat_team_plans SET state='paused' WHERE state NOT IN ('completed','cancelled')`)
    run("hub_stops", `UPDATE hub_stops SET state='cancelled',terminal_reason='restored_without_process_authority',gate_owner=NULL,
      last_error_code='restored_without_process_authority',updated_at='${quoted}'
      WHERE state NOT IN ('resumed','postponed','cancelled')`)
    run("schedules", "UPDATE schedules SET state='paused',paused_by='system',next_run_at=NULL WHERE state='active'")
    run("schedule_runs", "UPDATE schedule_runs SET state='interrupted',error_code='hub_restart',next_attempt_at=NULL WHERE state IN ('pending','running','deferred')")
    run("schedule_run_attempts", `UPDATE schedule_run_attempts SET host_pid=NULL,host_started=NULL,cli_pid=NULL,cli_started=NULL,boot_id=NULL,
      state=CASE WHEN state IN ('starting','running') THEN 'orphan_unverified' ELSE state END`)
    run("schedule_deliveries", "UPDATE schedule_deliveries SET state=CASE WHEN state='sending' THEN 'uncertain' ELSE 'skipped' END,error_code=COALESCE(error_code,'hub_restart') WHERE state IN ('sending','pending')")
    run("schedule_artifacts", "UPDATE schedule_artifacts SET effects='[]',authority='unavailable'")
    run("schedule_item_states", "UPDATE schedule_item_states SET state=CASE WHEN state='dispatching' THEN 'uncertain' ELSE 'unverifiable' END WHERE state IN ('proposed','approved','dispatching')")
    run("project_automation", "UPDATE project_automation SET enabled=0,coordinator_session_id=NULL")
    run("connectors", "UPDATE connectors SET enabled=0")
    run("liveness_incidents", "UPDATE liveness_incidents SET status='resolved',resolution='restored' WHERE status='open'")
    run("settings", "DELETE FROM settings WHERE key IN ('update_hint','update_admission')")
    db.exec("COMMIT")
    checkpointDatabase(db)
  } catch (error) { try { db.exec("ROLLBACK") } catch { /* no transaction */ } throw error } finally { db.close() }
}

export function applySequenceFloor(dbPath: string, floor: SequenceFloor): void {
  if (!existsSync(dbPath)) return
  const db = new DatabaseSync(dbPath)
  try {
    const hasSequence = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='sqlite_sequence'").get()
    if (!hasSequence) return
    const state = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='p2p_sequence_state'").get()
      ? db.prepare("SELECT shared_events_seq,interhub_events_seq FROM p2p_sequence_state WHERE id=1").get() as { shared_events_seq?: number; interhub_events_seq?: number } | undefined
      : undefined
    for (const table of ["shared_events", "interhub_events"] as const) {
      const stored = Number(state?.[`${table}_seq`] ?? 0)
      const portable = Number(floor.local_seq?.[table] ?? 0)
      const desired = Math.max(Number.isSafeInteger(stored) ? stored : 0, Number.isSafeInteger(portable) ? portable : 0)
      if (desired <= 0) continue
      const maxRow = Number((db.prepare(`SELECT COALESCE(MAX(seq),0) AS seq FROM ${table}`).get() as { seq: number }).seq)
      const target = Math.max(desired, maxRow)
      const existing = db.prepare("SELECT seq FROM sqlite_sequence WHERE name=?").get(table) as { seq: number } | undefined
      if (existing) {
        if (Number(existing.seq) < target) db.prepare("UPDATE sqlite_sequence SET seq=? WHERE name=?").run(target, table)
      } else db.prepare("INSERT INTO sqlite_sequence(name,seq) VALUES(?,?)").run(table, target)
    }
  } finally {
    try { checkpointDatabase(db) } finally { db.close() }
  }
}

// Sync imports used by startup recovery (kept at the bottom to make the sync surface explicit).
import { closeSync, copyFileSync, cpSync, fstatSync, fsyncSync, lstatSync, mkdirSync, openSync, readFileSync, readSync, readdirSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs"
