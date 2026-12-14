import { createHash, createHmac, randomUUID, timingSafeEqual } from "node:crypto"
import { createReadStream, existsSync } from "node:fs"
import { lstat, mkdir, open, readFile, readdir, rename, rm, stat, statfs, writeFile } from "node:fs/promises"
import { dirname, join, relative, resolve, sep } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { Transform } from "node:stream"
import { Worker } from "node:worker_threads"
import { fileURLToPath, pathToFileURL } from "node:url"
import { constants as zlibConstants, createGunzip, createGzip, createZstdCompress, createZstdDecompress } from "node:zlib"
import type { Vault } from "./config.js"
import type { MemoryStore } from "./store.js"
import { canonical } from "./store.js"
import { backupAuthKey, backupAuthKeys, preserveOsSecret, type BackupAuthKey } from "./os-secret.js"
import type { SnapshotWorkerInput, SnapshotWorkerDone } from "./snapshot-worker.js"
import { acquireFileLock, acquireFileLockSync } from "./file-lock.js"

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
  sessions_sanitized?: number
  local_plan?: {
    version: 1
    app_version: string
    databases: Array<{ name: string; entry: string; schema_version: number; sha256: string; raw_sha256: string }>
    directories: Array<"originals" | "recordings" | "desktop-recordings">
    entries: Array<{ name: string; kind: SnapshotEntryKind; sha256: string; raw_sha256: string; raw_bytes: number }>
    versions: Array<{ original_path: string; entry: string; sha256: string; raw_sha256: string }>
  }
  excluded_recordings?: string[]
  auth?: { algorithm: "hmac-sha256"; value: string; key_id?: string }
}

export interface SnapshotJournal {
  generation: string
  backup_id: string
  state: "preparing" | "published" | "restore_prepared" | "restoring" | "restore_complete" | "rolled_back" | "failed"
  snapshot?: string
  staging?: string
  rollback?: string
  targets?: SnapshotTargets
  manifest?: SnapshotManifest
  restore_plan?: SnapshotRestorePlan
  /** Last durable component phase; recovery uses it with the on-disk group to converge. */
  restore_step?: {
    action: "install" | "rollback"
    key: string
    component: "database" | "wal" | "shm" | "done"
    updated_at: string
  }
  error?: string
  reason?: string
  authenticated?: boolean
  sessions_closed?: number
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
}

export interface SnapshotRestorePlan {
  destinations: Record<string, SnapshotRestoreDestination>
  /** Top-level entries present in each staged recordings directory. */
  recording_entries: Record<string, string[]>
}

export interface SnapshotOptions {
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

interface PayloadState { handle: Awaited<ReturnType<typeof open>>; offset: number }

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
async function fsyncDir(path: string): Promise<void> {
  const handle = await open(path, "r").catch(() => null)
  if (!handle) return
  try { await handle.sync() } finally { await handle.close() }
}
function authKey(vault: Vault, create = false): BackupAuthKey | null { return backupAuthKey(vault, create) }
function signedPayload(manifest: Omit<SnapshotManifest, "auth">): string { return canonical(manifest) }
function authenticate(manifest: Omit<SnapshotManifest, "auth">, key: Buffer): string {
  return createHmac("sha256", key).update(signedPayload(manifest)).digest("hex")
}
function verifyAuth(manifest: SnapshotManifest, key: Buffer | null): boolean {
  if (!key || manifest.auth?.algorithm !== "hmac-sha256" || !manifest.auth.value) return false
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
    if (manifest.databases.length !== SNAPSHOT_DATABASES.length) throw new Error("snapshot_manifest_invalid")
    if (manifest.total_bytes !== manifest.entries.reduce((sum, entry) => sum + entry.length, 0)) throw new Error("snapshot_manifest_invalid")
    if (manifest.total_uncompressed !== manifest.entries.reduce((sum, entry) => sum + entry.raw_bytes, 0)) throw new Error("snapshot_manifest_invalid")
    const databaseNames = manifest.databases.map(db => db?.name).sort()
    if (databaseNames.some((name, index) => name !== [...SNAPSHOT_DATABASES].sort()[index])) throw new Error("snapshot_manifest_invalid")
    for (const db of manifest.databases) {
      const entry = manifest.entries.find(item => item.name === db?.entry)
      if (!entry || entry.kind !== "database" || !db || typeof db.sha256 !== "string" || typeof db.raw_sha256 !== "string") throw new Error("snapshot_manifest_invalid")
      if (db.entry !== `databases/${db.name}`) throw new Error("snapshot_manifest_invalid")
    }
    if (manifest.sessions_sanitized !== undefined && (!Number.isSafeInteger(manifest.sessions_sanitized) || manifest.sessions_sanitized < 0)) throw new Error("snapshot_manifest_invalid")
    if (manifest.local_plan !== undefined) validateLocalPlan(manifest)
    return { manifest, dataStart: MAGIC.length + 4 + length }
  } finally { if (!existing) await handle.close() }
}
function validateLocalPlan(manifest: SnapshotManifest): void {
  const plan = manifest.local_plan
  if (!plan || plan.version !== 1 || plan.app_version !== manifest.app_version) throw new Error("snapshot_plan_invalid")
  if (!Array.isArray(plan.databases) || !Array.isArray(plan.directories) || !Array.isArray(plan.entries) || !Array.isArray(plan.versions)) throw new Error("snapshot_plan_invalid")
  if (plan.directories.length !== manifest.directories.length || plan.directories.some(directory => !manifest.directories.includes(directory))) throw new Error("snapshot_plan_invalid")
  if (plan.databases.length !== manifest.databases.length) throw new Error("snapshot_plan_invalid")
  for (const db of manifest.databases) {
    const planned = plan.databases.find(item => item?.name === db.name)
    if (!planned || planned.entry !== db.entry || planned.schema_version !== db.schema_version || planned.sha256 !== db.sha256 || planned.raw_sha256 !== db.raw_sha256) throw new Error("snapshot_plan_invalid")
  }
  const entries = new Map(manifest.entries.map(entry => [entry.name, entry]))
  if (plan.entries.length !== entries.size) throw new Error("snapshot_plan_invalid")
  const seen = new Set<string>()
  for (const planned of plan.entries) {
    const entry = entries.get(planned?.name)
    if (!entry || seen.has(planned.name) || planned.kind !== entry.kind || planned.sha256 !== entry.sha256 || planned.raw_sha256 !== entry.raw_sha256 || planned.raw_bytes !== entry.raw_bytes) throw new Error("snapshot_plan_invalid")
    seen.add(planned.name)
  }
  const versionPaths = new Set<string>()
  for (const reference of plan.versions) {
    if (!reference || typeof reference.original_path !== "string" || typeof reference.entry !== "string" || versionPaths.has(reference.original_path)) throw new Error("snapshot_plan_invalid")
    const entry = entries.get(reference.entry)
    if (!entry || entry.kind !== "original" || entry.sha256 !== reference.sha256 || entry.raw_sha256 !== reference.raw_sha256) throw new Error("snapshot_plan_invalid")
    if (safeEntryName(`originals/${reference.original_path}`).join("/") !== reference.entry) throw new Error("snapshot_plan_invalid")
    versionPaths.add(reference.original_path)
  }
}

