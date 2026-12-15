// One-way import of a PostgreSQL memory (schema versions 1–4) into a SQLite image.
// The PostgreSQL cluster, its data directory and the `database` credential are never modified.
// The image is built in a private sibling file and describes itself through a provenance row:
// nothing outside the image tracks whether an import is complete.
import { createHash, randomUUID } from "node:crypto"
import { execFile } from "node:child_process"
import { closeSync, existsSync, fsyncSync, linkSync, lstatSync, mkdirSync, openSync, readFileSync, readdirSync, rmSync, unlinkSync, writeSync, type BigIntStats } from "node:fs"
import { open } from "node:fs/promises"
import { promisify } from "node:util"
import { inspectNativeProcess } from "@agenthub/gateway"
import { dirname, join, resolve } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { pathToFileURL } from "node:url"
import pg from "pg"
import type { Vault } from "./config.js"
import { MemoryDatabase, storageConverter } from "./database.js"
import { LEGACY_IMPORT_KEY } from "./legacy-marker.js"
import { fsyncDirectorySync, renameWithRetrySync } from "./durable-fs.js"
import { acquireFileLock, acquireFileLocks } from "./file-lock.js"
import { restoreStateBlock } from "./restore-state.js"
import { recoverSnapshotsAtStartup } from "./snapshot.js"
import { startManagedDatabase, stopManagedDatabase } from "./runtime.js"

export const DATABASE_FILE = "memory.sqlite"
/** Fixed temporary of the 0.15.12 importer, which does not take the import mutex. */
const OLD_WORKER_TEMP = "memory.sqlite.migrating"
const STAGING_PREFIX = "memory.sqlite.legacy-"
const STAGING_NAME = /^memory\.sqlite\.legacy-[0-9a-f-]{36}(?:-wal|-shm|-journal)?$/
const SIDECARS = ["-wal", "-shm", "-journal"] as const
const TOMB_MARK = "reserva.json"
const TOMB_KIND = "agenthub-legacy-import-reservation"
const START_PARENT = process.ppid
const PROVENANCE_KEY = LEGACY_IMPORT_KEY
/** State file of 0.15.12. It is only evidence on the cold path, when no database exists. */
const LEGACY_STATE_FILE = "migration.json"
const PROVENANCE_VERSION = 1
const MUTEX_TIMEOUT_MS = 600_000
const EXCLUSIVE_TIMEOUT_MS = 60_000
/** link(2) failures that mean "this filesystem cannot hard link": publication falls back to rename. */
const LINK_UNSUPPORTED = new Set(["EXDEV", "EPERM", "ENOTSUP", "EOPNOTSUPP"])
const RETRY_DELAY_MS = 5 * 60_000
/** Insertion order satisfies foreign keys; checks are also deferred and verified at the end. */
const TABLES = ["entities", "connectors", "sources", "versions", "identities", "fragments", "fragment_projects", "links", "evidence", "link_evidence",
  "embeddings", "entity_embeddings", "collection_records", "record_evidence", "rules", "rule_runs", "jobs", "settings", "changes",
  "tasks", "task_evidence", "task_events", "agent_sessions", "agent_notes"] as const
const BATCH = 2000
/** Columns added to SQLite after PostgreSQL was retired: the source never had them and they stay NULL. */
const SQLITE_ONLY_COLUMNS: Readonly<Record<string, readonly string[]>> = { tasks: ["assignee_account_id", "due_at"] }
const introducedIn = (table: string) => table === "entity_embeddings" ? 2
  : ["tasks", "task_evidence", "task_events", "agent_sessions", "agent_notes"].includes(table) ? 3 : 1

export interface MigrationState {
  state: "running" | "failed" | "completed"
  started_at: string; updated_at: string; attempts: number
  table?: string; copied: number; total: number
  tables: Record<string, number>
  error?: string; detail?: string; next_attempt_at?: string
  /** Evidence of an earlier import without a database: waits for an explicit retry instead of importing on its own. */
  action_required?: boolean
  /** The diagnosis comes from activity or from a reading that failed: there is nothing to authorize, only to wait. */
  blocking?: boolean
}

/** Row written by the last transaction of the import; the verified image carries its own origin. */
interface Provenance {
  version: number
  source: "postgres"
  attempt: string
  /** Hash of host, port and database name. Credentials never take part. */
  fingerprint: string
  schema_version: number
  tables: Record<string, number>
  imported_at: string
}

export function databaseFile(directory: string): string { return join(directory, DATABASE_FILE) }
export function legacyDatabaseUrl(vault: Vault): string | null {
  return process.env.AGENTHUB_MEMORY_DATABASE_URL || vault.read<{ url: string }>("database")?.url || null
}
export type DataFileState = "absent" | "empty" | "database"
/**
 * Strict view of the public name, by lstat: a link, a special file or an I/O error blocks instead of
 * reading as "nothing there". Absent or empty with an orphan -wal, -shm or -journal blocks too, since
 * pages that only live there would be lost by creating a new database.
 */
export function inspectDataFile(directory: string): DataFileState {
  const info = lstatOrNull(databaseFile(directory))
  if (info && (info.isSymbolicLink() || !info.isFile())) throw conflict("El archivo de la memoria no es un archivo regular", "no_regular")
  if (info && info.size > 0n) return "database"
  for (const suffix of SIDECARS) if (lstatOrNull(`${databaseFile(directory)}${suffix}`)) throw conflict("Hay archivos auxiliares de SQLite sin su base", suffix)
  return info ? "empty" : "absent"
}
/** An empty file (opened too early by someone else) does not count as a database. */
function hasDatabase(directory: string): boolean { return inspectDataFile(directory) === "database" }
export function needsMigration(directory: string, vault: Vault): boolean {
  return !hasDatabase(directory) && Boolean(legacyDatabaseUrl(vault))
}

/** Progress and retry schedule live in memory: a new process starts from the image on disk. */
const progress = new Map<string, MigrationState>()
const active = new Map<string, Promise<MigrationState>>()
const progressKey = (directory: string) => resolve(directory)
const touch = (state: MigrationState) => { state.updated_at = new Date().toISOString() }

export function migrationState(directory: string): MigrationState | null {
  const state = progress.get(progressKey(directory))
  return state ? { ...state, tables: { ...state.tables } } : null
}
/**
 * What a diagnosis saw: the digest of the whole evidence set and the effective origin of the PostgreSQL
 * that was validated. A blocking diagnosis (activity, or activity that cannot be read) is never authorizable.
 */
interface Binding { digest: string; origin: string | null; blocking?: boolean }
/** A retry that answers a diagnosis is a one-use authorization with exactly that binding. */
const authorizations = new Map<string, Binding>()
const diagnosed = new Map<string, Binding>()

/**
 * Lets the next worker iteration retry a failed migration. For an evidence diagnosis it grants the one-use
 * authorization only if the evidence is exactly what the diagnosis saw; otherwise it refuses and the
 * diagnosis stands.
 */
export type RetryOutcome = "granted" | "not_applicable" | "blocking" | "changed"
export async function requestMigrationRetry(directory: string): Promise<RetryOutcome> {
  const key = progressKey(directory)
  const state = progress.get(key)
  if (state?.state !== "failed") return "not_applicable"
  if (state.action_required) {
    const seen = diagnosed.get(key)
    if (!seen || seen.blocking || !seen.origin) return "blocking"
    try {
      const current = collectEvidence(directory)
      const activity = collectActivity(directory)
      if (activity.activity.length || activity.indeterminate.length) return "blocking"
      if (evidenceDigest(current) !== seen.digest) return "changed"
    } catch { return "blocking" }
    authorizations.set(key, seen)
  }
  state.next_attempt_at = new Date().toISOString()
  touch(state)
  return "granted"
}
export function migrationDue(directory: string): boolean {
  const key = progressKey(directory)
  const state = progress.get(key)
  if (state?.state !== "failed") return true
  if (state.action_required && !authorizations.has(key)) return false
  return !state.next_attempt_at || Date.parse(state.next_attempt_at) <= Date.now()
}

/** Last FATAL line of the managed cluster log: the actionable reason when PostgreSQL does not start. */
async function postgresFailure(directory: string): Promise<string | undefined> {
  const path = join(directory, "postgres.log")
  if (!existsSync(path)) return undefined
  const file = await open(path, "r")
  try {
    const { size } = await file.stat()
    const length = Math.min(size, 16_384), buffer = Buffer.alloc(length)
    await file.read(buffer, 0, length, size - length)
    return buffer.toString("utf8").split("\n").reverse().find(line => line.includes("FATAL:"))?.replace(/^.*FATAL:\s*/, "")
  } finally { await file.close() }
}

function importMutex(directory: string): string { return join(directory, "backups", ".legacy-migration.lock") }
function stagingFile(directory: string, attempt: string): string { return join(directory, `${STAGING_PREFIX}${attempt}`) }

function present(path: string): boolean {
  try { lstatSync(path); return true } catch (error) {
    // Only ENOENT and ENOTDIR are absence; EIO or EPERM must not read as "nothing there".
    const code = (error as NodeJS.ErrnoException).code
    if (code === "ENOENT" || code === "ENOTDIR") return false
    throw error
  }
}

/** Activity this recent in a 0.15.12 state file or temporary means its importer may still be running. */
const LIVE_WINDOW_MS = 10 * 60_000
const EVIDENCE_LIMIT = 5000
const STAMP_SHA_LIMIT = 1_048_576
/** Lock files of the Hub itself, including the import mutex this very attempt holds. */
const LOCK_ENTRY = /^\..*\.lock(\.sqlite)?(-wal|-shm|-journal)?$/

const evidenceDigest = (found: Map<string, string>): string =>
  createHash("sha256").update([...found].map(([label, stamp]) => `${label}=${stamp}`).sort().join("\n")).digest("hex")

/** Type, identity, size, both change times and, for small regular files, the content hash. */
function entryStamp(path: string): string {
  try {
    const info = lstatSync(path, { bigint: true })
    let sha = ""
    if (info.isFile() && info.size < BigInt(STAMP_SHA_LIMIT)) { try { sha = createHash("sha256").update(readFileSync(path)).digest("hex") } catch { sha = "ilegible" } }
    const type = info.isDirectory() ? "d" : info.isFile() ? "f" : info.isSymbolicLink() ? "l" : "o"
    return `${type}:${info.dev}:${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}:${sha}`
  } catch (error) { return `error:${(error as NodeJS.ErrnoException).code ?? "?"}` }
}

function walkEvidence(root: string, prefix: string, found: Map<string, string>, budget: { left: number }): void {
  let names: string[]
  try { names = readdirSync(root) } catch (error) { found.set(`${prefix} ilegible`, `error:${(error as NodeJS.ErrnoException).code ?? "?"}`); return }
  for (const name of names) {
    if (prefix === "backups" && LOCK_ENTRY.test(name)) continue
    if (--budget.left < 0) { found.set("backups: más entradas que el límite", "truncado"); return }
    const path = join(root, name), label = `${prefix}/${name}`
    found.set(label, entryStamp(path))
    let directoryEntry = false
    try { directoryEntry = lstatSync(path).isDirectory() } catch { /* the stamp already carries the error */ }
    if (directoryEntry) walkEvidence(path, label, found, budget)
  }
}

/**
 * Evidence is a rule of existence over the memory's namespace, decided with lstat and readdir and never by
 * reading content: any memory.sqlite* entry (except an empty memory.sqlite, our staging and the reservation
 * of the attempt in course), any migration.json* entry in any form, restore markers and diagnostics, and any
 * entry at all under backups, recursively, quarantine included. If a listing or an lstat fails, that is
 * evidence too. Content only goes into the stamp, so that any change is a different set.
 * A false positive costs a click; a false negative costs data.
 */
function collectEvidence(directory: string, ownAttempt?: string): Map<string, string> {
  const found = new Map<string, string>()
  let names: string[] = []
  try { names = readdirSync(directory) } catch (error) { found.set("directorio de datos ilegible", `error:${(error as NodeJS.ErrnoException).code ?? "?"}`); return found }
  for (const name of names) {
    const path = join(directory, name)
    if (name === "backups") {
      walkEvidence(path, "backups", found, { left: EVIDENCE_LIMIT })
    } else if (name.startsWith(DATABASE_FILE)) {
      if (name === DATABASE_FILE) {
        let empty = false
        try { const info = lstatSync(path); empty = info.isFile() && info.size === 0 } catch { /* kept as evidence */ }
        if (empty) continue
      } else if (STAGING_NAME.test(name)) {
        try { if (lstatSync(path).isFile() && lstatSync(path).nlink === 1) continue } catch { /* kept as evidence */ }
      } else if (name === OLD_WORKER_TEMP) {
        const tomb = readTomb(directory)
        if (tomb.kind === "own" && tomb.attempt === ownAttempt) continue
      }
      found.set(name, entryStamp(path))
    } else if (name.startsWith(LEGACY_STATE_FILE) || name === "restore-diagnostics.json" || /\.restore\.json(\.tmp)?$/.test(name)) {
      found.set(name, entryStamp(path))
    }
  }
  return found
}

/**
 * Whether another importer may be running now, read from the content of the 0.15.12 files. 0.15.12 records
 * no pid or lock: the only liveness signal is the updated_at it rewrites with each batch and the mtime of its
 * files. Each file has its own probe. A reading that fails, or dates that do not add up, leave the activity
 * INDETERMINATE: that blocks and is not authorizable.
 */
function collectActivity(directory: string): { activity: string[]; indeterminate: string[] } {
  const activity: string[] = [], indeterminate: string[] = []
  const now = Date.now()
  const probe = (name: string) => {
    const path = join(directory, name)
    try {
      const info = lstatOrNull(path)
      if (!info) return
      const mtime = Number(info.mtimeNs / 1_000_000n)
      if (mtime > now + 60_000) { indeterminate.push(`${name}: fecha futura`); return }
      if (now - mtime < LIVE_WINDOW_MS) activity.push(`${name} reciente`)
      if (!info.isFile() || name === OLD_WORKER_TEMP || name.startsWith(`${OLD_WORKER_TEMP}-`)) return
      const text = readFileSync(path, "utf8")
      let value: { state?: unknown; updated_at?: unknown }
      try { value = (JSON.parse(text) ?? {}) as typeof value } catch { return }
      if (value.state !== "running") return
      const updated = typeof value.updated_at === "string" ? Date.parse(value.updated_at) : Number.NaN
      if (Number.isNaN(updated) || updated > now + 60_000) indeterminate.push(`${name}: en curso sin fecha coherente`)
      else if (now - updated < LIVE_WINDOW_MS) activity.push(`${name}: en curso`)
    } catch (error) { indeterminate.push(`${name} no se pudo leer (${(error as NodeJS.ErrnoException).code ?? "?"})`) }
  }
  for (const name of [LEGACY_STATE_FILE, `${LEGACY_STATE_FILE}.tmp`]) probe(name)
  for (const suffix of ["", ...SIDECARS]) {
    const name = `${OLD_WORKER_TEMP}${suffix}`
    // Our own reservation is a directory with our mark; only anything else counts as activity of another importer.
    if (suffix === "" && readTomb(directory).kind === "own") continue
    probe(name)
  }
  return { activity, indeterminate }
}

/** A pending restore is resolved before any import decision; the restored image is then respected as it is. */
function resolvePendingRestore(directory: string, vault: Vault): void {
  const target = databaseFile(directory)
  if (!restoreStateBlock(target)) return
  try {
    recoverSnapshotsAtStartup(directory, vault, { hubDatabase: process.env.AGENTHUB_DATABASE_PATH, desktopRecordings: process.env.AGENTHUB_RECORDINGS_DIR, consumer: "memory" })
  } catch (error) {
    throw failure("No se pudo resolver la restauración pendiente; la importación espera", error instanceof Error ? error.message : String(error))
  }
  const still = restoreStateBlock(target)
  if (still) throw failure("Hay una restauración pendiente; la importación espera", still)
}

/** Under the import mutex no live attempt exists, so any staging name left behind is abandoned. */
function removeAbandonedStaging(directory: string): void {
  for (const name of readdirSync(directory)) {
    if (!STAGING_NAME.test(name)) continue
    // A staging with a second name is the public file's alias, not debris.
    const info = lstatOrNull(join(directory, name))
    if (info && info.nlink === 1n) rmSync(join(directory, name), { force: true })
  }
}
function removeStaging(directory: string, attempt: string): void {
  const file = stagingFile(directory, attempt)
  for (const suffix of ["", ...SIDECARS]) rmSync(`${file}${suffix}`, { force: true })
}

function fsyncFile(path: string): void {
  const fd = openSync(path, "r+")
  try { fsyncSync(fd) } finally { closeSync(fd) }
}

/**
 * Effective PostgreSQL origin: host, port and database as the driver will resolve them, including ?host=.
 * A DSN that is not a URL has no origin we can compare, so it cannot be authorized.
 */
function sourceOrigin(url: string): string | null {
  try {
    const parsed = new URL(url), query = parsed.searchParams
    return [parsed.hostname, parsed.port || query.get("port") || "5432", decodeURIComponent(parsed.pathname) || query.get("dbname") || "", query.get("host") ?? "", query.get("hostaddr") ?? ""].join("|")
  } catch { return null }
}
function sourceFingerprint(url: string): string {
  return createHash("sha256").update(sourceOrigin(url) ?? "opaque").digest("hex").slice(0, 32)
}

function failure(message: string, detail?: string): Error { return Object.assign(new Error(message), detail ? { detail } : {}) }

/** PostgreSQL types accepted for each declared SQLite type; anything else aborts before a row is copied. */
const SOURCE_TYPES: Readonly<Record<string, readonly string[]>> = {
  TEXT: ["text", "uuid"], TIMESTAMP: ["timestamptz"], JSON: ["jsonb", "_uuid"],
  INTEGER: ["int4", "int8"], BOOLEAN: ["bool"], BLOB: ["vector"],
}
/**
 * Converter that checks type and value before storageConverter runs, so a BOOLEAN that arrives as the
 * text "false" cannot be stored as 1. Errors name the column and the JavaScript type, never the value.
 */
function columnConverter(label: string, declared: string, udt: string): (value: unknown) => unknown {
  const kind = declared.toUpperCase()
  const column = label.slice(label.indexOf(".") + 1)
  // Array and vector types belong to specific columns, not to the whole family.
  const special = (udt === "_uuid" && column !== "project_ids") || (udt === "vector" && column !== "embedding")
  if (special || !SOURCE_TYPES[kind]?.includes(udt)) throw failure(`Tipo incompatible en la columna ${label}`, `SQLite ${declared}, PostgreSQL ${udt}`)
  const convert = storageConverter(kind)
  const reject = (value: unknown): never => { throw failure(`Valor inesperado en la columna ${label}`, `${kind} recibió ${value === null ? "null" : typeof value}`) }
  return value => {
    if (value === null) return convert(value)
    switch (kind) {
      case "TEXT": return typeof value === "string" ? convert(value) : reject(value)
      case "TIMESTAMP": return typeof value === "string" && !Number.isNaN(Date.parse(value)) ? convert(value) : reject(value)
      case "JSON": return value === undefined ? reject(value) : convert(value)
      case "BOOLEAN": return typeof value === "boolean" ? convert(value) : reject(value)
      case "INTEGER": {
        const number = typeof value === "string" && /^-?\d{1,18}$/.test(value) ? Number(value) : value
        return typeof number === "number" && Number.isSafeInteger(number) ? convert(number) : reject(value)
      }
      default: {
        // vector::text arrives as "[1,2,3]"; the parsed array goes to the converter as it is.
        let parsed: unknown
        try { parsed = typeof value === "string" ? JSON.parse(value) : value } catch { return reject(value) }
        return Array.isArray(parsed) && parsed.length > 0 && parsed.every(item => typeof item === "number" && Number.isFinite(item)) ? convert(parsed) : reject(value)
      }
    }
  }
}

/**
 * Leaves the staging file as one self-contained image: no readers, journal mode DELETE (or a
 * verified TRUNCATE checkpoint when SQLite keeps WAL), no sidecar files, contents on disk.
 */
function sealImage(file: string): void {
  const db = new DatabaseSync(file, { timeout: 5_000 })
  try {
    const checkpoint = db.prepare("PRAGMA wal_checkpoint(TRUNCATE)").get() as { busy: number; log: number; checkpointed: number }
    if (checkpoint.busy !== 0 || checkpoint.log > checkpoint.checkpointed) throw failure("El checkpoint de la copia no terminó", JSON.stringify(checkpoint))
    db.prepare("PRAGMA journal_mode=DELETE").get()
  } finally { db.close() }
  for (const suffix of SIDECARS) if (present(`${file}${suffix}`)) throw failure("La copia dejó archivos auxiliares abiertos", suffix)
  fsyncFile(file)
  fsyncDirectorySync(dirname(file))
}

/** Reopens the sealed file read-only and immutable, so verification cannot create or change anything. */
function verifyImage(file: string, expected: Provenance): void {
  const db = new DatabaseSync(`${pathToFileURL(file).href}?immutable=1`, { readOnly: true })
  try {
    const mode = String((db.prepare("PRAGMA journal_mode").get() as { journal_mode: string }).journal_mode).toLowerCase()
    if (mode !== "delete" && mode !== "wal") throw failure("La copia quedó con un modo de journal inesperado", mode)
    const row = db.prepare("SELECT value FROM settings WHERE key=?").get(PROVENANCE_KEY) as { value: string } | undefined
    if (!row) throw failure("La copia no tiene su fila de procedencia")
    if (JSON.stringify(JSON.parse(row.value)) !== JSON.stringify(expected)) throw failure("La fila de procedencia no coincide con este intento")
    const check = (db.prepare("PRAGMA quick_check").get() as { quick_check: string }).quick_check
    if (check !== "ok") throw failure("La verificación de integridad falló", check)
    const violations = db.prepare("SELECT * FROM pragma_foreign_key_check LIMIT 5").all()
    if (violations.length) throw failure("La copia tiene referencias inconsistentes", JSON.stringify(violations))
  } finally { db.close() }
  for (const suffix of SIDECARS) if (present(`${file}${suffix}`)) throw failure("La verificación dejó archivos auxiliares", suffix)
}

/**
 * Copies PostgreSQL into `memory.sqlite.legacy-<attempt>` and returns the stamp of the sealed, verified file.
 * The file is not published here. The caller holds the import mutex and no data lock: the
 * MemoryDatabase handle is closed before anything waits for an exclusive.
 */
async function importToStaging(directory: string, url: string, attempt: string, state: MigrationState, signal?: AbortSignal): Promise<FileStamp> {
  const staging = stagingFile(directory, attempt)
  // O_EXCL: the name belongs to this attempt, and an existing file is never adopted.
  closeSync(openSync(staging, "wx", 0o600))
  let source: pg.Client | null = null
  let target: MemoryDatabase | null = null
  let transaction = false
  let verified = false
  try {
    try { await startManagedDatabase(directory, true) } catch { /* the connection attempt below reports the reason */ }
    source = new pg.Client({ connectionString: url, connectionTimeoutMillis: 5000, options: "-c search_path=agenthub_memory,public", application_name: "agenthub-memory-migration" })
    source.on("error", () => undefined)
    try { await source.connect() } catch (error) {
      const fatal = await postgresFailure(directory)
      throw failure("No se pudo iniciar o conectar el PostgreSQL anterior", fatal ?? (error instanceof Error ? error.message : String(error)))
    }
    // timestamptz as ISO-8601 UTC, the format SQLite stores and compares.
    const types = { getTypeParser: (oid: number, format?: any) => oid === 1184 ? (value: string) => new Date(value).toISOString() : pg.types.getTypeParser(oid, format) }
    const client = source
    const query = async <T = Record<string, any>>(text: string, values: unknown[] = []) => (await client.query({ text, values, types })).rows as T[]
    // One snapshot for schema, counts and every row.
    await query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
    transaction = true
    const existing = new Set((await query<{ table_name: string }>("SELECT table_name FROM information_schema.tables WHERE table_schema='agenthub_memory' AND table_type='BASE TABLE'")).map(r => r.table_name))
    if (!existing.has("schema_versions")) throw new Error("La base PostgreSQL no contiene el esquema de memoria esperado (agenthub_memory)")
    const versions = await query<{ version: number }>("SELECT version FROM agenthub_memory.schema_versions ORDER BY version")
    const schemaVersion = versions.at(-1)?.version ?? 0
    if (schemaVersion < 1 || schemaVersion > 4 || versions.length !== schemaVersion || versions.some((row, index) => row.version !== index + 1)) {
      throw new Error("La versión del esquema PostgreSQL no es compatible o su historial está incompleto (se admiten versiones 1–4)")
    }
    const tables = TABLES.filter(table => introducedIn(table) <= schemaVersion)
    const missing = tables.filter(table => !existing.has(table))
    if (missing.length) throw new Error(`El esquema PostgreSQL está incompleto; faltan tablas: ${missing.join(", ")}`)
    const unexpected = [...existing].filter(table => table !== "schema_versions" && !tables.some(expected => expected === table))
    if (unexpected.length) throw new Error(`El esquema PostgreSQL contiene tablas incompatibles con su versión: ${unexpected.join(", ")}`)
    for (const table of tables) state.tables[table] = (await query<{ n: number }>(`SELECT count(*)::int AS n FROM ${table}`))[0]!.n
    state.total = Object.values(state.tables).reduce((a, b) => a + b, 0)
    touch(state)

    target = new MemoryDatabase(staging, { readers: 1 })
    await target.migrate()
    await target.execute("PRAGMA foreign_keys=OFF")
    const sourceColumns = await query<{ table_name: string; column_name: string; udt_name: string }>(
      "SELECT table_name,column_name,udt_name FROM information_schema.columns WHERE table_schema='agenthub_memory' AND is_generated='NEVER'")
    for (const table of tables) {
      signal?.throwIfAborted()
      const expected = (await target.query<{ name: string; type: string }>(`SELECT name,type FROM pragma_table_info('${table}') WHERE name<>'rid'`))
        .filter(column => !(table === "tasks" && column.name === "external_site" && schemaVersion < 4) && !SQLITE_ONLY_COLUMNS[table]?.includes(column.name))
      const actual = sourceColumns.filter(column => column.table_name === table).map(column => column.column_name)
      const missingColumns = expected.filter(column => !actual.includes(column.name))
      const extraColumns = actual.filter(name => !expected.some(column => column.name === name))
      if (missingColumns.length || extraColumns.length) throw new Error(`Columnas incompatibles en la tabla PostgreSQL ${table}; faltan: ${missingColumns.map(c => c.name).join(", ") || "ninguna"}; desconocidas: ${extraColumns.join(", ") || "ninguna"}`)
      const names = expected.map(c => c.name)
      const converters = expected.map(c => columnConverter(`${table}.${c.name}`, c.type, sourceColumns.find(column => column.table_name === table && column.column_name === c.name)!.udt_name))
      const insert = `INSERT INTO ${table}(${names.map(n => `"${n}"`).join(",")}) VALUES(${names.map((_, i) => `$${i + 1}`).join(",")})`
      const select = `SELECT ${names.map(n => table.endsWith("embeddings") && n === "embedding" ? "embedding::text AS embedding" : `"${n}"`).join(",")} FROM ${table}`
      state.table = table
      await query(`DECLARE migration_rows NO SCROLL CURSOR FOR ${select}`)
      for (;;) {
        signal?.throwIfAborted()
        const rows = await query(`FETCH ${BATCH} FROM migration_rows`)
        if (!rows.length) break
        const values = rows.map(row => names.map((name, i) => converters[i]!(row[name])))
        await target.transaction(sql => sql.many(insert, values))
        state.copied += rows.length
        touch(state)
      }
      await query("CLOSE migration_rows")
    }
    await query("COMMIT")
    transaction = false
    // Leases belonged to the PostgreSQL-era worker; the job runs again under the new one.
    await target.query("UPDATE jobs SET state='queued',lease_until=NULL,lease_owner=NULL,updated_at=now() WHERE state='running'")
    for (const table of tables) {
      const copied = (await target.query<{ n: number }>(`SELECT count(*) AS n FROM ${table}`))[0]!.n
      if (copied !== state.tables[table]) throw failure("La copia no coincide con el origen", `${table}: ${copied} de ${state.tables[table]} filas`)
    }
    const provenance: Provenance = { version: PROVENANCE_VERSION, source: "postgres", attempt, fingerprint: sourceFingerprint(url),
      schema_version: schemaVersion, tables: { ...state.tables }, imported_at: new Date().toISOString() }
    // Last write of the image, after every check that needs the source counts.
    await target.query("INSERT INTO settings(key,value) VALUES($1,$2)", [PROVENANCE_KEY, JSON.stringify(provenance)])
    // Close order: client first (the snapshot is no longer needed), then every SQLite handle.
    // A failed close of the client blocks publication; the finally block still retries it.
    await source.end(); source = null
    await target.close(); target = null
    sealImage(staging)
    verifyImage(staging, provenance)
    verified = true
    return stampOf(lstatSync(staging, { bigint: true }))
  } finally {
    if (source) {
      if (transaction) await source.query("ROLLBACK").catch(() => undefined)
      await source.end().catch(() => undefined)
    }
    await target?.close().catch(() => undefined)
    if (!verified) removeStaging(directory, attempt)
  }
}

/** What the sealed staging file looked like when it was verified; held in memory, never persisted. */
interface FileStamp { dev: bigint; ino: bigint; size: bigint; mtimeNs: bigint }
const stampOf = (info: BigIntStats): FileStamp => ({ dev: info.dev, ino: info.ino, size: info.size, mtimeNs: info.mtimeNs })

function lstatOrNull(path: string): BigIntStats | null {
  try { return lstatSync(path, { bigint: true }) } catch (error) {
    // Only ENOENT is absence; any other error blocks the decision.
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
}
/** Physical equality. A zero dev or ino (some Windows volumes) proves nothing. */
function sameFile(left: BigIntStats, right: BigIntStats): boolean {
  return left.ino !== 0n && left.dev !== 0n && left.ino === right.ino && left.dev === right.dev
}
function conflict(message: string, detail?: string): Error {
  return Object.assign(failure(message, detail), { code: "legacy_import_conflict" })
}

/** The public name must be free: no entry at all, and no orphan -wal, -shm or -journal without a base. */
function assertTargetAbsent(target: string): void {
  // Sidecars first: with a -wal even an empty base may hold pages that only live there.
  for (const suffix of SIDECARS) if (lstatOrNull(`${target}${suffix}`)) throw conflict("Hay archivos auxiliares de SQLite sin su base", suffix)
  const info = lstatOrNull(target)
  if (info) throw conflict("Ya existe un archivo en el destino de la memoria", info.isFile() ? "memory.sqlite" : "no_regular")
}

/**
 * Under the exclusive, a regular zero-byte file with no sidecar is the same as no file. It is recorded in the
 * reservation's mark and moved inside the reservation, where it stays until a verified publication. There
 * is no reversal: after a cut it is still inside the reservation.
 */
function moveEmptyIntoTomb(directory: string, target: string, attempt: string): { path: string; dev: bigint; ino: bigint } | null {
  const info = lstatOrNull(target)
  if (!info?.isFile() || info.size !== 0n) return null
  for (const suffix of SIDECARS) if (lstatOrNull(`${target}${suffix}`)) return null
  const tombPath = join(directory, OLD_WORKER_TEMP), name = `empty-${attempt}`
  const tomb = readTomb(directory)
  if (tomb.kind !== "own" || tomb.attempt !== attempt) throw conflict("No está la reserva de este intento para guardar el archivo vacío")
  writeMark(tombPath, { version: 1, kind: TOMB_KIND, attempt, empty: { name, dev: String(info.dev), ino: String(info.ino) } }, true)
  renameWithRetrySync(target, join(tombPath, name))
  fsyncDirectorySync(tombPath)
  fsyncDirectorySync(directory)
  return { path: join(tombPath, name), dev: info.dev, ino: info.ino }
}

/** Only after a verified publication, and only the very file that was moved in. */
function dropMovedEmpty(directory: string, moved: { path: string; dev: bigint; ino: bigint }): void {
  const info = lstatOrNull(moved.path)
  if (info?.isFile() && info.size === 0n && info.nlink === 1n && info.dev === moved.dev && info.ino === moved.ino) {
    rmSync(moved.path, { force: true })
    fsyncDirectorySync(join(directory, OLD_WORKER_TEMP))
  }
}

/** Right before the link the evidence must be exactly what the attempt started with: anything new, changed or gone aborts. */
function revalidateEvidence(directory: string, startDigest: string, attempt: string): void {
  const activity = collectActivity(directory)
  if (activity.activity.length || activity.indeterminate.length) throw conflict("Otra importación está en curso sobre estos datos", [...activity.activity, ...activity.indeterminate].join("; "))
  if (evidenceDigest(collectEvidence(directory, attempt)) !== startDigest) throw conflict("La evidencia sobre estos datos cambió antes de publicar")
}

function assertStagingIntact(staging: string, stamp: FileStamp): void {
  const info = lstatOrNull(staging)
  if (!info?.isFile() || info.nlink !== 1n) throw conflict("El staging verificado ya no es un archivo regular único")
  const now = stampOf(info)
  if (now.dev !== stamp.dev || now.ino !== stamp.ino || now.size !== stamp.size || now.mtimeNs !== stamp.mtimeNs) throw conflict("El staging verificado cambió antes de publicarse")
  for (const suffix of SIDECARS) if (lstatOrNull(`${staging}${suffix}`)) throw conflict("El staging verificado tiene archivos auxiliares", suffix)
}

/**
 * Publishes `staging` as `target`: link, directory fsync, alias unlink, directory fsync. The
 * name only ever refers to a complete file. Filesystems without hard links get one rename after
 * the caller re-checked absence and the staging; a rename that crosses devices aborts and never copies.
 */
function publishFile(directory: string, staging: string, target: string, stamp: FileStamp): void {
  try { linkSync(staging, target) } catch (error) {
    if (!LINK_UNSUPPORTED.has((error as NodeJS.ErrnoException).code ?? "")) throw error
    assertTargetAbsent(target)
    assertStagingIntact(staging, stamp)
    renameWithRetrySync(staging, target, () => { assertTargetAbsent(target); assertStagingIntact(staging, stamp) })
    fsyncDirectorySync(directory)
    return
  }
  fsyncDirectorySync(directory)
  unlinkSync(staging)
  fsyncDirectorySync(directory)
}

function unresolved(detail: string): Error {
  return Object.assign(failure("La memoria tiene más de un nombre y no se pudo comprobar cuál retirar", detail), { code: "legacy_publication_unresolved" })
}

/**
 * Reads the physical outcome of an interrupted publish. The directory fsync comes first and must succeed;
 * the alias goes only after a proof made after that fsync and right before the unlink: both names are one
 * regular file with nlink=2, and it is the file whose identity was captured when the staging was sealed.
 * Any doubt leaves both names in place.
 */
function settlePublication(directory: string, staging: string, target: string, stamp: FileStamp): "absent" | "published" {
  const published = lstatOrNull(target)
  if (!published) return "absent"
  if (!published.isFile()) throw conflict("El destino de la memoria no es un archivo regular")
  const ours = (info: BigIntStats) => info.dev === stamp.dev && info.ino === stamp.ino && stamp.ino !== 0n && stamp.dev !== 0n
  if (!lstatOrNull(staging)) {
    if (!ours(published)) throw conflict("Otro proceso publicó una memoria durante la importación")
    fsyncDirectorySync(directory)
    return "published"
  }
  fsyncDirectorySync(directory)
  const proof = () => {
    const current = lstatOrNull(target), alias = lstatOrNull(staging)
    return Boolean(current?.isFile() && alias?.isFile() && current.nlink === 2n && alias.nlink === 2n && ours(current) && sameFile(current, alias))
  }
  if (!proof()) throw unresolved("el destino no es el staging verificado con dos nombres")
  unlinkSync(staging)
  fsyncDirectorySync(directory)
  return "published"
}

/** An image that did not become public is rebuilt from PostgreSQL. A staging that is the public file's second name stays for recovery. */
function discardUnpublished(directory: string, attempt: string): void {
  try {
    const staging = lstatOrNull(stagingFile(directory, attempt)), published = lstatOrNull(databaseFile(directory))
    // A staging with a second name, or any doubt about its identity, is never discarded.
    if (staging && staging.nlink === 1n && !(published && sameFile(published, staging))) removeStaging(directory, attempt)
  } catch { /* the next attempt clears abandoned staging names under the mutex */ }
}

/**
 * Decides and publishes under the data exclusive. The shared lock is never held while waiting
 * for it: the staging handle was closed before this point.
 */
async function publishStaging(directory: string, attempt: string, stamp: FileStamp, startDigest: string, binding: Binding, signal?: AbortSignal): Promise<void> {
  const target = databaseFile(directory), staging = stagingFile(directory, attempt)
  const release = await acquireFileLocks([target], { timeoutMs: EXCLUSIVE_TIMEOUT_MS })
  let moved: ReturnType<typeof moveEmptyIntoTomb> = null
  try {
    const blocked = restoreStateBlock(target)
    if (blocked) throw failure("Hay una restauración pendiente; la importación espera", blocked)
    moved = moveEmptyIntoTomb(directory, target, attempt)
    assertTargetAbsent(target)
    assertStagingIntact(staging, stamp)
    // Immediately before the link: a 0.15.12 importer must have its .migrating to reach its own rename.
    revalidateEvidence(directory, startDigest, attempt)
    await assertNoForeignHub(directory, binding)
    assertStillOwned(signal)
    try { publishFile(directory, staging, target, stamp) } catch (error) {
      // Inspect by name and by file identity before deciding; a published file is never undone.
      if (settlePublication(directory, staging, target, stamp) === "absent") throw error
    }
    if (moved) dropMovedEmpty(directory, moved)
  } finally { await release().catch(() => undefined) }
}

const ATTEMPT_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/

/** The attempt the public image was built by, read from its own provenance row without touching it. */
function publishedAttempt(target: string): string | null {
  let db: DatabaseSync | null = null
  try {
    db = new DatabaseSync(`${pathToFileURL(target).href}?immutable=1`, { readOnly: true })
    const row = db.prepare("SELECT value FROM settings WHERE key=?").get(PROVENANCE_KEY) as { value: string } | undefined
    const attempt = (JSON.parse(row?.value ?? "null") as { attempt?: unknown } | null)?.attempt
    return typeof attempt === "string" && ATTEMPT_ID.test(attempt) ? attempt : null
  } catch { return null } finally { try { db?.close() } catch { /* read-only handle */ } }
}

/**
 * A cut between link and unlink leaves the database with two names. Before anything opens it, the
 * alias is retired only when the file's own provenance names the attempt, the alias carries exactly
 * `memory.sqlite.legacy-<that attempt>`, and both names are physically the same regular file, checked
 * under the exclusive and again right before the unlink. Without that proof nothing is deleted.
 */
export async function recoverPublication(directory: string): Promise<void> {
  const target = databaseFile(directory)
  // Links, special files and orphan sidecars stop here, before anything opens or creates a database.
  inspectDataFile(directory)
  const first = lstatOrNull(target)
  if (!first || first.nlink < 2n) return
  const releaseMutex = await acquireFileLock(importMutex(directory), { timeoutMs: MUTEX_TIMEOUT_MS })
  try {
    const release = await acquireFileLocks([target], { timeoutMs: EXCLUSIVE_TIMEOUT_MS })
    try {
      inspectDataFile(directory)
      const published = lstatOrNull(target)
      if (!published || published.nlink < 2n) return
      // With sidecars the base may differ from its immutable reading, so recovery does not guess.
      for (const suffix of SIDECARS) if (lstatOrNull(`${target}${suffix}`)) throw unresolved(`sidecar ${suffix} junto a una base con dos nombres`)
      const attempt = published.nlink === 2n ? publishedAttempt(target) : null
      if (!attempt) throw unresolved(`nlink=${published.nlink}; sin procedencia de importación`)
      const alias = join(directory, `${STAGING_PREFIX}${attempt}`)
      // The link must be durable before its alias goes away; a failed fsync leaves both names.
      fsyncDirectorySync(directory)
      // Proof after the fsync and right before the unlink, bound to the inode read at the start.
      const current = lstatOrNull(target), other = lstatOrNull(alias)
      if (!(current?.isFile() && other?.isFile() && current.nlink === 2n && sameFile(current, published) && sameFile(current, other))) {
        throw unresolved(`nlink=${published.nlink}; no existe el alias exacto del intento`)
      }
      unlinkSync(alias)
      fsyncDirectorySync(directory)
    } finally { await release().catch(() => undefined) }
  } finally { await releaseMutex().catch(() => undefined) }
}

function needsAction(message: string, detail: string, binding?: Binding): Error {
  return Object.assign(failure(message, detail), { actionRequired: true, binding })
}

/**
 * The reservation: a DIRECTORY named like the 0.15.12 temporary file. That importer removes it with a
 * non-recursive rmSync, which cannot remove a directory, and cannot open one as SQLite, so it never imports
 * while the reservation exists. It stays after publishing as a tombstone: with a lost database it is
 * evidence for both importers. Only the mark of the attempt in course counts as ours.
 */
function readTomb(directory: string): { kind: "absent" } | { kind: "own"; attempt: string } | { kind: "foreign" } {
  const path = join(directory, OLD_WORKER_TEMP)
  const info = lstatOrNull(path)
  if (!info) return { kind: "absent" }
  if (!info.isDirectory()) return { kind: "foreign" }
  try {
    // The mark, and at most an empty database file moved in by an attempt of ours.
    const entries = readdirSync(path)
    if (!entries.includes(TOMB_MARK) || !lstatOrNull(join(path, TOMB_MARK))?.isFile() || entries.some(name => name !== TOMB_MARK && !/^empty-[0-9a-f-]{36}$/.test(name))) return { kind: "foreign" }
    const mark = JSON.parse(readFileSync(join(path, TOMB_MARK), "utf8")) as { version?: unknown; kind?: unknown; attempt?: unknown }
    return mark.version === 1 && mark.kind === TOMB_KIND && typeof mark.attempt === "string" && ATTEMPT_ID.test(mark.attempt) ? { kind: "own", attempt: mark.attempt } : { kind: "foreign" }
  } catch { return { kind: "foreign" } }
}

/** The mark is written whole to a temporary name and renamed over the old one, with fsync of file and directory. */
function writeMark(tombDirectory: string, value: Record<string, unknown>, replace: boolean): void {
  const mark = join(tombDirectory, TOMB_MARK), temp = `${mark}.tmp`
  const fd = openSync(replace ? temp : mark, "wx", 0o600)
  try { writeSync(fd, JSON.stringify(value)); fsyncSync(fd) } finally { closeSync(fd) }
  if (replace) renameWithRetrySync(temp, mark)
  fsyncDirectorySync(tombDirectory)
}

function reserveTomb(directory: string, attempt: string): "created" | "reused" {
  const path = join(directory, OLD_WORKER_TEMP)
  let created = true
  try { mkdirSync(path, { mode: 0o700 }) } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error
    if (readTomb(directory).kind !== "own") throw needsAction("Hay algo que no es de esta versión en el lugar de la reserva de la importación. No se borra ni se adopta: revisalo y cerrá cualquier versión anterior de Agent Hub.", OLD_WORKER_TEMP)
    created = false
  }
  try {
    const mark = join(path, TOMB_MARK)
    if (!created) rmSync(mark, { force: true })
    writeMark(path, { version: 1, kind: TOMB_KIND, attempt }, false)
    fsyncDirectorySync(path)
    fsyncDirectorySync(directory)
  } catch (error) {
    if (created) rmSync(path, { recursive: true, force: true })
    throw error
  }
  return created ? "created" : "reused"
}

