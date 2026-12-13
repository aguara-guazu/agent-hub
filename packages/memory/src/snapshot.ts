import { createHash, createHmac, randomBytes, randomUUID, timingSafeEqual } from "node:crypto"
import { createReadStream, existsSync } from "node:fs"
import { lstat, mkdir, open, readdir, rename, rm, stat, statfs } from "node:fs/promises"
import { dirname, join, relative, resolve, sep } from "node:path"
import { DatabaseSync, backup as sqliteBackup } from "node:sqlite"
import { Transform } from "node:stream"
import { constants as zlibConstants, createGunzip, createGzip, createZstdCompress, createZstdDecompress } from "node:zlib"
import type { Vault } from "./config.js"
import type { MemoryStore } from "./store.js"
import { canonical } from "./store.js"

const MAGIC = Buffer.from("AHUBSNAP1\n", "utf8")
const FORMAT = "agenthub-snapshot-v1"
const DEFAULT_CAP = 12 * 1024 ** 3
const KEEP = 3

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
  directories: Array<"originals" | "recordings">
  entries: SnapshotEntry[]
  databases: SnapshotDatabase[]
  counts: Record<string, number>
  total_bytes: number
  total_uncompressed: number
  auth?: { algorithm: "hmac-sha256"; value: string }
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
  error?: string
  updated_at: string
}