function journalFile(directory: string, generation: string): string {
  return join(directory, "backups", `journal-${generation}.json`)
}
async function journal(directory: string, value: SnapshotJournal): Promise<void> {
  if (!SNAPSHOT_ID.test(value.generation) || !SNAPSHOT_ID.test(value.backup_id)) throw new Error("snapshot_journal_invalid")
  const dir = join(directory, "backups")
  await mkdir(dir, { recursive: true, mode: 0o700 })
  const path = journalFile(directory, value.generation), temp = `${path}.${process.pid}.${randomUUID()}.tmp`
  const handle = await open(temp, "wx", 0o600)
  try { await handle.writeFile(JSON.stringify(value)); await handle.sync() } finally { await handle.close() }
  await rename(temp, path)
  await fsyncDir(dir)
}
function journalSync(directory: string, value: SnapshotJournal): void {
  if (!SNAPSHOT_ID.test(value.generation) || !SNAPSHOT_ID.test(value.backup_id)) throw new Error("snapshot_journal_invalid")
  const dir = join(directory, "backups")
  mkdirSync(dir, { recursive: true, mode: 0o700 })
  const path = journalFile(directory, value.generation), temp = `${path}.${process.pid}.${randomUUID()}.tmp`
  const fd = openSync(temp, "wx", 0o600)
  try { writeFileSync(fd, JSON.stringify(value)); fsyncSync(fd) } finally { closeSync(fd) }
  renameSync(temp, path)
  try {
    const fd = openSync(dir, "r")
    try { fsyncSync(fd) } finally { closeSync(fd) }
  } catch { /* directory fsync is best effort on some platforms */ }
}
function readJournals(directory: string): Array<{ path: string; state: SnapshotJournal }> {
  const dir = join(directory, "backups")
  if (!existsSync(dir)) return []
  const names = readdirSync(dir).filter(name => name === "journal.json" || /^journal-[0-9a-f-]+\.json$/.test(name))
  const journals: Array<{ path: string; state: SnapshotJournal }> = []
  const states = new Set(["preparing", "published", "restore_prepared", "restoring", "restore_complete", "rolled_back", "failed"])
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
  if (readJournals(directory).some(entry => entry.state.state === "restore_prepared" || entry.state.state === "restoring")) return true
  const dir = join(directory, "backups")
  if (!existsSync(dir)) return false
  return readdirSync(dir).some(name => (/^\.restore-(?!source-)/.test(name) || name.startsWith(".rollback-")))
}
async function withSnapshotLock<T>(directory: string, action: () => Promise<T>): Promise<T> {
  const dir = join(directory, "backups")
  await mkdir(dir, { recursive: true, mode: 0o700 })
  const release = await acquireFileLock(join(dir, ".lock"))
  try { return await action() } finally { await release() }
}
function protectedSnapshots(directory: string, hubDatabase?: string): Set<string> {
  const updates = readJournals(directory)
    .filter(({ state }) => state.reason === "update" && state.state === "published" && state.snapshot)
    .sort((a, b) => b.state.updated_at.localeCompare(a.state.updated_at))
  const protectedPaths = new Set(updates[0]?.state.snapshot ? [updates[0].state.snapshot] : [])
  if (hubDatabase && existsSync(hubDatabase)) {
    let db: DatabaseSync | undefined
    try {
      db = new DatabaseSync(hubDatabase, { readOnly: true })
      const hasStops = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='hub_stops'").get()
      if (hasStops) {
        const applied = db.prepare("SELECT backup_id FROM hub_stops WHERE reason='update' AND state='applied' AND backup_id IS NOT NULL ORDER BY updated_at DESC LIMIT 1").get() as { backup_id?: string } | undefined
        if (applied?.backup_id && /^[0-9a-f-]{36}$/.test(applied.backup_id)) protectedPaths.add(join(directory, "backups", `${applied.backup_id}.ahb`))
      }
    } catch { /* an unavailable hub database must not block retention */ }
    finally { db?.close() }
  }
  return protectedPaths
}
function targets(directory: string, hubDatabase?: string, desktopRecordings?: string): SnapshotTargets {
  return {
    memoryDb: join(directory, "memory.sqlite"),
    decisionsDb: join(directory, "decisions.sqlite"),
    hubDb: hubDatabase ?? process.env.AGENTHUB_DATABASE_PATH ?? join(dirname(directory), "hub.db"),
    originals: join(directory, "originals"),
    recordings: join(directory, "recordings"),
    ...(desktopRecordings ? { desktopRecordings } : {}),
  }
}
async function listFiles(root: string): Promise<string[]> {
  const files: string[] = []
  const walk = async (dir: string) => {
    for (const entry of await readdir(dir, { withFileTypes: true })) {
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
  for (const { name } of tables) counts[name] = Number((db.prepare(`SELECT count(*) AS n FROM "${name.replaceAll('"', '""')}"`).get() as { n: number }).n)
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
function countSessions(path: string): number {
  if (!existsSync(path)) return 0
  const db = new DatabaseSync(path, { readOnly: true })
  try {
    const table = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='chat_sessions'").get()
    if (!table) return 0
    return Number((db.prepare("SELECT count(*) AS n FROM chat_sessions").get() as { n: number }).n)
  } catch { return 0 } finally { db.close() }
}

export interface PreservedCredentialReport {
  entries: Array<{ name: string; connector_id: string; at: string }>
  warnings: Array<{ name: string; error: string }>
}

function connectorIds(path: string): string[] {
  if (!existsSync(path)) return []
  const db = new DatabaseSync(path, { readOnly: true })
  try {
    const table = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='connectors'").get()
    if (!table) return []
    return (db.prepare("SELECT id FROM connectors").all() as Array<{ id: string }>).map(row => String(row.id))
  } catch { return [] } finally { db.close() }
}

function countConnectorCredentials(path: string, vault: Vault): number {
  let count = 0
  for (const id of connectorIds(path)) {
    try { if (vault.read(id)) count++ } catch { /* reported during preservation */ }
  }
  return count
}

function preserveConnectorCredentials(path: string, vault: Vault): PreservedCredentialReport {
  const report: PreservedCredentialReport = { entries: [], warnings: [] }
  for (const id of connectorIds(path)) {
    const name = `connector-${id}`
    try {
      const secret = vault.read<Record<string, unknown>>(id)
      if (!secret) continue
      preserveOsSecret(name, JSON.stringify(secret))
      report.entries.push({ name, connector_id: id, at: now() })
    } catch (error) {
      report.warnings.push({ name, error: error instanceof Error ? error.message : String(error) })
    }
  }
  vault.save("restore-preserved-credentials", { ...report, at: now() })
  return report
}

function compareCounts(expected: Record<string, number>, actual: Record<string, number>): boolean {
  const keys = new Set([...Object.keys(expected), ...Object.keys(actual)])
  for (const key of keys) if ((expected[key] ?? 0) !== (actual[key] ?? 0)) return false
  return true
}

function buildLocalPlan(manifest: Omit<SnapshotManifest, "auth">, memoryPath: string): NonNullable<SnapshotManifest["local_plan"]> {
  const entries = new Map(manifest.entries.map(entry => [entry.name, entry]))
  const db = new DatabaseSync(`${pathToFileURL(memoryPath).href}?immutable=1`, { readOnly: true })
  let rows: Array<{ original_path: string }>
  try {
    rows = db.prepare("SELECT DISTINCT original_path FROM versions").all() as Array<{ original_path: string }>
  } finally { db.close() }
  const versions: NonNullable<SnapshotManifest["local_plan"]>["versions"] = []
  const seen = new Set<string>()
  for (const row of rows) {
    if (typeof row.original_path !== "string" || !row.original_path || seen.has(row.original_path)) continue
    const entryName = safeEntryName(`originals/${row.original_path}`).join("/")
    const entry = entries.get(entryName)
    if (!entry || entry.kind !== "original") throw new Error("snapshot_restore_originals_missing")
    versions.push({ original_path: row.original_path, entry: entryName, sha256: entry.sha256, raw_sha256: entry.raw_sha256 })
    seen.add(row.original_path)
  }
  return {
    version: 1,
    app_version: manifest.app_version,
    databases: manifest.databases.map(db => ({ name: db.name, entry: db.entry, schema_version: db.schema_version, sha256: db.sha256, raw_sha256: db.raw_sha256 })),
    directories: [...manifest.directories],
    entries: manifest.entries.map(entry => ({ name: entry.name, kind: entry.kind, sha256: entry.sha256, raw_sha256: entry.raw_sha256, raw_bytes: entry.raw_bytes })),
    versions,
  }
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
  const meter = new Transform({ transform(chunk: Buffer, _encoding, callback) { raw.update(chunk); rawBytes += chunk.length; callback(null, chunk) } })
  const counter = new Transform({ transform(chunk: Buffer, _encoding, callback) { compressed.update(chunk); length += chunk.length; callback(null, chunk) } })
  const input = createReadStream(source)
  for await (const chunk of input.pipe(meter).pipe(compressor(method)).pipe(counter)) await writeAll(payload.handle, chunk as Buffer)
  payload.offset += length
  return { name, kind, offset: start, length, sha256: compressed.digest("hex"), raw_sha256: raw.digest("hex"), raw_bytes: rawBytes }
}
function sanitizeDatabase(path: string): number {
  const db = new DatabaseSync(path)
  let sessions = 0
  try {
    const tables = new Set((db.prepare("SELECT name FROM sqlite_schema WHERE type='table'").all() as Array<{ name: string }>).map(row => row.name))
    const now = new Date().toISOString()
    if (tables.has("api_tokens")) {
      const columns = new Set((db.prepare("PRAGMA table_info(api_tokens)").all() as Array<{ name: string }>).map(row => row.name))
      const assignments = ["token_hash='restored-'||id", "revoked_at=COALESCE(revoked_at,?)", "last_used_at=NULL"]
      if (columns.has("revoke_reason")) assignments.push("revoke_reason=COALESCE(revoke_reason,'restore')")
      db.prepare(`UPDATE api_tokens SET ${assignments.join(",")}`).run(now)
    }
    if (tables.has("chat_sessions")) {
      sessions = Number((db.prepare("SELECT count(*) AS n FROM chat_sessions").get() as { n: number }).n)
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
    return sessions
  } finally { db.close() }
}

export class SnapshotStore {
  readonly targets: SnapshotTargets
  constructor(readonly directory: string, readonly vault: Vault, readonly options: SnapshotOptions = {}) {
    this.targets = targets(directory, options.hubDatabase, options.desktopRecordings)
  }
  private get backups(): string { return join(this.directory, "backups") }

  async create(opts: { method?: "vacuum" | "backup"; barrier?: () => Promise<() => Promise<void>>; reason?: string } = {}): Promise<SnapshotReceipt> {
    return withSnapshotLock(this.directory, async () => {
      if (pendingRestore(this.directory)) throw new Error("snapshot_restore_pending")
      await mkdir(this.backups, { recursive: true, mode: 0o700 })
      const id = randomUUID(), generation = randomUUID(), createdAt = now()
      const finalPath = join(this.backups, `${id}.ahb`)
      const journalState: SnapshotJournal = { generation, backup_id: id, state: "preparing", snapshot: finalPath, ...(opts.reason ? { reason: opts.reason } : {}), updated_at: createdAt }
      await journal(this.directory, journalState)
      const temp = join(this.backups, `.tmp-${generation}`)
      await mkdir(temp, { recursive: true, mode: 0o700 })
      try {
        const manifest = await this.capture(temp, id, generation, createdAt, opts.barrier ?? this.options.barrier)
        const tempArchive = join(temp, `${id}.ahb.tmp`)
        await this.writeArchive(temp, tempArchive, manifest)
        await this.verify(tempArchive)
        await rename(tempArchive, finalPath)
        await fsyncDir(this.backups)
        await journal(this.directory, { ...journalState, state: "published", snapshot: finalPath, manifest, updated_at: now() })
        let retention: RetentionReport
        try { retention = await this.rotateLocked() }
        catch (error) { retention = { kept: 1, removed: [], bytes: 0, cap: this.options.retentionBytes ?? DEFAULT_CAP, excess: 0, errors: [error instanceof Error ? error.message : String(error)], quarantined: [] } }
        return { id, snapshot_id: id, generation, path: finalPath, download_url: `/api/memory/backups/${id}/download`, bytes: (await stat(finalPath)).size, created_at: createdAt, exported_at: createdAt, includes_credentials: false, compression: manifest.compression, databases: manifest.databases, counts: manifest.counts, retention }
      } catch (error) {
        await journal(this.directory, { ...journalState, state: "failed", error: error instanceof Error ? error.message : String(error), updated_at: now() }).catch(() => undefined)
        throw error
      } finally {
        await rm(temp, { recursive: true, force: true }).catch(() => undefined)
      }
    })
  }

  private async pauseDesktopRecordings(generation: string): Promise<{ release: () => Promise<void>; finalized: string[] }> {
    const directory = this.targets.desktopRecordings
    if (!directory) return { release: async () => {}, finalized: [] }
    await mkdir(directory, { recursive: true, mode: 0o700 })
    const marker = join(directory, `.backup-pause-${generation}`)
    const ack = join(directory, `.backup-paused-${generation}`)
    await writeFile(marker, JSON.stringify({ pid: process.pid, generation, at: now() }), { mode: 0o600, flag: "wx" })
    const deadline = Date.now() + CUT_TIMEOUT_MS
    while (Date.now() < deadline) {
      if (existsSync(ack)) {
        const data = await readFile(ack, "utf8").then(text => JSON.parse(text) as { generation?: unknown; finalized?: unknown }).catch(() => null)
        if (!data || data.generation !== generation || !Array.isArray(data.finalized) || data.finalized.some(id => typeof id !== "string" || !RECORDING_ID.test(id))) {
          await rm(marker, { force: true }).catch(() => undefined)
          throw new Error("desktop_recordings_pause_invalid")
        }
        return {
          finalized: [...new Set(data.finalized as string[])],
          release: async () => {
            await rm(marker, { force: true }).catch(() => undefined)
            await rm(ack, { force: true }).catch(() => undefined)
          },
        }
      }
      await new Promise(resolve => setTimeout(resolve, 25))
    }
    await rm(marker, { force: true }).catch(() => undefined)
    throw new Error("desktop_recordings_pause_unconfirmed")
  }

  private async capture(temp: string, id: string, generation: string, createdAt: string, barrier?: () => Promise<() => Promise<void>>): Promise<SnapshotManifest> {
    const compression = compressionAvailable()
    const payloadPath = join(temp, "payload.bin")
    const payloadHandle = await open(payloadPath, "w", 0o600)
    const payload: PayloadState = { handle: payloadHandle, offset: 0 }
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
      const startWorker = async () => {
        worker = new Worker(fileURLToPath(new URL("./snapshot-worker.js", import.meta.url)), {
          workerData: { targets: this.targets, temp, deadline: Date.now() + CUT_TIMEOUT_MS, desktopRecordingIds: pause.finalized } satisfies SnapshotWorkerInput,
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
        }, CUT_TIMEOUT_MS)
        worker.on("message", message => {
          if (message.type === "cut-complete") {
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
      let sessionsSanitized = 0
      for (const db of result.databases) {
        sessionsSanitized += sanitizeDatabase(db.path)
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
        format: FORMAT, version: 1, id, generation, created_at: createdAt, app_version: this.options.appVersion ?? "1.0.0",
        sqlite_version: memory?.sqlite_version ?? process.versions.sqlite ?? "unknown", compression, directories, sessions_sanitized: sessionsSanitized,
        entries, databases, counts: memory?.counts ?? {}, total_bytes: payload.offset,
        total_uncompressed: entries.reduce((sum, entry) => sum + entry.raw_bytes, 0),
        ...(result.excluded_recordings.length ? { excluded_recordings: result.excluded_recordings } : {}),
      }
      unsigned.local_plan = buildLocalPlan(unsigned, result.databases.find(db => db.name === "memory.sqlite")!.path)
      const auth = authKey(this.vault, true)
      if (!auth) throw new Error("snapshot_auth_key_unavailable")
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
      for await (const chunk of createReadStream(join(temp, "payload.bin"))) await writeAll(out, chunk as Buffer)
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
      const keys = backupAuthKeys(this.vault)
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
          }
        }
        if (length !== entry.length || hash.digest("hex") !== entry.sha256) throw new Error("snapshot_entry_hash_mismatch")
        offset += entry.length
      }
      if (dataStart + offset !== info.size) throw new Error("snapshot_trailing_data")
      return manifest
    } finally { await handle.close() }
  }

  private async verifyGood(path: string): Promise<SnapshotManifest> {
    const manifest = await this.verify(path, true)
    for (const db of manifest.databases) {
      const entry = manifest.entries.find(item => item.name === db.entry)
      if (!entry) throw new Error("snapshot_manifest_invalid")
      const temp = join(this.backups, `.verify-${manifest.generation}-${randomUUID()}-${db.name}`)
      await rm(temp, { force: true })
      await this.extractEntry(path, manifest, entry, temp)
      try {
        const info = inspectDatabase(temp)
        if (info.quick_check !== "ok" || info.foreign_key_check !== 0 || !compareCounts(db.counts, info.counts)) throw new Error("snapshot_restore_integrity_failed")
        if (db.name === "memory.sqlite") {
          verifyDatabaseVersionReferences(temp, new Set(manifest.entries.filter(entry => entry.kind === "original").map(entry => entry.name)))
        }
      } finally { await rm(temp, { force: true }).catch(() => undefined) }
    }
    return manifest
  }

  async list(): Promise<Array<{ id: string; path: string; bytes: number; created_at: string; header_valid: boolean; verified: boolean }>> {
    if (!existsSync(this.backups)) return []
    const result: Array<{ id: string; path: string; bytes: number; created_at: string; header_valid: boolean; verified: boolean }> = []
    for (const name of await readdir(this.backups)) {
      if (!name.endsWith(".ahb")) continue
      const path = join(this.backups, name)
      let headerValid = false, verified = false, id = name.slice(0, -4), createdAt = ""
      try {
        const { manifest } = await readHeader(path)
        headerValid = true
        id = manifest.id
        createdAt = manifest.created_at
        await this.verifyGood(path)
        verified = true
      } catch { /* header/body/auth/integrity not all valid */ }
      result.push({ id, path, bytes: (await stat(path)).size, created_at: createdAt, header_valid: headerValid, verified })
    }
    return result.sort((a, b) => b.created_at.localeCompare(a.created_at))
  }

  async rotate(): Promise<RetentionReport> {
    return withSnapshotLock(this.directory, () => this.rotateLocked())
  }

  private async rotateLocked(): Promise<RetentionReport> {
    const cap = this.options.retentionBytes ?? DEFAULT_CAP
    const listed = await this.list()
    const errors: string[] = [], removed: string[] = []
    const protectedIds = protectedSnapshots(this.directory, this.targets.hubDb)
    const verified = listed.filter(item => item.verified)
    const keep = new Set(verified.slice(0, KEEP).map(item => item.path))
    for (const path of protectedIds) keep.add(path)
    const restoreSnapshots = readJournals(this.directory)
      .filter(({ state }) => (state.state === "restore_prepared" || state.state === "restoring" || state.state === "restore_complete") && state.snapshot)
      .map(({ state }) => state.snapshot!)
    for (const path of restoreSnapshots) keep.add(path)
    for (const item of listed) {
      if (keep.has(item.path)) continue
      if (!item.verified) { errors.push(`No se pudo verificar ${item.id}; se conserva`); continue }
      await rm(item.path, { force: true }).then(() => removed.push(item.id), error => errors.push(`${item.id}: ${error instanceof Error ? error.message : String(error)}`))
    }
    const bytes = verified.filter(item => keep.has(item.path)).reduce((sum, item) => sum + item.bytes, 0)
    const active = readJournals(this.directory).filter(({ state }) => state.state === "restore_prepared" || state.state === "restoring" || state.state === "restore_complete")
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
      if (protectedNames.has(name)) continue
      const path = join(this.backups, name)
      const info = await lstat(path).catch(() => null)
      if (!info || info.isSymbolicLink()) continue
      if (!info.isFile() && !info.isDirectory()) continue
      if (Date.now() - info.mtimeMs < 24 * 3600_000) continue
      if (uid !== null && info.uid !== uid) continue
      await mkdir(quarantine, { recursive: true, mode: 0o700 })
      const target = join(quarantine, `${Date.now()}-${name}`)
      await rename(path, target).then(() => moved.push(target), () => undefined)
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
        }
      }
      await out.sync()
    } finally { await out.close() }
    if (bytes !== entry.raw_bytes || raw.digest("hex") !== entry.raw_sha256) throw new Error("snapshot_restore_hash_mismatch")
  }

  private async verifyStaged(staging: string, manifest: SnapshotManifest): Promise<void> {
    validateLocalPlan(manifest)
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
    const required = new Map<string, number>()
    const add = (target: string | undefined, bytes: number) => {
      if (!target || bytes <= 0) return
      required.set(target, (required.get(target) ?? 0) + bytes)
    }
    const databaseTargets: Record<string, string> = { "memory.sqlite": this.targets.memoryDb, "hub.db": this.targets.hubDb, "decisions.sqlite": this.targets.decisionsDb }
    for (const db of manifest.databases) {
      const entry = manifest.entries.find(item => item.name === db.entry)
      add(databaseTargets[db.name], entry?.raw_bytes ?? 0)
    }
    const directoryTargets: Record<string, string | undefined> = { originals: this.targets.originals, recordings: this.targets.recordings, "desktop-recordings": this.targets.desktopRecordings }
    for (const directory of manifest.directories) {
      const bytes = manifest.entries.filter(entry => entry.name.startsWith(`${directory}/`)).reduce((sum, entry) => sum + entry.raw_bytes, 0)
      add(directoryTargets[directory], bytes)
    }
    for (const [target, bytes] of required) {
      const probe = existsSync(target) ? target : dirname(target)
      const free = await statfs(probe).catch(() => null)
      if (free && free.bavail * free.bsize < bytes) throw new Error("snapshot_insufficient_space")
    }
  }

  /** Verifies, extracts and authenticates a snapshot into staging; activation happens on next startup. */
  async prepareRestore(snapshot: string, options: { allowUnauthenticated?: boolean } = {}): Promise<{ restart_required: true; generation: string; staging: string; sessions_closed: number; credentials_preserved: number; credential_warnings: Array<{ name: string; error: string }> }> {
    return withSnapshotLock(this.directory, async () => {
      if (pendingRestore(this.directory)) throw new Error("snapshot_restore_pending")
      const source = await this.stageSnapshotSource(snapshot)
      let staging: string | undefined
      try {
        let manifest: SnapshotManifest, authenticated = true
        try { manifest = await this.verify(source.path) }
        catch (error) {
          if (!options.allowUnauthenticated || backupAuthKeys(this.vault).length > 0) throw error
          manifest = await this.verify(source.path, false)
          authenticated = false
        }
        staging = join(this.backups, `.restore-${manifest.generation}`)
        if (existsSync(staging)) throw new Error("snapshot_restore_pending")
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
        const sessionsClosed = countSessions(this.targets.memoryDb)
        const credentialsPreserved = countConnectorCredentials(this.targets.memoryDb, this.vault)
        await journal(this.directory, {
          generation: manifest.generation, backup_id: manifest.id, state: "restore_prepared", snapshot: source.path, staging,
          targets: this.targets, manifest, authenticated, sessions_closed: sessionsClosed, updated_at: now(),
        })
        return { restart_required: true, generation: manifest.generation, staging, sessions_closed: sessionsClosed, credentials_preserved: credentialsPreserved, credential_warnings: [] }
      } catch (error) {
        if (staging) await rm(staging, { recursive: true, force: true }).catch(() => undefined)
        if (source.temporary) await rm(source.path, { force: true }).catch(() => undefined)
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

function quarantineMoveSync(directory: string, path: string): void {
  const quarantine = join(directory, "backups", "quarantine")
  mkdirSync(quarantine, { recursive: true, mode: 0o700 })
  const target = join(quarantine, `${Date.now()}-${path.split(sep).at(-1)}`)
  renameSync(path, target)
}

function withSnapshotLockSync<T>(directory: string, action: () => T): T {
  const dir = join(directory, "backups")
  mkdirSync(dir, { recursive: true, mode: 0o700 })
  const release = acquireFileLockSync(join(dir, ".lock"))
  try { return action() } finally { release() }
}

/** Startup recovery: discards interrupted captures and completes or rolls back a staged restore before services open. */
export function recoverSnapshotsAtStartup(directory: string, vault: Vault, options: SnapshotOptions = {}): { action: "none" | "discarded" | "restored" | "rolled_back"; error?: string; sessions_closed?: number; credentials_preserved?: number; credential_warnings?: Array<{ name: string; error: string }> } {
  return withSnapshotLockSync(directory, () => recoverSnapshotsAtStartupLocked(directory, vault, options))
}

function recoverSnapshotsAtStartupLocked(directory: string, vault: Vault, options: SnapshotOptions = {}): { action: "none" | "discarded" | "restored" | "rolled_back"; error?: string; sessions_closed?: number; credentials_preserved?: number; credential_warnings?: Array<{ name: string; error: string }> } {
  sweepOrphanPauses(options.desktopRecordings)
  const journals = readJournals(directory)
  const expectedTargets = targets(directory, options.hubDatabase, options.desktopRecordings)
  const restores = journals.filter(entry => entry.state.state === "restore_prepared" || entry.state.state === "restoring" || entry.state.state === "restore_complete")
  const pendingRestores = restores.filter(entry => entry.state.state !== "restore_complete")
  if (pendingRestores.length > 1) throw new Error("snapshot_restore_pending")
  let changed = false
  let completedSessions: number | undefined
  for (const entry of journals) {
    const state = entry.state
    const temp = join(directory, "backups", `.tmp-${state.generation}`)
    const staging = join(directory, "backups", `.restore-${state.generation}`)
    if (state.state === "preparing") {
      if (existsSync(temp)) { quarantineMoveSync(directory, temp); changed = true }
      if (state.snapshot && existsSync(state.snapshot)) { quarantineMoveSync(directory, state.snapshot); changed = true }
      journalSync(directory, { ...state, state: "failed", error: "capture_interrupted", updated_at: now() })
    } else if (state.state === "published") {
      if (existsSync(temp)) { quarantineMoveSync(directory, temp); changed = true }
    } else if (state.state === "restore_complete") {
      // The commit is durable: cleanup is idempotent and must never roll back.
      completedSessions = state.sessions_closed
      cleanupRestoreArtifacts(directory, state)
      if (state.sessions_closed !== undefined) vault.save("last-restore-report", { sessions_closed: state.sessions_closed, at: now(), snapshot: state.snapshot ?? null })
    } else if (state.state === "failed" || state.state === "rolled_back") {
      if (existsSync(staging)) { quarantineMoveSync(directory, staging); changed = true }
      const rollback = join(directory, "backups", `.rollback-${state.generation}`)
      if (existsSync(rollback)) { quarantineMoveSync(directory, rollback); changed = true }
    }
  }
  if (sweepOrphanRestoreArtifacts(directory, journals)) changed = true
  const pending = pendingRestores[0]?.state
  if (!pending) return { action: changed ? "discarded" : "none", ...(completedSessions !== undefined && changed ? { sessions_closed: completedSessions } : {}) }
  if (!pending.targets || !pending.manifest || !pending.staging) throw new Error("snapshot_restore_pending")
  validateRestoreJournal(directory, pending, expectedTargets)
  if (pending.state === "restoring") {
    if (!pending.restore_plan) throw new Error("snapshot_restore_pending")
    try { rollbackStagedRestore(directory, pending) } catch (rollbackError) {
      throw new Error(`snapshot_recovery_failed:interrupted;rollback:${rollbackError instanceof Error ? rollbackError.message : String(rollbackError)}`)
    }
    journalSync(directory, { ...pending, state: "rolled_back", error: "restore_interrupted", updated_at: now() })
    throw new Error("snapshot_recovery_failed:interrupted")
  }
  let active: SnapshotJournal = pending
  try {
    if (pending.authenticated !== false) {
      const manifest = pending.manifest
      const keys = backupAuthKeys(vault)
      const candidates = manifest.auth?.key_id ? keys.filter(item => item.generation === manifest.auth!.key_id) : keys
      if (!candidates.some(item => verifyAuth(manifest, item.key))) throw new Error("snapshot_auth_invalid")
    }
    verifyStagedSync(pending.staging, pending.manifest)
    const sessionsClosed = countSessions(pending.targets.memoryDb)
    consolidateRestoreDatabases(pending.targets)
    const preserved = preserveConnectorCredentials(pending.targets.memoryDb, vault)
    const restorePlan = buildRestorePlan(pending)
    active = { ...pending, state: "restoring", restore_plan: restorePlan, sessions_closed: sessionsClosed, updated_at: now() }
    journalSync(directory, active)
    vault.save("p2p-reconcile-pending", { at: now(), snapshot: pending.snapshot ?? null })
    applyStagedRestore(directory, active)
    const floor = vault.read<SequenceFloor>("p2p-sequence-floor") ?? {}
    const positions = vault.read<SignerPositions>("p2p-sequence-positions") ?? {}
    applySequenceFloor(join(directory, "memory.sqlite"), floor, positions)
    reconcileRestoredMemory(join(directory, "memory.sqlite"), pending.manifest.created_at)
    const complete: SnapshotJournal = { ...active, state: "restore_complete", sessions_closed: sessionsClosed, updated_at: now() }
    journalSync(directory, complete)
    vault.save("last-restore-report", { sessions_closed: sessionsClosed, credentials_preserved: preserved.entries.length, credential_warnings: preserved.warnings, at: now(), snapshot: pending.snapshot ?? null })
    try { writeFileSync(join(directory, "gateway-token-rotate"), JSON.stringify({ at: now() }), { mode: 0o600 }) } catch { /* the daemon rotates on its next start if the marker cannot be written */ }
    cleanupRestoreArtifacts(directory, complete)
    return { action: "restored", sessions_closed: sessionsClosed, credentials_preserved: preserved.entries.length, credential_warnings: preserved.warnings }
  } catch (error) {
    const committed = readJournals(directory).find(entry => entry.state.generation === pending.generation && entry.state.state === "restore_complete")
    if (committed) {
      cleanupRestoreArtifacts(directory, committed.state)
      const preserved = vault.read<PreservedCredentialReport>("restore-preserved-credentials")
      return {
        action: "restored",
        ...(committed.state.sessions_closed !== undefined ? { sessions_closed: committed.state.sessions_closed } : {}),
        ...(preserved ? { credentials_preserved: preserved.entries.length, credential_warnings: preserved.warnings } : {}),
      }
    }
    try { rollbackStagedRestore(directory, active) } catch (rollbackError) {
      throw new Error(`snapshot_recovery_failed:${error instanceof Error ? error.message : String(error)};rollback:${rollbackError instanceof Error ? rollbackError.message : String(rollbackError)}`)
    }
    journalSync(directory, { ...active, state: "rolled_back", error: error instanceof Error ? error.message : String(error), updated_at: now() })
    throw new Error(`snapshot_recovery_failed:${error instanceof Error ? error.message : String(error)}`)
  }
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
}

function fsyncDirectorySync(path: string): void {
  try {
    const fd = openSync(path, "r")
    try { fsyncSync(fd) } finally { closeSync(fd) }
  } catch { /* directory fsync is unavailable on some platforms */ }
}

/** Renames one component and persists both directory entries; file contents are synced first. */
function moveDurableSync(source: string, destination: string): void {
  if (!existsSync(source)) return
  if (lstatSync(source).isFile()) {
    const fd = openSync(source, "r")
    try { fsyncSync(fd) } finally { closeSync(fd) }
  }
  mkdirSync(dirname(destination), { recursive: true, mode: 0o700 })
  renameSync(source, destination)
  fsyncDirectorySync(dirname(source))
  fsyncDirectorySync(dirname(destination))
}

function removeDurableSync(path: string, recursive = false): void {
  rmSync(path, { force: true, recursive })
  fsyncDirectorySync(dirname(path))
}

function recordRestoreStep(directory: string, state: SnapshotJournal, action: "install" | "rollback", key: string, component: "database" | "wal" | "shm" | "done"): void {
  const at = now()
  journalSync(directory, { ...state, restore_step: { action, key, component, updated_at: at }, updated_at: at })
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
  const paths = [join(backups, `.restore-${state.generation}`), join(backups, `.rollback-${state.generation}`)]
  if (state.snapshot && resolve(dirname(state.snapshot)) === resolve(backups) && state.snapshot.split(sep).at(-1)?.startsWith(".restore-source-")) paths.push(state.snapshot)
  for (const path of paths) {
    try { rmSync(path, { recursive: true, force: true }) } catch { /* retried on next startup */ }
  }
}

function sweepOrphanPauses(directory?: string): void {
  if (!directory || !existsSync(directory)) return
  for (const name of readdirSync(directory)) {
    const match = /^\.backup-pause-(.+)$/.exec(name)
    if (!match) continue
    const marker = join(directory, name)
    const info = existsSync(marker) ? lstatSync(marker) : null
    if (!info || !info.isFile() || info.isSymbolicLink()) continue
    let data: { pid?: unknown } | null = null
    try { data = JSON.parse(readFileSync(marker, "utf8")) as { pid?: unknown } } catch { /* being written */ }
    const stale = Date.now() - info.mtimeMs > 5 * 60_000
    let alive: boolean | undefined
    if (data && typeof data.pid === "number" && Number.isSafeInteger(data.pid) && data.pid > 0) {
      try { process.kill(data.pid, 0); alive = true } catch (error) { alive = (error as NodeJS.ErrnoException).code === "EPERM" }
    }
    if (stale || alive === false) {
      rmSync(marker, { force: true })
      rmSync(join(directory, `.backup-paused-${match[1]}`), { force: true })
    }
  }
}

function sweepOrphanRestoreArtifacts(directory: string, entries: Array<{ state: SnapshotJournal }>): boolean {
  const journals = entries.map(entry => entry.state)
  const backups = join(directory, "backups")
  if (!existsSync(backups)) return false
  const restoreGenerations = new Set(journals.filter(state => state.state === "restore_prepared" || state.state === "restoring" || state.state === "restore_complete").map(state => state.generation))
  const journalGenerations = new Set(journals.map(state => state.generation))
  const sources = new Set(journals.map(state => state.snapshot).filter((path): path is string => Boolean(path && resolve(dirname(path)) === resolve(backups) && path.split(sep).at(-1)?.startsWith(".restore-source-"))))
  let moved = false
  for (const name of readdirSync(backups)) {
    const path = join(backups, name)
    let orphan = false
    const restore = /^\.restore-(.+)$/.exec(name)
    const rollback = /^\.rollback-(.+)$/.exec(name)
    const temp = /^\.tmp-(.+)$/.exec(name)
    if (restore && !name.startsWith(".restore-source-")) orphan = !restoreGenerations.has(restore[1]!)
    else if (rollback) orphan = !restoreGenerations.has(rollback[1]!)
    else if (temp) orphan = !journalGenerations.has(temp[1]!)
    else if (name.startsWith(".restore-source-")) orphan = !sources.has(path)
    if (orphan) { quarantineMoveSync(directory, path); moved = true }
  }
  return moved
}

function verifyStagedSync(staging: string, manifest: SnapshotManifest): void {
  validateLocalPlan(manifest)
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

function restoreTarget(targets: SnapshotTargets, key: string): string | undefined {
  if (key === "memoryDb") return targets.memoryDb
  if (key === "hubDb") return targets.hubDb
  if (key === "decisionsDb") return targets.decisionsDb
  if (key === "originals") return targets.originals
  if (key === "recordings") return targets.recordings
  if (key === "desktopRecordings") return targets.desktopRecordings
  return undefined
}

function destinationPresent(key: string, target: string): boolean {
  if (key === "memoryDb" || key === "hubDb" || key === "decisionsDb") return [target, `${target}-wal`, `${target}-shm`].some(path => existsSync(path))
  return existsSync(target)
}

function buildRestorePlan(state: SnapshotJournal): SnapshotRestorePlan {
  if (!state.staging || !state.targets) throw new Error("restore_journal_invalid")
  const destinations: Record<string, SnapshotRestoreDestination> = {}
  const recordingEntries: Record<string, string[]> = {}
  for (const [key, name] of DATABASE_TARGETS) {
    destinations[key] = {
      existed: destinationPresent(key, state.targets[key]),
      staged: existsSync(join(state.staging, "databases", name)),
    }
  }
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    const target = state.targets[key]
    const prefix = key === "desktopRecordings" ? "desktop-recordings" : key
    const staged = join(state.staging, prefix)
    const stagedExists = existsSync(staged)
    destinations[key] = { existed: target ? existsSync(target) : false, staged: stagedExists }
    if (key === "recordings" || key === "desktopRecordings") {
      recordingEntries[key] = stagedExists ? readdirSync(staged).sort() : []
    }
  }
  return { destinations, recording_entries: recordingEntries }
}

function applyStagedRestore(directory: string, state: SnapshotJournal): void {
  if (!state.staging || !state.targets || !state.manifest || !state.restore_plan) throw new Error("restore_journal_invalid")
  const plan = state.restore_plan
  const rollback = join(directory, "backups", `.rollback-${state.generation}`)
  if (existsSync(rollback)) throw new Error("restore_rollback_pending")
  mkdirSync(rollback, { recursive: true, mode: 0o700 })
  for (const [key, destination] of Object.entries(plan.destinations)) {
    const target = restoreTarget(state.targets, key)
    if (!target) {
      if (destination.existed) throw new Error("restore_destination_changed")
      continue
    }
    if (destinationPresent(key, target) !== destination.existed) throw new Error("restore_destination_changed")
  }
  for (const [key, name] of DATABASE_TARGETS) {
    const target = state.targets[key]
    const destination = plan.destinations[key]
    if (!destination) throw new Error("restore_journal_invalid")
    const staged = join(state.staging, "databases", name)
    if (destination.existed) {
      recordRestoreStep(directory, state, "install", key, "database")
      moveDurableSync(target, join(rollback, `${key}.db`))
      recordRestoreStep(directory, state, "install", key, "wal")
      moveDurableSync(`${target}-wal`, join(rollback, `${key}.db-wal`))
      recordRestoreStep(directory, state, "install", key, "shm")
      moveDurableSync(`${target}-shm`, join(rollback, `${key}.db-shm`))
    }
    if (destination.staged) {
      if (!existsSync(staged)) throw new Error("restore_journal_invalid")
      recordRestoreStep(directory, state, "install", key, "database")
      moveDurableSync(staged, target)
    }
  }
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    const target = state.targets[key]
    const destination = plan.destinations[key]
    if (!target || !destination) continue
    const prefix = key === "desktopRecordings" ? "desktop-recordings" : key
    const staged = join(state.staging, prefix)
    if (destination.existed) moveDurableSync(target, join(rollback, key))
    if (destination.staged) {
      if (!existsSync(staged)) throw new Error("restore_journal_invalid")
      moveDurableSync(staged, target)
    }
    if (key === "recordings" || key === "desktopRecordings") {
      const saved = join(rollback, key)
      if (!existsSync(saved)) continue
      const included = new Set(plan.recording_entries[key] ?? [])
      for (const name of readdirSync(saved)) {
        if (included.has(name)) continue
        mkdirSync(target, { recursive: true, mode: 0o700 })
        moveDurableSync(join(saved, name), join(target, name))
      }
    }
  }
  for (const db of state.manifest.databases) {
    const target = db.name === "memory.sqlite" ? state.targets.memoryDb : db.name === "hub.db" ? state.targets.hubDb : state.targets.decisionsDb
    const info = inspectDatabase(target)
    if (info.quick_check !== "ok" || info.foreign_key_check !== 0 || !compareCounts(db.counts, info.counts)) throw new Error("restore_verify_failed")
  }
}

function rollbackStagedRestore(directory: string, state: SnapshotJournal): void {
  const rollback = join(directory, "backups", `.rollback-${state.generation}`)
  if (!existsSync(rollback) || !state.targets || !state.restore_plan) return
  const plan = state.restore_plan
  for (const [key] of DATABASE_TARGETS) {
    const target = state.targets[key]
    const destination = plan.destinations[key]
    const saved = join(rollback, `${key}.db`)
    if (destination?.existed) {
      recordRestoreStep(directory, state, "rollback", key, "database")
      removeDurableSync(target)
      moveDurableSync(saved, target)
      recordRestoreStep(directory, state, "rollback", key, "wal")
      removeDurableSync(`${target}-wal`)
      moveDurableSync(`${saved}-wal`, `${target}-wal`)
      recordRestoreStep(directory, state, "rollback", key, "shm")
      removeDurableSync(`${target}-shm`)
      moveDurableSync(`${saved}-shm`, `${target}-shm`)
    } else if (destination?.staged) {
      recordRestoreStep(directory, state, "rollback", key, "done")
      removeDurableSync(target)
      removeDurableSync(`${target}-wal`)
      removeDurableSync(`${target}-shm`)
    }
  }
  for (const key of ["originals", "recordings", "desktopRecordings"] as const) {
    const target = state.targets[key]
    const destination = plan.destinations[key]
    if (!target || !destination) continue
    const saved = join(rollback, key)
    if (existsSync(saved)) {
      if ((key === "recordings" || key === "desktopRecordings") && existsSync(target)) {
        for (const name of readdirSync(target)) {
          if (!existsSync(join(saved, name))) moveDurableSync(join(target, name), join(saved, name))
        }
      }
      removeDurableSync(target, true)
      moveDurableSync(saved, target)
    } else if (!destination.existed && existsSync(target)) {
      removeDurableSync(target, true)
    }
  }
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
  } catch (error) { try { db.exec("ROLLBACK") } catch { /* no transaction */ } throw error } finally { db.close() }
}

export interface SequenceQuery {
  query<T = Record<string, unknown>>(sql: string, params?: unknown[]): Promise<T[]>
  afterCommit?(fn: () => void): void
}

export interface SequencePosition {
  at: string
  id: string
  origin_seq?: number | null
}

export interface SequenceFloor {
  /** Legacy timestamp floors; never used to set sqlite_sequence. */
  shared_events?: number
  interhub_events?: number
  /** Actual local AUTOINCREMENT high-water marks, safe to carry across a restore. */
  local_seq?: { shared_events?: number; interhub_events?: number }
}

export interface SequenceEvent {
  kind: "shared_events" | "interhub_events"
  signer: string
  at: string
  id: string
  origin_seq?: number | null
}

type SignerPositions = Record<string, { shared_events?: SequencePosition; interhub_events?: SequencePosition }>

function comparePosition(a: SequencePosition, b: SequencePosition): number {
  const aSeq = typeof a.origin_seq === "number" && Number.isSafeInteger(a.origin_seq) ? a.origin_seq : null
  const bSeq = typeof b.origin_seq === "number" && Number.isSafeInteger(b.origin_seq) ? b.origin_seq : null
  if (aSeq !== null && bSeq !== null && aSeq !== bSeq) return aSeq > bSeq ? 1 : -1
  if (a.at !== b.at) return a.at > b.at ? 1 : -1
  if (a.id !== b.id) return a.id > b.id ? 1 : -1
  return 0
}

function validPosition(value: unknown): value is SequencePosition {
  if (!value || typeof value !== "object") return false
  const position = value as SequencePosition
  return typeof position.at === "string" && typeof position.id === "string"
}

function originMillis(value: string): number {
  const parsed = Date.parse(value)
  return Number.isFinite(parsed) ? parsed : 0
}

async function hasTable(sql: SequenceQuery, table: string): Promise<boolean> {
  return (await sql.query("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=$1", [table])).length > 0
}

async function upsertPosition(sql: SequenceQuery, signer: string, kind: SequenceEvent["kind"], position: SequencePosition): Promise<boolean> {
  const current = (await sql.query<{ origin_seq: number | null; at: string; event_id: string }>(
    "SELECT origin_seq,at,event_id FROM p2p_signer_positions WHERE signer=$1 AND kind=$2", [signer, kind]))[0]
  const existing: SequencePosition | null = current ? { origin_seq: current.origin_seq, at: current.at, id: current.event_id } : null
  if (existing && comparePosition(position, existing) <= 0) return false
  await sql.query(`INSERT INTO p2p_signer_positions(signer,kind,origin_seq,at,event_id,updated_at)
    VALUES($1,$2,$3,$4,$5,now()) ON CONFLICT(signer,kind) DO UPDATE SET
      origin_seq=excluded.origin_seq,at=excluded.at,event_id=excluded.event_id,updated_at=excluded.updated_at`,
  [signer, kind, position.origin_seq ?? null, position.at, position.id])
  return true
}

function mergePosition(target: SignerPositions, signer: string, kind: SequenceEvent["kind"], position: SequencePosition): void {
  const current = target[signer] ?? {}
  const existing = current[kind]
  if (!existing || comparePosition(position, existing) > 0) current[kind] = position
  target[signer] = current
}

async function scannedPositions(sql: SequenceQuery, kind: SequenceEvent["kind"]): Promise<Array<{ signer: string; position: SequencePosition }>> {
  if (!await hasTable(sql, kind)) return []
  const rows = kind === "shared_events"
    ? await sql.query<{ signer: string; at: string; id: string; origin_seq: number | null }>("SELECT COALESCE(document->>'author','') AS signer,document->>'created_at' AS at,id,document->>'origin_seq' AS origin_seq FROM shared_events")
    : await sql.query<{ signer: string; at: string; id: string; origin_seq: number | null }>("SELECT origin_hub_id AS signer,envelope->>'occurred_at' AS at,id,envelope->>'origin_seq' AS origin_seq FROM interhub_events")
  const positions = new Map<string, SequencePosition>()
  for (const row of rows) {
    if (!row.signer || !row.at || !row.id) continue
    const position: SequencePosition = { at: row.at, id: row.id, origin_seq: row.origin_seq ?? null }
    const current = positions.get(row.signer)
    if (!current || comparePosition(position, current) > 0) positions.set(row.signer, position)
  }
  return [...positions].map(([signer, position]) => ({ signer, position }))
}

/**
 * Persists per-signer origin positions and the real local AUTOINCREMENT high-water marks in the same
 * transaction as the event insert. Vault keeps a portable copy for restore; legacy timestamp floors
 * remain for older readers but are never used as sqlite_sequence values.
 */
export async function recordSequenceFloorFrom(sql: SequenceQuery, vault: Vault, event?: SequenceEvent): Promise<{ shared_events: number; interhub_events: number }> {
  const previous = vault.read<SequenceFloor>("p2p-sequence-floor") ?? {}
  const floor = { shared_events: previous.shared_events ?? 0, interhub_events: previous.interhub_events ?? 0 }
  const stored = vault.read<Record<string, { shared_events?: number; interhub_events?: number }>>("p2p-sequence-floors") ?? {}
  const legacy: Record<string, { shared_events?: number; interhub_events?: number }> = {}
  for (const [signer, value] of Object.entries(stored)) {
    if (typeof value?.shared_events === "number" || typeof value?.interhub_events === "number") legacy[signer] = { ...value }
  }
  const positions = vault.read<SignerPositions>("p2p-sequence-positions") ?? {}
  const canPersist = await hasTable(sql, "p2p_signer_positions")
  const apply = async (signer: string, kind: SequenceEvent["kind"], position: SequencePosition) => {
    if (!signer || !position.at || !position.id) return
    const millis = originMillis(position.at)
    if (millis) {
      floor[kind] = Math.max(floor[kind], millis)
      const current = legacy[signer] ?? {}
      current[kind] = Math.max(current[kind] ?? 0, millis)
      legacy[signer] = current
    }
    mergePosition(positions, signer, kind, position)
    if (canPersist) await upsertPosition(sql, signer, kind, position)
  }
  if (event) await apply(event.signer, event.kind, { at: event.at, id: event.id, origin_seq: event.origin_seq ?? null })
  else {
    for (const kind of ["shared_events", "interhub_events"] as const) {
      for (const { signer, position } of await scannedPositions(sql, kind)) await apply(signer, kind, position)
    }
  }
  const localSeq = { shared_events: 0, interhub_events: 0 }
  for (const table of ["shared_events", "interhub_events"] as const) {
    if (!await hasTable(sql, table)) continue
    const row = (await sql.query<{ seq: number }>(`SELECT COALESCE(MAX(seq),0) AS seq FROM ${table}`))[0]
    localSeq[table] = Math.max(0, Number(row?.seq ?? 0))
  }
  if (await hasTable(sql, "p2p_sequence_state")) {
    await sql.query(`INSERT INTO p2p_sequence_state(id,shared_events_seq,interhub_events_seq,updated_at)
      VALUES(1,$1,$2,now()) ON CONFLICT(id) DO UPDATE SET
        shared_events_seq=MAX(p2p_sequence_state.shared_events_seq,excluded.shared_events_seq),
        interhub_events_seq=MAX(p2p_sequence_state.interhub_events_seq,excluded.interhub_events_seq),updated_at=excluded.updated_at`,
    [localSeq.shared_events, localSeq.interhub_events])
  }
  vault.save("p2p-sequence-floors", legacy)
  vault.save("p2p-sequence-positions", positions)
  vault.save("p2p-sequence-floor", { ...floor, local_seq: localSeq })
  return floor
}

export async function recordSequenceFloor(dbPath: string, vault: Vault): Promise<{ shared_events: number; interhub_events: number }> {
  if (!existsSync(dbPath)) return recordSequenceFloorFrom({ query: async () => [] }, vault)
  const db = new DatabaseSync(dbPath, { readOnly: true })
  try {
    return await recordSequenceFloorFrom({ query: async <T,>(sql: string, params: unknown[] = []) => db.prepare(sql).all(...(params as never[])) as T[] }, vault)
  } finally { db.close() }
}

export function applySequenceFloor(dbPath: string, floor: SequenceFloor, positions?: SignerPositions): void {
  if (!existsSync(dbPath)) return
  const db = new DatabaseSync(dbPath)
  try {
    if (positions) {
      const table = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='p2p_signer_positions'").get()
      if (table) {
        for (const [signer, kinds] of Object.entries(positions)) {
          for (const kind of ["shared_events", "interhub_events"] as const) {
            const position = kinds[kind]
            if (!validPosition(position)) continue
            const current = db.prepare("SELECT origin_seq,at,event_id FROM p2p_signer_positions WHERE signer=? AND kind=?").get(signer, kind) as { origin_seq: number | null; at: string; event_id: string } | undefined
            const existing: SequencePosition | null = current ? { origin_seq: current.origin_seq, at: current.at, id: current.event_id } : null
            if (existing && comparePosition(position, existing) <= 0) continue
            db.prepare(`INSERT INTO p2p_signer_positions(signer,kind,origin_seq,at,event_id,updated_at) VALUES(?,?,?,?,?,?)
              ON CONFLICT(signer,kind) DO UPDATE SET origin_seq=excluded.origin_seq,at=excluded.at,event_id=excluded.event_id,updated_at=excluded.updated_at`)
              .run(signer, kind, position.origin_seq ?? null, position.at, position.id, new Date().toISOString())
          }
        }
      }
    }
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
  } finally { db.close() }
}

// Sync imports used by startup recovery (kept at the bottom to make the sync surface explicit).
import { closeSync, fstatSync, fsyncSync, lstatSync, mkdirSync, openSync, readFileSync, readSync, readdirSync, renameSync, rmSync, writeFileSync } from "node:fs"