/** A failed attempt that never published gives its fresh reservation back. */
function releaseTomb(directory: string, attempt: string): void {
  try {
    const tomb = readTomb(directory)
    // A reservation holding an empty database moved in by this attempt is kept: the file lives only there.
    const holdsEmpty = readdirSync(join(directory, OLD_WORKER_TEMP)).some(name => name.startsWith("empty-"))
    if (tomb.kind === "own" && tomb.attempt === attempt && !holdsEmpty && !lstatOrNull(databaseFile(directory))) {
      rmSync(join(directory, OLD_WORKER_TEMP), { recursive: true, force: true })
      fsyncDirectorySync(directory)
    }
  } catch { /* a leftover reservation of ours is evidence the next attempt reads */ }
}

/** A cut during the copy leaves our mark of attempt X and its staging, with no database: the staging goes and the mark is rewritten. */
function recoverInterruptedReservation(directory: string): void {
  const tomb = readTomb(directory)
  if (tomb.kind !== "own") return
  const staging = lstatOrNull(stagingFile(directory, tomb.attempt))
  if (!staging?.isFile() || staging.nlink !== 1n) return
  removeStaging(directory, tomb.attempt)
  // A reservation holding an empty database stays: it is the only place that file lives.
  if (readdirSync(join(directory, OLD_WORKER_TEMP)).some(name => name.startsWith("empty-"))) return
  rmSync(join(directory, OLD_WORKER_TEMP), { recursive: true, force: true })
  fsyncDirectorySync(directory)
}

const run = promisify(execFile)
/**
 * Core or worker processes of another Agent Hub (a server.js or worker.js of the product outside our own
 * process tree). Enumeration is by ps on macOS and Linux and by CIM on Windows; each hit is confirmed with
 * the platform helper, whose birth identity proves the process is live.
 */
async function foreignHubProcesses(): Promise<string[]> {
  let rows: Array<{ pid: number; ppid: number; command: string }>
  if (process.platform === "win32") {
    const script = "ConvertTo-Json -Compress -InputObject @(Get-CimInstance Win32_Process | ForEach-Object { @{ pid = $_.ProcessId; ppid = $_.ParentProcessId; command = [string]$_.CommandLine } })"
    const out = await run("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], { timeout: 10_000, maxBuffer: 16_000_000, windowsHide: true })
    rows = (JSON.parse(out.stdout) as Array<{ pid: number; ppid: number; command: string }>)
  } else {
    const out = await run("ps", ["-axo", "pid=,ppid=,command="], { timeout: 5000, maxBuffer: 16_000_000, env: { ...process.env, LC_ALL: "C" } })
    rows = out.stdout.split("\n").flatMap(line => { const m = /^\s*(\d+)\s+(\d+)\s+(.*)$/.exec(line); return m ? [{ pid: Number(m[1]), ppid: Number(m[2]), command: m[3]! }] : [] })
  }
  const parent = new Map(rows.map(row => [row.pid, row.ppid]))
  // Our tree: every descendant of the highest ancestor below init, so the app's own core and workers are not foreign.
  let root = process.pid
  for (let step = 0; step < 64; step++) { const next = parent.get(root); if (!next || next <= 1) break; root = next }
  const own = new Set<number>([root])
  for (let grew = true; grew;) { grew = false; for (const row of rows) if (!own.has(row.pid) && own.has(row.ppid)) { own.add(row.pid); grew = true } }
  const hits = rows.filter(row => !own.has(row.pid) && row.pid !== process.pid && /agent[\s-]?hub/i.test(row.command) && /(?:^|[\s"'\\/])(?:server|worker)\.js(?:["'\s]|$)/.test(row.command))
  const live: string[] = []
  for (const row of hits) {
    const inspected = await inspectNativeProcess(row.pid)
    if (inspected === undefined) throw Object.assign(failure("No se pudo comprobar si hay otro Agent Hub en ejecución"), { inspectionFailed: true })
    if (inspected) live.push(`pid ${row.pid} desde ${inspected.started}`)
  }
  return live
}
const inspectionRetried = new Set<string>()
async function assertNoForeignHub(directory: string, binding: Binding): Promise<void> {
  const key = progressKey(directory)
  let live: string[]
  try { live = await foreignHubProcesses() } catch (error) {
    if (inspectionRetried.has(key)) throw needsAction("No se pudo comprobar si hay otra versión de Agent Hub en ejecución. Cerrala si la tenés abierta y volvé a intentar.", error instanceof Error ? error.message : String(error), { ...binding, blocking: true })
    // One automatic retry in 5 s before asking the person.
    inspectionRetried.add(key)
    throw Object.assign(error as Error, { retryInMs: 5000 })
  }
  inspectionRetried.delete(key)
  if (live.length) throw needsAction("Hay otra versión de Agent Hub en ejecución sobre estos datos. Cerrala y esperá a que termine antes de importar.", live.join("; "), { ...binding, blocking: true })
}

/** Abort and parent liveness are read right before the link; the 0.15.12 importer never read them after its last fetch. */
function assertStillOwned(signal?: AbortSignal): void {
  signal?.throwIfAborted()
  if ((typeof process.send === "function" && process.connected === false) || process.ppid !== START_PARENT) throw failure("El proceso padre terminó; la importación no se publica")
}

async function runMigration(directory: string, vault: Vault, signal?: AbortSignal): Promise<MigrationState> {
  const key = progressKey(directory)
  const previous = progress.get(key)
  const now = new Date().toISOString()
  const state: MigrationState = { state: "running", started_at: now, updated_at: now, attempts: (previous?.attempts ?? 0) + 1, copied: 0, total: 0, tables: {} }
  progress.set(key, state)
  const result = () => ({ ...state, tables: { ...state.tables } })
  // Consumed as the attempt starts, whatever its outcome.
  const authorization = authorizations.get(key)
  authorizations.delete(key)
  let release: (() => Promise<void>) | null = null
  try {
    // A second instance waits here without holding any data lock, still reported as running.
    release = await acquireFileLock(importMutex(directory), { timeoutMs: MUTEX_TIMEOUT_MS })
    signal?.throwIfAborted()
    resolvePendingRestore(directory, vault)
    // Read again under the mutex: the instance that held it may have finished, or a restore may have put an image there.
    if (hasDatabase(directory)) {
      state.state = "completed"
      touch(state)
      return result()
    }
    recoverInterruptedReservation(directory)
    // The URL is read once and validated; the same value is used to connect.
    const url = legacyDatabaseUrl(vault)
    if (!url) throw new Error("No hay una base PostgreSQL configurada para migrar")
    const origin = sourceOrigin(url)
    const evidence = collectEvidence(directory)
    const digest = evidenceDigest(evidence)
    const activity = collectActivity(directory)
    const blocked = [...activity.activity, ...activity.indeterminate]
    if (blocked.length) {
      throw needsAction(activity.indeterminate.length
        ? "No se pudo comprobar si otra versión de Agent Hub está importando. Cerrala si la tenés abierta y esperá unos minutos."
        : "Hay una importación de otra versión de Agent Hub en curso o reciente sobre estos datos. Cerrá esa versión y esperá a que termine.", blocked.join("; "), { digest, origin, blocking: true })
    }
    const binding: Binding = { digest, origin }
    const authorized = Boolean(authorization && origin && authorization.digest === digest && authorization.origin === origin)
    if (evidence.size && !authorized) {
      throw needsAction("Hay indicios de una importación anterior y falta la memoria local. Si tenés abierta una versión anterior de Agent Hub, cerrala. Después restaurá una copia de seguridad o pedí importar de nuevo desde el PostgreSQL anterior.", [...evidence.keys()].slice(0, 20).join("; "), binding)
    }
    await assertNoForeignHub(directory, binding)
    removeAbandonedStaging(directory)
    const attempt = randomUUID()
    const reservation = reserveTomb(directory, attempt)
    try {
      const stamp = await importToStaging(directory, url, attempt, state, signal)
      delete state.table
      await publishStaging(directory, attempt, stamp, digest, binding, signal)
    } catch (error) {
      discardUnpublished(directory, attempt)
      if (reservation === "created") releaseTomb(directory, attempt)
      throw error
    }
    // The managed cluster is stopped only after the image is public; its data directory stays in place.
    await stopManagedDatabase(directory).catch(() => undefined)
    state.state = "completed"
    touch(state)
    return result()
  } catch (error) {
    delete state.table
    delete state.action_required
    delete state.blocking
    state.state = "failed"
    state.error = error instanceof Error ? error.message : String(error)
    const detail = (error as { detail?: string }).detail
    if (detail) state.detail = detail
    if ((error as { actionRequired?: boolean }).actionRequired) {
      state.action_required = true
      const binding = (error as { binding?: Binding }).binding
      if (binding) diagnosed.set(key, binding); else diagnosed.delete(key)
      if (binding?.blocking) state.blocking = true
    } else state.next_attempt_at = new Date(Date.now() + ((error as { retryInMs?: number }).retryInMs ?? RETRY_DELAY_MS)).toISOString()
    touch(state)
    return result()
  } finally {
    await release?.().catch(() => undefined)
  }
}

/** One migration per process and directory; concurrent callers share the result. */
export function migrateLegacyMemory(directory: string, vault: Vault, signal?: AbortSignal): Promise<MigrationState> {
  const key = progressKey(directory)
  const running = active.get(key)
  if (running) return running
  const promise = runMigration(directory, vault, signal).finally(() => { if (active.get(key) === promise) active.delete(key) })
  active.set(key, promise)
  return promise
}