export interface SnapshotTargets {
  memoryDb: string
  hubDb: string
  decisionsDb: string
  originals: string
  recordings: string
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
async function fsyncDir(path: string): Promise<void> {
  const handle = await open(path, "r").catch(() => null)
  if (!handle) return
  try { await handle.sync() } finally { await handle.close() }
}
function authKey(vault: Vault): Buffer {
  const existing = vault.read<{ key?: string }>("backup-auth-key")
  if (existing?.key) return Buffer.from(existing.key, "base64url")
  const key = randomBytes(32)
  vault.save("backup-auth-key", { key: key.toString("base64url") })
  return key
}
function signedPayload(manifest: Omit<SnapshotManifest, "auth">): string { return canonical(manifest) }
function authenticate(manifest: Omit<SnapshotManifest, "auth">, key: Buffer): string {
  return createHmac("sha256", key).update(signedPayload(manifest)).digest("hex")
}
function verifyAuth(manifest: SnapshotManifest, key: Buffer): boolean {
  if (manifest.auth?.algorithm !== "hmac-sha256" || !manifest.auth.value) return false
  const { auth: _auth, ...unsigned } = manifest
  const expected = authenticate(unsigned, key)
  const left = Buffer.from(expected), right = Buffer.from(manifest.auth.value)
  return left.length === right.length && timingSafeEqual(left, right)
}
async function readHeader(path: string): Promise<{ manifest: SnapshotManifest; dataStart: number }> {
  const handle = await open(path, "r")
  try {
    const magic = Buffer.alloc(MAGIC.length)
    await handle.read(magic, 0, magic.length, 0)
    if (!magic.equals(MAGIC)) throw new Error("snapshot_format_invalid")
    const size = Buffer.alloc(4)
    await handle.read(size, 0, 4, MAGIC.length)
    const length = size.readUInt32LE(0)
    if (length < 2 || length > 64 * 1024 * 1024) throw new Error("snapshot_manifest_invalid")
    const data = Buffer.alloc(length)
    await handle.read(data, 0, length, MAGIC.length + 4)
    const manifest = JSON.parse(data.toString("utf8")) as SnapshotManifest
    if (manifest.format !== FORMAT || manifest.version !== 1 || !Array.isArray(manifest.entries) || !Array.isArray(manifest.databases)) throw new Error("snapshot_manifest_invalid")
    return { manifest, dataStart: MAGIC.length + 4 + length }
  } finally { await handle.close() }
}
async function journal(directory: string, value: SnapshotJournal): Promise<void> {
  const dir = join(directory, "backups")
  await mkdir(dir, { recursive: true, mode: 0o700 })
  const path = join(dir, "journal.json"), temp = `${path}.${process.pid}.tmp`
  const handle = await open(temp, "w", 0o600)
  try { await handle.writeFile(JSON.stringify(value)); await handle.sync() } finally { await handle.close() }
  await rename(temp, path)
  await fsyncDir(dir)
}
function journalSync(directory: string, value: SnapshotJournal): void {
  const dir = join(directory, "backups")
  mkdirSync(dir, { recursive: true, mode: 0o700 })
  const path = join(dir, "journal.json"), temp = `${path}.${process.pid}.tmp`
  const fd = openSync(temp, "w", 0o600)
  try { writeFileSync(fd, JSON.stringify(value)); fsyncSync(fd) } finally { closeSync(fd) }
  renameSync(temp, path)
  try {
    const fd = openSync(dir, "r")
    try { fsyncSync(fd) } finally { closeSync(fd) }
  } catch { /* directory fsync is best effort on some platforms */ }
}

function targets(directory: string, hubDatabase?: string): SnapshotTargets {
  return {
    memoryDb: join(directory, "memory.sqlite"),
    decisionsDb: join(directory, "decisions.sqlite"),
    hubDb: hubDatabase ?? process.env.AGENTHUB_DATABASE_PATH ?? join(dirname(directory), "hub.db"),
    originals: join(directory, "originals"),
    recordings: join(directory, "recordings"),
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
function sourceJournalMode(path: string): string {
  const db = new DatabaseSync(path, { readOnly: true })
  try { return String((db.prepare("PRAGMA journal_mode").get() as { journal_mode: string }).journal_mode) } finally { db.close() }
}
function inspectDatabase(path: string): Omit<SnapshotDatabase, "name" | "entry" | "sha256" | "bytes" | "raw_sha256"> {
  const db = new DatabaseSync(path, { readOnly: true })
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
async function addFile(payload: PayloadState, name: string, source: string, kind: SnapshotEntryKind, method: SnapshotCompression): Promise<SnapshotEntry> {
  const raw = createHash("sha256"), compressed = createHash("sha256")
  let rawBytes = 0, length = 0
  const start = payload.offset
  const meter = new Transform({ transform(chunk: Buffer, _encoding, callback) { raw.update(chunk); rawBytes += chunk.length; callback(null, chunk) } })
  const counter = new Transform({ transform(chunk: Buffer, _encoding, callback) { compressed.update(chunk); length += chunk.length; callback(null, chunk) } })
  const input = createReadStream(source)
  for await (const chunk of input.pipe(meter).pipe(compressor(method)).pipe(counter)) await payload.handle.write(chunk)
  payload.offset += length
  return { name, kind, offset: start, length, sha256: compressed.digest("hex"), raw_sha256: raw.digest("hex"), raw_bytes: rawBytes }
}

export class SnapshotStore {
  readonly targets: SnapshotTargets
  constructor(readonly directory: string, readonly vault: Vault, readonly options: SnapshotOptions = {}) {
    this.targets = targets(directory, options.hubDatabase)
  }
  private get backups(): string { return join(this.directory, "backups") }

  async create(opts: { method?: "vacuum" | "backup"; barrier?: () => Promise<() => Promise<void>>; reason?: string } = {}): Promise<SnapshotReceipt> {
    await mkdir(this.backups, { recursive: true, mode: 0o700 })
    const id = randomUUID(), generation = randomUUID(), createdAt = now()
    const journalState: SnapshotJournal = { generation, backup_id: id, state: "preparing", snapshot: join(this.backups, `${id}.ahb`), updated_at: createdAt }
    await journal(this.directory, journalState)
    const temp = join(this.backups, `.tmp-${generation}`)
    await mkdir(temp, { recursive: true, mode: 0o700 })
    try {
      const manifest = await this.capture(temp, id, generation, createdAt, opts.method ?? "vacuum", opts.barrier ?? this.options.barrier)
      const archive = join(this.backups, `${id}.ahb`)
      await this.writeArchive(temp, archive, manifest)
      await this.verify(archive)
      await rename(archive, join(this.backups, `${id}.ahb`))
      await journal(this.directory, { ...journalState, state: "published", snapshot: join(this.backups, `${id}.ahb`), manifest, updated_at: now() })
      let retention: RetentionReport
      try { retention = await this.rotate() }
      catch (error) { retention = { kept: 1, removed: [], bytes: 0, cap: this.options.retentionBytes ?? DEFAULT_CAP, excess: 0, errors: [error instanceof Error ? error.message : String(error)], quarantined: [] } }
      return { id, snapshot_id: id, generation, path: join(this.backups, `${id}.ahb`), download_url: `/api/memory/backups/${id}/download`, bytes: (await stat(join(this.backups, `${id}.ahb`))).size, created_at: createdAt, exported_at: createdAt, includes_credentials: false, compression: manifest.compression, databases: manifest.databases, counts: manifest.counts, retention }
    } catch (error) {
      await journal(this.directory, { ...journalState, state: "failed", error: error instanceof Error ? error.message : String(error), updated_at: now() }).catch(() => undefined)
      throw error
    } finally {
      await rm(temp, { recursive: true, force: true }).catch(() => undefined)
    }
  }

  private async capture(temp: string, id: string, generation: string, createdAt: string, method: "vacuum" | "backup", barrier?: () => Promise<() => Promise<void>>): Promise<SnapshotManifest> {
    const compression = compressionAvailable()
    const payloadPath = join(temp, "payload.bin")
    const payloadHandle = await open(payloadPath, "w", 0o600)
    const payload: PayloadState = { handle: payloadHandle, offset: 0 }
    const entries: SnapshotEntry[] = []
    const databases: SnapshotDatabase[] = []
    const run = async () => {
      const locks = await this.lockDatabases()
      try {
        await recordSequenceFloor(this.targets.memoryDb, this.vault)
        for (const [name, source] of [["memory.sqlite", this.targets.memoryDb], ["hub.db", this.targets.hubDb], ["decisions.sqlite", this.targets.decisionsDb]] as const) {
          if (!existsSync(source)) continue
          const tempDb = join(temp, name)
          const journalMode = sourceJournalMode(source)
          await this.snapshotDatabase(source, tempDb, method)
          const info = inspectDatabase(tempDb)
          const entry = await addFile(payload, `databases/${name}`, tempDb, "database", compression)
          entries.push(entry)
          databases.push({ name, entry: entry.name, sha256: entry.sha256, bytes: entry.length, raw_sha256: entry.raw_sha256, ...info, journal_mode: journalMode })
        }
        for (const [kind, root, prefix] of [["original", this.targets.originals, "originals"], ["recording", this.targets.recordings, "recordings"]] as const) {
          for (const file of await listFiles(root)) {
            const name = `${prefix}/${relative(root, file).split(sep).join("/")}`
            entries.push(await addFile(payload, name, file, kind, compression))
          }
        }
      } finally { this.unlockDatabases(locks) }
    }
    try {
      const guarded = async () => {
        const release = barrier ? await barrier() : async () => {}
        try {
          if (this.options.store) await this.options.store.db.withOriginals(run)
          else await run()
        } finally { await release() }
      }
      await guarded()
    } finally { await payloadHandle.sync(); await payloadHandle.close() }
    const memory = databases.find(db => db.name === "memory.sqlite")
    const unsigned: Omit<SnapshotManifest, "auth"> = {
      format: FORMAT, version: 1, id, generation, created_at: createdAt, app_version: this.options.appVersion ?? "1.0.0",
      sqlite_version: memory?.sqlite_version ?? process.versions.sqlite ?? "unknown", compression,
      directories: ["originals", "recordings"], entries, databases, counts: memory?.counts ?? {},
      total_bytes: payload.offset, total_uncompressed: entries.reduce((sum, entry) => sum + entry.raw_bytes, 0),
    }
    return { ...unsigned, auth: { algorithm: "hmac-sha256", value: authenticate(unsigned, authKey(this.vault)) } }
  }

  private async lockDatabases(): Promise<DatabaseSync[]> {
    const locks: DatabaseSync[] = []
    try {
      for (const file of [this.targets.memoryDb, this.targets.hubDb, this.targets.decisionsDb]) {
        if (!existsSync(file)) continue
        const db = new DatabaseSync(file, { timeout: 30_000 })
        db.exec("BEGIN IMMEDIATE")
        locks.push(db)
      }
      return locks
    } catch (error) { this.unlockDatabases(locks); throw error }
  }
  private unlockDatabases(locks: DatabaseSync[]): void {
    for (const db of locks.reverse()) {
      try { db.exec("ROLLBACK") } catch { /* already closed */ }
      try { db.close() } catch { /* already closed */ }
    }
  }
  private async snapshotDatabase(source: string, destination: string, method: "vacuum" | "backup"): Promise<void> {
    await rm(destination, { force: true })
    if (method === "backup") {
      const db = new DatabaseSync(source, { readOnly: true, timeout: 30_000 })
      try {
        db.exec("BEGIN")
        db.prepare("SELECT count(*) AS n FROM sqlite_schema").get()
        await sqliteBackup(db, destination)
        db.exec("COMMIT")
      } catch (error) { try { db.exec("ROLLBACK") } catch { /* no transaction */ } throw error }
      finally { db.close() }
      return
    }
    const db = new DatabaseSync(source, { readOnly: true, timeout: 30_000 })
    try { db.prepare("VACUUM INTO ?").run(destination) } finally { db.close() }
  }
  private async writeArchive(temp: string, destination: string, manifest: SnapshotManifest): Promise<void> {
    const body = Buffer.from(JSON.stringify(manifest))
    const header = Buffer.alloc(MAGIC.length + 4)
    MAGIC.copy(header, 0)
    header.writeUInt32LE(body.length, MAGIC.length)
    const out = await open(destination, "w", 0o600)
    try {
      await out.writeFile(header)
      await out.writeFile(body)
      for await (const chunk of createReadStream(join(temp, "payload.bin"))) await out.write(chunk)
      await out.sync()
    } finally { await out.close() }
  }

  async verify(path: string): Promise<SnapshotManifest> {
    const { manifest, dataStart } = await readHeader(path)
    if (!verifyAuth(manifest, authKey(this.vault))) throw new Error("snapshot_auth_invalid")
    const info = await stat(path)
    let offset = 0
    for (const entry of manifest.entries) {
      if (entry.offset !== offset || entry.length < 0 || dataStart + offset + entry.length > info.size) throw new Error("snapshot_entry_invalid")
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
  }

  async list(): Promise<Array<{ id: string; path: string; bytes: number; created_at: string; verified: boolean }>> {
    if (!existsSync(this.backups)) return []
    const result: Array<{ id: string; path: string; bytes: number; created_at: string; verified: boolean }> = []
    for (const name of await readdir(this.backups)) {
      if (!name.endsWith(".ahb")) continue
      const path = join(this.backups, name)
      try {
        const { manifest } = await readHeader(path)
        result.push({ id: manifest.id, path, bytes: (await stat(path)).size, created_at: manifest.created_at, verified: verifyAuth(manifest, authKey(this.vault)) })
      } catch { result.push({ id: name.slice(0, -4), path, bytes: (await stat(path)).size, created_at: "", verified: false }) }
    }
    return result.sort((a, b) => b.created_at.localeCompare(a.created_at))
  }

  async rotate(): Promise<RetentionReport> {
    const cap = this.options.retentionBytes ?? DEFAULT_CAP
    const listed = await this.list()
    const errors: string[] = [], removed: string[] = []
    const items = await Promise.all(listed.map(async item => {
      try { await this.verify(item.path); return { ...item, verified: true } }
      catch { return { ...item, verified: false } }
    }))
    const verified = items.filter(item => item.verified)
    const keep = new Set(verified.slice(0, KEEP).map(item => item.path))
    for (const item of items) {
      if (keep.has(item.path)) continue
      if (!item.verified) { errors.push(`No se pudo verificar ${item.id}; se conserva`); continue }
      await rm(item.path, { force: true }).then(() => removed.push(item.id), error => errors.push(`${item.id}: ${error instanceof Error ? error.message : String(error)}`))
    }
    const bytes = verified.filter(item => keep.has(item.path)).reduce((sum, item) => sum + item.bytes, 0)
    const quarantined = await this.quarantineTemps()
    return { kept: keep.size, removed, bytes, cap, excess: Math.max(0, bytes - cap), errors, quarantined }
  }

  /** Quarantines abandoned legacy .tmp files only after the new snapshot is verified; never touches .json backups. */
  private async quarantineTemps(): Promise<string[]> {
    const moved: string[] = []
    if (!existsSync(this.backups)) return moved
    const quarantine = join(this.backups, "quarantine")
    const uid = typeof process.getuid === "function" ? process.getuid() : null
    for (const name of await readdir(this.backups)) {
      if (!name.endsWith(".tmp") || name.startsWith(".tmp-")) continue
      const path = join(this.backups, name)
      const info = await lstat(path).catch(() => null)
      if (!info?.isFile() || info.isSymbolicLink()) continue
      if (Date.now() - info.mtimeMs < 24 * 3600_000) continue
      if (uid !== null && info.uid !== uid) continue
      await mkdir(quarantine, { recursive: true, mode: 0o700 })
      const target = join(quarantine, `${Date.now()}-${name}`)
      await rename(path, target).then(() => moved.push(target), () => undefined)
    }
    if (existsSync(quarantine)) {
      for (const name of await readdir(quarantine)) {
        const path = join(quarantine, name)
        const info = await lstat(path).catch(() => null)
        if (info?.isFile() && Date.now() - info.mtimeMs > 7 * 24 * 3600_000) await rm(path, { force: true }).catch(() => undefined)
      }
    }
    return moved
  }

  /** Verifies, extracts and authenticates a snapshot into staging; activation happens on next startup. */
  async prepareRestore(snapshot: string): Promise<{ restart_required: true; generation: string; staging: string }> {
    const manifest = await this.verify(snapshot)
    const staging = join(this.backups, `.restore-${manifest.generation}`)
    await rm(staging, { recursive: true, force: true })
    await mkdir(staging, { recursive: true, mode: 0o700 })
    const free = await statfs(staging)
    const current = await this.currentSize()
    const needed = manifest.total_uncompressed + current
    if (free.bavail * free.bsize < needed) throw new Error("snapshot_insufficient_space")
    for (const directory of manifest.directories) await mkdir(safeJoin(staging, directory), { recursive: true, mode: 0o700 })
    const { dataStart } = await readHeader(snapshot)
    for (const entry of manifest.entries) {
      const target = safeJoin(staging, entry.name)
      await mkdir(dirname(target), { recursive: true, mode: 0o700 })
      const raw = createHash("sha256")
      let bytes = 0
      const out = await open(target, "w", 0o600)
      try {
        if (entry.length > 0) {
          for await (const chunk of createReadStream(snapshot, { start: dataStart + entry.offset, end: dataStart + entry.offset + entry.length - 1 }).pipe(decompressor(manifest.compression))) {
            raw.update(chunk); bytes += (chunk as Buffer).length
            await out.write(chunk)
          }
        }
        await out.sync()
      } finally { await out.close() }
      if (bytes !== entry.raw_bytes || raw.digest("hex") !== entry.raw_sha256) throw new Error("snapshot_restore_hash_mismatch")
    }
    for (const db of manifest.databases) {
      const path = safeJoin(staging, db.entry)
      const info = inspectDatabase(path)
      if (info.quick_check !== "ok" || info.foreign_key_check !== 0 || !compareCounts(db.counts, info.counts)) throw new Error("snapshot_restore_integrity_failed")
    }
    await journal(this.directory, {
      generation: manifest.generation, backup_id: manifest.id, state: "restore_prepared", snapshot, staging,
      targets: this.targets, manifest, updated_at: now(),
    })
    return { restart_required: true, generation: manifest.generation, staging }
  }

  private async currentSize(): Promise<number> {
    let total = 0
    for (const path of [this.targets.memoryDb, this.targets.hubDb, this.targets.decisionsDb, this.targets.originals, this.targets.recordings]) {
      if (!existsSync(path)) continue
      const info = await lstat(path)
      if (info.isFile()) total += info.size
      else for (const file of await listFiles(path)) total += (await stat(file)).size
    }
    return total
  }
}

/** Startup recovery: undoes an unpublished capture or applies a fully staged restore before any service opens. */
export function recoverSnapshotsAtStartup(directory: string, vault: Vault, _options: SnapshotOptions = {}): { action: "none" | "discarded" | "restored" | "rolled_back"; error?: string } {
  const path = join(directory, "backups", "journal.json")
  if (!existsSync(path)) return { action: "none" }
  let state: SnapshotJournal
  try { state = JSON.parse(readFileSync(path, "utf8")) as SnapshotJournal } catch { return { action: "none" } }
  if (state.state === "preparing") {
    if (state.snapshot) rmSync(state.snapshot, { force: true })
    rmSync(join(directory, "backups", `.tmp-${state.generation}`), { recursive: true, force: true })
    journalSync(directory, { ...state, state: "failed", error: "capture_interrupted", updated_at: new Date().toISOString() })
    return { action: "discarded" }
  }
  if (state.state !== "restore_prepared" && state.state !== "restoring") return { action: "none" }
  try {
    journalSync(directory, { ...state, state: "restoring", updated_at: new Date().toISOString() })
    applyStagedRestore(directory, state)
    if (state.staging) rmSync(state.staging, { recursive: true, force: true })
    const floor = vault.read<{ shared_events?: number; interhub_events?: number }>("p2p-sequence-floor") ?? {}
    applySequenceFloor(join(directory, "memory.sqlite"), floor)
    vault.save("p2p-reconcile-pending", { at: new Date().toISOString(), snapshot: state.snapshot ?? null })
    journalSync(directory, { ...state, state: "restore_complete", updated_at: new Date().toISOString() })
    return { action: "restored" }
  } catch (error) {
    rollbackStagedRestore(directory, state)
    journalSync(directory, { ...state, state: "rolled_back", error: error instanceof Error ? error.message : String(error), updated_at: new Date().toISOString() })
    return { action: "rolled_back", error: error instanceof Error ? error.message : String(error) }
  }
}

function applyStagedRestore(directory: string, state: SnapshotJournal): void {
  if (!state.staging || !state.targets || !state.manifest) throw new Error("restore_journal_invalid")
  const rollback = join(directory, "backups", `.rollback-${state.generation}`)
  if (existsSync(rollback)) throw new Error("restore_rollback_pending")
  mkdirSync(rollback, { recursive: true, mode: 0o700 })
  const move = (source: string, destination: string) => {
    if (!existsSync(source)) return
    mkdirSync(dirname(destination), { recursive: true, mode: 0o700 })
    renameSync(source, destination)
  }
  const installed: string[] = []
  try {
    for (const [key, target] of [["memoryDb", state.targets.memoryDb], ["hubDb", state.targets.hubDb], ["decisionsDb", state.targets.decisionsDb]] as const) {
      const name = key === "memoryDb" ? "memory.sqlite" : key === "hubDb" ? "hub.db" : "decisions.sqlite"
      const staged = join(state.staging, "databases", name)
      move(target, join(rollback, `${key}.db`))
      for (const suffix of ["-wal", "-shm"]) move(`${target}${suffix}`, join(rollback, `${key}.db${suffix}`))
      if (existsSync(staged)) { move(staged, target); installed.push(target) }
    }
    for (const key of ["originals", "recordings"] as const) {
      const target = state.targets[key]
      move(target, join(rollback, key))
      const staged = join(state.staging, key)
      if (existsSync(staged)) { move(staged, target); installed.push(target) }
      else { mkdirSync(target, { recursive: true, mode: 0o700 }); installed.push(target) }
    }
    for (const db of state.manifest.databases) {
      const target = db.name === "memory.sqlite" ? state.targets.memoryDb : db.name === "hub.db" ? state.targets.hubDb : state.targets.decisionsDb
      const info = inspectDatabase(target)
      if (info.quick_check !== "ok" || info.foreign_key_check !== 0 || !compareCounts(db.counts, info.counts)) throw new Error("restore_verify_failed")
    }
    reconcileRestoredMemory(state.targets.memoryDb, state.manifest.created_at)
  } catch (error) {
    for (const target of installed) rmSync(target, { recursive: true, force: true })
    for (const [key, target] of [["memoryDb", state.targets.memoryDb], ["hubDb", state.targets.hubDb], ["decisionsDb", state.targets.decisionsDb]] as const) {
      const saved = join(rollback, `${key}.db`)
      if (existsSync(saved)) move(saved, target)
      for (const suffix of ["-wal", "-shm"]) {
        const extra = join(rollback, `${key}.db${suffix}`)
        if (existsSync(extra)) move(extra, `${target}${suffix}`)
      }
    }
    for (const key of ["originals", "recordings"] as const) {
      const saved = join(rollback, key)
      if (existsSync(saved)) move(saved, state.targets[key])
    }
    throw error
  }
  rmSync(rollback, { recursive: true, force: true })
}

function rollbackStagedRestore(directory: string, state: SnapshotJournal): void {
  const rollback = join(directory, "backups", `.rollback-${state.generation}`)
  if (!existsSync(rollback) || !state.targets) return
  for (const [key, target] of [["memoryDb", state.targets.memoryDb], ["hubDb", state.targets.hubDb], ["decisionsDb", state.targets.decisionsDb]] as const) {
    const saved = join(rollback, `${key}.db`)
    if (existsSync(saved)) { rmSync(target, { force: true }); renameSync(saved, target) }
    for (const suffix of ["-wal", "-shm"]) {
      const extra = join(rollback, `${key}.db${suffix}`)
      if (existsSync(extra)) { rmSync(`${target}${suffix}`, { force: true }); renameSync(extra, `${target}${suffix}`) }
    }
  }
  for (const key of ["originals", "recordings"] as const) {
    const saved = join(rollback, key)
    if (existsSync(saved)) { rmSync(state.targets[key], { recursive: true, force: true }); renameSync(saved, state.targets[key]) }
  }
  rmSync(rollback, { recursive: true, force: true })
}

function reconcileRestoredMemory(path: string, exportedAt: string): void {
  if (!existsSync(path)) return
  const db = new DatabaseSync(path)
  try {
    db.exec("BEGIN IMMEDIATE")
    const run = (table: string, sql: string) => {
      if (db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?").get(table)) db.exec(sql)
    }
    run("chat_sessions", `UPDATE chat_sessions SET lease_until=NULL,process_id=NULL,process_started=NULL,gateway_session_id=NULL,
      native_id=NULL,state='offline',closed_at=COALESCE(closed_at,'${exportedAt.replaceAll("'", "''")}'),capability='next_turn'`)
    run("chat_deliveries", `UPDATE chat_deliveries SET attempts=5,next_attempt_at='9999-12-31T23:59:59.999Z',
      error='restored_delivery_uncertain' WHERE handled_at IS NULL AND cancelled_at IS NULL AND notified_at IS NULL`)
    run("chat_deliveries", `UPDATE chat_deliveries SET error='restored_delivery_uncertain' WHERE handled_at IS NULL AND cancelled_at IS NULL`)
    run("hub_stops", `UPDATE hub_stops SET state='cancelled',terminal_reason='restored_without_process_authority',gate_owner=NULL,
      last_error_code='restored_without_process_authority',updated_at='${exportedAt.replaceAll("'", "''")}'
      WHERE state NOT IN ('resumed','postponed','cancelled')`)
    run("schedules", "UPDATE schedules SET state='paused',paused_by='system',next_run_at=NULL WHERE state='active'")
    run("schedule_runs", "UPDATE schedule_runs SET state='interrupted',error_code='hub_restart',next_attempt_at=NULL WHERE state IN ('pending','running','deferred')")
    run("liveness_incidents", "UPDATE liveness_incidents SET status='resolved',resolution='restored' WHERE status='open'")
    run("settings", "DELETE FROM settings WHERE key='update_hint'")
    db.exec("COMMIT")
  } catch (error) { try { db.exec("ROLLBACK") } catch { /* no transaction */ } throw error } finally { db.close() }
}

/** Raises the local P2P sequence floor outside the snapshot set and persists it in Vault. */
export async function recordSequenceFloor(dbPath: string, vault: Vault): Promise<{ shared_events: number; interhub_events: number }> {
  const previous = vault.read<{ shared_events?: number; interhub_events?: number }>("p2p-sequence-floor") ?? {}
  const floor = { shared_events: previous.shared_events ?? 0, interhub_events: previous.interhub_events ?? 0 }
  if (existsSync(dbPath)) {
    const db = new DatabaseSync(dbPath, { readOnly: true })
    try {
      for (const table of ["shared_events", "interhub_events"] as const) {
        try { floor[table] = Math.max(floor[table], Number((db.prepare(`SELECT COALESCE(MAX(seq),0) AS seq FROM ${table}`).get() as { seq: number }).seq)) } catch { /* table absent */ }
      }
    } finally { db.close() }
  }
  vault.save("p2p-sequence-floor", floor)
  return floor
}

export function applySequenceFloor(dbPath: string, floor: { shared_events?: number; interhub_events?: number }): void {
  if (!existsSync(dbPath)) return
  const db = new DatabaseSync(dbPath)
  try {
    for (const table of ["shared_events", "interhub_events"] as const) {
      const seq = Math.max(0, Number(floor[table] ?? 0))
      try {
        db.exec(`CREATE TABLE IF NOT EXISTS sqlite_sequence(name TEXT PRIMARY KEY, seq INTEGER)`)
        db.prepare("INSERT INTO sqlite_sequence(name,seq) VALUES(?,?) ON CONFLICT(name) DO UPDATE SET seq=MAX(seq,excluded.seq)").run(table, seq)
      } catch { /* table has no AUTOINCREMENT */ }
    }
  } finally { db.close() }
}

// Sync imports used by startup recovery (kept at the bottom to make the sync surface explicit).
import { closeSync, fsyncSync, mkdirSync, openSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs"