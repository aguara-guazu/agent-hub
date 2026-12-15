// One-way import of a PostgreSQL memory (schema versions 1–4) into a SQLite image.
// The PostgreSQL cluster, its data directory and the `database` credential are never modified.
// The image is built in a private sibling file and describes itself through a provenance row:
// nothing outside the image tracks whether an import is complete.
import { createHash, randomUUID } from "node:crypto"
import { closeSync, existsSync, fstatSync, fsyncSync, linkSync, lstatSync, mkdirSync, openSync, readFileSync, readdirSync, rmSync, unlinkSync, writeFileSync, type BigIntStats } from "node:fs"
import { open } from "node:fs/promises"
import { dirname, join, resolve } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { pathToFileURL } from "node:url"
import type { Client } from "pg"
import type { Vault } from "./config.js"
import { MemoryDatabase, storageConverter } from "./database.js"
import { LEGACY_IMPORT_KEY } from "./legacy-marker.js"
import { fsyncDirectorySync, renameWithRetrySync } from "./durable-fs.js"
import { acquireFileLock, acquireFileLocks } from "./file-lock.js"
import { restoreStateBlock } from "./restore-state.js"
import { startManagedDatabase } from "./runtime.js"

import { MEMORY_FILE, PREVIOUS_MEMORY_FILE } from "./database-path.js"

export const DATABASE_FILE = MEMORY_FILE
/** Fixed temporary of the 0.15.12 importer, which does not take the import mutex. */
const OLD_WORKER_TEMP = "memory.sqlite.migrating"
const STAGING_PREFIX = "memory.sqlite.legacy-"
const STAGING_NAME = /^memory\.sqlite\.legacy-[0-9a-f-]{36}(?:-wal|-shm|-journal)?$/
const SIDECARS = ["-wal", "-shm", "-journal"] as const
const TOMB_MARK = "reserva.json"
const TOMB_KIND = "agenthub-legacy-import-reservation"
/** Attempts of this process that reserved a tombstone and have not published: its own retry is not new evidence. */
const retryReservations = new Map<string, string>()
const PROVENANCE_KEY = LEGACY_IMPORT_KEY
/** State file of 0.15.12. It is only evidence on the cold path, when no database exists. */
const LEGACY_STATE_FILE = "migration.json"
const PROVENANCE_VERSION = 1
const MUTEX_TIMEOUT_MS = 600_000
const EXCLUSIVE_TIMEOUT_MS = 60_000
/** link(2) failures that mean "this filesystem cannot hard link": keep the sealed file for recovery. */
const LINK_UNSUPPORTED = new Set(["EXDEV", "EPERM", "ENOTSUP", "EOPNOTSUPP"])
const RETRY_DELAY_MS = 5 * 60_000
/** Insertion order satisfies foreign keys; checks are also deferred and verified at the end. */
const TABLES = ["entities", "connectors", "sources", "versions", "identities", "fragments", "fragment_projects", "links", "evidence", "link_evidence",
  "embeddings", "entity_embeddings", "collection_records", "record_evidence", "rules", "rule_runs", "jobs", "settings", "changes",
  "tasks", "task_evidence", "task_events", "agent_sessions", "agent_notes"] as const
const BATCH = 2000
/** Columns added to SQLite after PostgreSQL was retired: the source never had them and they stay NULL. */
const SQLITE_ONLY_COLUMNS: Readonly<Record<string, readonly string[]>> = { changes: ["values_z", "values_version"], tasks: ["assignee_account_id", "due_at"] }
const introducedIn = (table: string) => table === "entity_embeddings" ? 2
  : ["tasks", "task_evidence", "task_events", "agent_sessions", "agent_notes"].includes(table) ? 3 : 1

export interface MigrationState {
  state: "running" | "failed" | "completed"
  started_at: string; updated_at: string; attempts: number
  table?: string; copied: number; total: number
  tables: Record<string, number>
  error?: string; detail?: string; next_attempt_at?: string
  /** Evidence of an earlier import without a database: only verified local recovery is offered. */
  action_required?: boolean
  /** The diagnosis comes from activity or from a reading that failed: wait until the blocker clears. */
  blocking?: boolean
  /** Machine-readable reason of the diagnosis, for the interface. */
  code?: string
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
  for (const suffix of SIDECARS) if (lstatOrNull(`${databaseFile(directory)}${suffix}`)) throw typedConflict("memory_aux_present", "Hay archivos auxiliares de SQLite sin su base. Se conservan: no se importa ni se restaura sobre ellos.", suffix)
  const previous = join(directory, PREVIOUS_MEMORY_FILE)
  const old = lstatOrNull(previous)
  if (old && !old.isFile()) throw conflict("Revisá la ubicación de la memoria anterior", "no_regular")
  if (old?.size || lstatOrNull(join(directory, ".upgrade-v1.json"))) return "database"
  if (SIDECARS.some(suffix => lstatOrNull(previous + suffix))) throw typedConflict("memory_aux_present", "Hay archivos auxiliares de la memoria anterior.", "legacy")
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
type CloseResource = () => Promise<void>
const pendingCloses = new Map<string, Set<CloseResource>>()

/** Keep failed handle closes reachable until the next attempt, without retrying a recycled raw fd. */
async function closeResource(directory: string, close: CloseResource): Promise<void> {
  const key = progressKey(directory)
  try {
    await close()
    const pending = pendingCloses.get(key)
    pending?.delete(close)
    if (pending?.size === 0) pendingCloses.delete(key)
  } catch {
    const pending = pendingCloses.get(key) ?? new Set<CloseResource>()
    pending.add(close)
    pendingCloses.set(key, pending)
  }
}

async function drainCloses(directory: string): Promise<void> {
  const pending = pendingCloses.get(progressKey(directory))
  if (!pending) return
  for (const close of [...pending]) await closeResource(directory, close)
  if (pending.size) throw failure("Todavía hay recursos de la importación anterior en uso")
}
const touch = (state: MigrationState) => { state.updated_at = new Date().toISOString() }

export function migrationState(directory: string): MigrationState | null {
  const state = progress.get(progressKey(directory))
  return state ? { ...state, tables: { ...state.tables } } : null
}
/**
 * A diagnosis (evidence of an earlier import, or activity of another importer) is not retried on a schedule
 * of minutes: it is recomputed every few seconds, so it changes as soon as its cause disappears. Failures
 * without a diagnosis keep the slow retry.
 */
const DIAGNOSIS_INTERVAL_MS = 5000
export function migrationDue(directory: string): boolean {
  const state = progress.get(progressKey(directory))
  if (state?.state !== "failed") return true
  if (state.action_required) return Date.now() - Date.parse(state.updated_at) >= DIAGNOSIS_INTERVAL_MS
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

/** Outside the evidence namespace on purpose: not memory.sqlite*, not migration.json*, not backups/. */
function importMutex(directory: string): string { return join(directory, ".legacy-postgres-import.lock") }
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

const evidenceDigest = (found: Map<string, string>): string =>
  createHash("sha256").update([...found].map(([label, stamp]) => `${label}=${stamp}`).sort().join("\n")).digest("hex")

/** Only metadata is sampled during inventory. */
function entryStamp(path: string): string {
  try {
    const info = lstatSync(path, { bigint: true })
    const type = info.isDirectory() ? "d" : info.isFile() ? "f" : info.isSymbolicLink() ? "l" : "o"
    return `${type}:${info.dev}:${info.ino}:${info.size}:${info.mtimeNs}:${info.ctimeNs}`
  } catch (error) { return `error:${(error as NodeJS.ErrnoException).code ?? "?"}` }
}

function walkEvidence(root: string, prefix: string, found: Map<string, string>, budget: { left: number }): void {
  let names: string[]
  try { names = readdirSync(root) } catch (error) { found.set(`${prefix} ilegible`, `error:${(error as NodeJS.ErrnoException).code ?? "?"}`); return }
  for (const name of names) {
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
 * evidence too. A change to metadata invalidates the inventory.
 * Uncertain inventory blocks automatic import.
 */
function collectEvidence(directory: string, ownAttempt?: string, linked = false): Map<string, string> {
  const found = new Map<string, string>()
  let names: string[] = []
  try { names = readdirSync(directory) } catch (error) { found.set("directorio de datos ilegible", `error:${(error as NodeJS.ErrnoException).code ?? "?"}`); return found }
  for (const name of names) {
    const path = join(directory, name)
    if (name === "backups") {
      walkEvidence(path, "backups", found, { left: EVIDENCE_LIMIT })
    } else if (name.startsWith(DATABASE_FILE) || name.startsWith(PREVIOUS_MEMORY_FILE)) {
      if (name === DATABASE_FILE || name === PREVIOUS_MEMORY_FILE) {
        if (linked && name === DATABASE_FILE) continue
        let empty = false
        try { const info = lstatSync(path); empty = info.isFile() && info.size === 0 } catch { /* kept as evidence */ }
        if (empty) continue
      } else if (STAGING_NAME.test(name)) {
        if (ownAttempt && name === `${STAGING_PREFIX}${ownAttempt}`) continue
      } else if (name === OLD_WORKER_TEMP) {
        // The reservation of the attempt in course, or of one this process interrupted before publishing, is not a sign.
        const tomb = readTomb(directory)
        if (tomb.kind === "own" && (tomb.attempt === ownAttempt || retryReservations.get(progressKey(directory)) === tomb.identity)) continue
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
 * INDETERMINATE: that blocks immediate recovery.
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
      if (!info.isFile()) { indeterminate.push(`${name}: indeterminado, entrada no regular`); return }
      if (name === OLD_WORKER_TEMP || name.startsWith(`${OLD_WORKER_TEMP}-`)) return
      if (info.size > 1_048_576n) { indeterminate.push(`${name}: indeterminado, tamaño inválido`); return }
      const text = readFileSync(path, "utf8")
      let value: { state?: unknown; updated_at?: unknown }
      try { value = JSON.parse(text) as typeof value } catch { indeterminate.push(`${name}: indeterminado, JSON inválido`); return }
      if (!value || !["running", "completed", "failed"].includes(String(value.state))) { indeterminate.push(`${name}: indeterminado, estado inválido`); return }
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

function assertNoRestore(directory: string): void {
  const reason = restoreStateBlock(databaseFile(directory))
  if (reason) throw needsAction("Reiniciá Agent Hub para terminar la restauración.", reason, { blocking: true, code: "restore_pending" })
}

function fsyncFile(path: string): void {
  const fd = openSync(path, "r+")
  try { fsyncSync(fd) } finally { closeSync(fd) }
}

/** Non-secret provenance hint, never used to select or authorize a database. */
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

/** The PostgreSQL type each source column has in every historical schema (1 to 4: types never changed, columns were only added). */
const EXPECTED_UDT: Readonly<Record<string, Readonly<Record<string, string>>>> = Object.fromEntries(Object.entries(
{"links":"created_at:timestamptz data:jsonb from_id:uuid id:uuid to_id:uuid type:text","collection_records":"collection_id:uuid created_at:timestamptz id:uuid idempotency_key:text origin:text schema_version:int4 updated_at:timestamptz values:jsonb","record_evidence":"fragment_id:uuid record_id:uuid","rules":"collection_id:uuid created_at:timestamptz enabled:bool id:uuid instructions:text name:text person_id:uuid project_ids:_uuid revision:int4 updated_at:timestamptz","rule_runs":"completed_at:timestamptz revision:int4 rule_id:uuid version_id:uuid","connectors":"config:jsonb created_at:timestamptz cursor:jsonb enabled:bool id:uuid interval_minutes:int4 last_error:text last_success_at:timestamptz name:text project_ids:_uuid provider:text updated_at:timestamptz","jobs":"attempts:int4 available_at:timestamptz created_at:timestamptz dedupe_key:text error:text id:uuid kind:text lease_owner:text lease_until:timestamptz max_attempts:int4 payload:jsonb progress:jsonb state:text updated_at:timestamptz","settings":"key:text value:jsonb","changes":"action:text actor:text after_value:jsonb before_value:jsonb created_at:timestamptz entity_id:uuid id:int8","entity_embeddings":"content_hash:text created_at:timestamptz dimension:int4 embedding:vector entity_id:uuid model:text","tasks":"assignee:text closed_at:timestamptz code_ref:text created_at:timestamptz created_by:text description:text external_category:text external_key:text external_site:text external_status:text external_updated_at:timestamptz external_url:text id:uuid issue_type:text kind:text origin:text priority:text project_id:uuid source_entity_id:uuid status:text title:text updated_at:timestamptz updated_by:text","task_evidence":"fragment_id:uuid task_id:uuid","task_events":"action:text actor:text created_at:timestamptz detail:jsonb id:int8 status_after:text status_before:text task_id:uuid","agent_sessions":"agent_id:text agent_label:text cli_kind:text cwd:text ended_at:timestamptz id:text last_seen_at:timestamptz project_id:uuid started_at:timestamptz","agent_notes":"agent_id:text agent_label:text cli_kind:text created_at:timestamptz finish_reason:text finished_at:timestamptz id:uuid project_id:uuid session_id:text state:text task_id:uuid text:text updated_at:timestamptz","entities":"created_at:timestamptz data:jsonb id:uuid kind:text title:text updated_at:timestamptz","sources":"account:text connector_id:uuid current_version_id:uuid entity_id:uuid external_id:text id:uuid provider:text status:text synced_at:timestamptz url:text","versions":"content_hash:text created_at:timestamptz id:uuid metadata:jsonb original_path:text source_id:uuid","identities":"account:text display_name:text email:text external_id:text person_id:uuid provider:text verified:bool","fragments":"end_time:timestamptz id:uuid metadata:jsonb offset_ms:int8 ordinal:int4 speaker_id:uuid start_time:timestamptz text:text version_id:uuid","fragment_projects":"fragment_id:uuid project_id:uuid","evidence":"entity_id:uuid fragment_id:uuid","link_evidence":"fragment_id:uuid link_id:uuid","embeddings":"created_at:timestamptz dimension:int4 embedding:vector fragment_id:uuid model:text"}
).map(([table, columns]) => [table, Object.fromEntries(columns.split(" ").map(pair => pair.split(":") as [string, string]))]))
/** PostgreSQL types accepted for each declared SQLite type. */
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
  const table = label.slice(0, label.indexOf(".")), column = label.slice(label.indexOf(".") + 1)
  // Exact type of this column, not of its family; anything else aborts with a code.
  if (EXPECTED_UDT[table]?.[column] !== udt || !SOURCE_TYPES[kind]?.includes(udt)) {
    throw Object.assign(failure(`Tipo incompatible en la columna ${label}`, `SQLite ${declared}, PostgreSQL ${udt}, esperado ${EXPECTED_UDT[table]?.[column] ?? "ninguno"}`), { code: "legacy_type_mismatch" })
  }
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
  const fd = openSync(staging, "wx", 0o600)
  let original: BigIntStats
  try { original = fstatSync(fd, { bigint: true }) } finally { closeSync(fd) }
  writeMark(join(directory, OLD_WORKER_TEMP), { version: 1, kind: TOMB_KIND, attempt,
    staging: { dev: String(original.dev), ino: String(original.ino) } })
  let source: Client | null = null
  let target: MemoryDatabase | null = null
  let stopOwned: (() => Promise<void>) | undefined
  let transaction = false
  let sealStarted = false
  try {
    const beforeConnect = () => {
      revalidateEvidence(directory, evidenceDigest(new Map()), attempt)
      assertReservation(directory, attempt, original)
      if (restoreStateBlock(databaseFile(directory)) || hasDatabase(directory)) throw conflict("El destino cambió antes de la importación")
      assertStagingIntact(staging, stampOf(original))
      assertStillOwned(signal)
    }
    beforeConnect()
    try { stopOwned = await startManagedDatabase(directory, true) } catch { /* the connection attempt below reports the reason */ }
    const { default: pg } = await import("pg")
    source = new pg.Client({ connectionString: url, connectionTimeoutMillis: 5000, options: "-c search_path=agenthub_memory,public", application_name: "agenthub-memory-migration" })
    source.on("error", () => undefined)
    beforeConnect()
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
      assertStillOwned(signal)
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
        assertStillOwned(signal)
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
    sealStarted = true
    await target.query("INSERT INTO settings(key,value) VALUES($1,$2)", [PROVENANCE_KEY, JSON.stringify(provenance)])
    // Close order: client first (the snapshot is no longer needed), then every SQLite handle.
    // A failed close of the client blocks publication; the finally block still retries it.
    await source.end(); source = null
    await target.close(); target = null
    sealImage(staging)
    verifyImage(staging, provenance)
    return stampOf(lstatSync(staging, { bigint: true }))
  } finally {
    const client = source, db = target
    if (client && transaction) await client.query("ROLLBACK").catch(() => undefined)
    if (client) await closeResource(directory, () => client.end())
    if (db) await closeResource(directory, () => db.close())
    if (stopOwned) await closeResource(directory, stopOwned)
    if (!sealStarted && !pendingCloses.has(progressKey(directory))) discardUnpublished(directory, attempt)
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
function typedConflict(code: string, message: string, detail?: string): Error {
  return Object.assign(failure(message, detail), { code })
}
function conflict(message: string, detail?: string): Error {
  return Object.assign(failure(message, detail), { code: "legacy_import_conflict" })
}

/** The public name must be free: no entry at all, and no orphan -wal, -shm or -journal without a base. */
function assertTargetAbsent(target: string): void {
  // Sidecars first: with a -wal even an empty base may hold pages that only live there.
  for (const suffix of SIDECARS) if (lstatOrNull(`${target}${suffix}`)) throw typedConflict("memory_aux_present", "Hay archivos auxiliares de SQLite sin su base", suffix)
  const info = lstatOrNull(target)
  if (info) throw conflict("Ya existe un archivo en el destino de la memoria", info.isFile() ? "memory.sqlite" : "no_regular")
}

/**
 * Under the exclusive, a regular zero-byte file with no sidecar is the same as no file. It is recorded in the
 * reservation's mark and moved inside the reservation, where it stays until a verified publication. There
 * is no reversal: after a cut it is still inside the reservation.
 */
function moveEmptyIntoTomb(directory: string, target: string, attempt: string, check: () => void): { path: string; dev: bigint; ino: bigint } | null {
  const info = lstatOrNull(target)
  if (!info?.isFile() || info.size !== 0n) return null
  for (const suffix of SIDECARS) if (lstatOrNull(`${target}${suffix}`)) return null
  const tombPath = join(directory, OLD_WORKER_TEMP), name = `empty-${attempt}`
  const tomb = readTomb(directory)
  if (tomb.kind !== "own" || tomb.attempt !== attempt) throw conflict("No está la reserva de este intento para guardar el archivo vacío")
  writeMark(tombPath, { version: 1, kind: TOMB_KIND, attempt, staging: tomb.staging, empty: { name, dev: String(info.dev), ino: String(info.ino) } })
  const validateEmpty = () => {
    check()
    const current = lstatOrNull(target)
    if (!current?.isFile() || current.nlink !== 1n || current.size || !sameFile(current, info) ||
      lstatOrNull(join(tombPath, name)) || SIDECARS.some(suffix => lstatOrNull(target + suffix))) throw conflict("El archivo vacío cambió")
  }
  validateEmpty()
  renameWithRetrySync(target, join(tombPath, name), validateEmpty)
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
function revalidateEvidence(directory: string, startDigest: string, attempt: string, linked = false): void {
  const activity = collectActivity(directory)
  if (activity.activity.length || activity.indeterminate.length) throw conflict("Otra importación está en curso sobre estos datos", [...activity.activity, ...activity.indeterminate].join("; "))
  if (evidenceDigest(collectEvidence(directory, attempt, linked)) !== startDigest) throw conflict("La evidencia sobre estos datos cambió antes de publicar")
}

function assertStagingIntact(staging: string, stamp: FileStamp): void {
  const info = lstatOrNull(staging)
  if (!info?.isFile() || info.nlink !== 1n) throw conflict("El staging verificado ya no es un archivo regular único")
  const now = stampOf(info)
  if (now.dev !== stamp.dev || now.ino !== stamp.ino || now.size !== stamp.size || now.mtimeNs !== stamp.mtimeNs) throw conflict("El staging verificado cambió antes de publicarse")
  for (const suffix of SIDECARS) if (lstatOrNull(`${staging}${suffix}`)) throw conflict("El staging verificado tiene archivos auxiliares", suffix)
}

function assertReservation(directory: string, attempt: string, stamp: Pick<FileStamp, "dev" | "ino">): void {
  const tomb = readTomb(directory)
  if (tomb.kind !== "own" || tomb.attempt !== attempt || !stamp.dev || !stamp.ino ||
    (tomb.staging && (tomb.staging.dev !== String(stamp.dev) || tomb.staging.ino !== String(stamp.ino)))) {
    throw conflict("La reserva de esta copia cambió")
  }
}

/** Two names, one regular file with nlink=2, and no auxiliary file on either name: the only state in which the alias may go. */
function aliasIsSafe(staging: string, target: string, stamp: FileStamp): boolean {
  const current = lstatOrNull(target), alias = lstatOrNull(staging)
  if (!(current?.isFile() && alias?.isFile() && current.nlink === 2n && alias.nlink === 2n && sameFile(current, alias))) return false
  if (current.size !== stamp.size || current.mtimeNs !== stamp.mtimeNs || current.dev !== stamp.dev || current.ino !== stamp.ino || stamp.ino === 0n || stamp.dev === 0n) return false
  return ![target, staging].some(name => SIDECARS.some(suffix => lstatOrNull(`${name}${suffix}`)))
}

function publishFile(directory: string, staging: string, target: string, stamp: FileStamp, checkAlias: () => void): void {
  try { linkSync(staging, target) } catch (error) {
    if (!LINK_UNSUPPORTED.has((error as NodeJS.ErrnoException).code ?? "")) throw error
    throw needsAction("El disco no admite enlaces físicos. Se conservó la copia importada. Pedí ayuda para recuperarla en un disco compatible.", "link", { code: "legacy_link_unsupported" })
  }
  fsyncDirectorySync(directory)
  // After the fsync and before the alias goes: same inode, nlink 2 and no auxiliary file.
  checkAlias()
  if (!aliasIsSafe(staging, target, stamp)) throw unresolved("los dos nombres ya no son el staging verificado sin auxiliares")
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
function settlePublication(directory: string, staging: string, target: string, stamp: FileStamp, checkAlias: () => void): "absent" | "published" {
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
  checkAlias()
  const proof = () => aliasIsSafe(staging, target, stamp)
  if (!proof()) throw unresolved("el destino no es el staging verificado con dos nombres")
  unlinkSync(staging)
  fsyncDirectorySync(directory)
  return "published"
}

/** After a failed publication a sealed copy is kept for recovery; only a provably incomplete one goes. */
function discardUnpublished(directory: string, attempt: string): boolean {
  const path = stagingFile(directory, attempt)
  try {
    const before = lstatOrNull(path)
    if (!before?.isFile() || before.nlink !== 1n || SIDECARS.some(suffix => lstatOrNull(path + suffix))) return false
    const owned = () => {
      const tomb = readTomb(directory)
      return tomb.kind === "own" && tomb.attempt === attempt &&
        tomb.staging?.dev === String(before.dev) && tomb.staging.ino === String(before.ino)
    }
    if (!owned() || inspectStaging(path) !== "unsealed" || !owned()) return false
    if (SIDECARS.some(suffix => lstatOrNull(path + suffix))) return false
    const after = lstatOrNull(path)
    if (!after?.isFile() || after.nlink !== 1n || !sameFile(before, after) || before.ctimeNs !== after.ctimeNs) return false
    const reservation = readTomb(directory)
    if (reservation.kind !== "own" || reservation.attempt !== attempt) return false
    unlinkSync(path)
    fsyncDirectorySync(directory)
    retryReservations.set(progressKey(directory), reservation.identity)
    return true
  } catch { return false }
}

/**
 * Decides and publishes under the data exclusive. The shared lock is never held while waiting
 * for it: the staging handle was closed before this point.
 */
async function publishStaging(directory: string, attempt: string, stamp: FileStamp, startDigest: string, signal?: AbortSignal): Promise<void> {
  const target = databaseFile(directory), staging = stagingFile(directory, attempt)
  const release = await acquireFileLocks([target], { timeoutMs: EXCLUSIVE_TIMEOUT_MS })
  let moved: ReturnType<typeof moveEmptyIntoTomb> = null
  try {
    const blocked = restoreStateBlock(target)
    if (blocked) throw failure("Hay una restauración pendiente; la importación espera", blocked)
    const check = (linked: boolean) => {
      revalidateEvidence(directory, startDigest, attempt, linked)
      if (restoreStateBlock(target)) throw conflict("Hay una restauración pendiente")
      assertReservation(directory, attempt, stamp)
      assertStillOwned(signal)
    }
    check(false)
    moved = moveEmptyIntoTomb(directory, target, attempt, () => check(false))
    const checkAlias = () => check(true)
    check(false)
    assertStagingIntact(staging, stamp)
    assertTargetAbsent(target)
    assertStillOwned(signal)
    try { publishFile(directory, staging, target, stamp, checkAlias) } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "legacy_link_unsupported") throw error
      // Inspect by name and by file identity before deciding; a published file is never undone.
      if (settlePublication(directory, staging, target, stamp, checkAlias) === "absent") throw error
    }
    if (moved) dropMovedEmpty(directory, moved)
  } finally { await release() }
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

export function singleDatabase(directory: string): boolean {
  const file = lstatOrNull(databaseFile(directory))
  return Boolean(file?.isFile() && file.size && file.nlink === 1n)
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
      try {
        assertReservation(directory, attempt, published)
        if (restoreStateBlock(target) || migrationBlockers(directory).length) throw conflict("Hay otra recuperación en curso")
        assertStillOwned()
      } catch { throw unresolved("no se pudo confirmar la reserva del alias") }
      const current = lstatOrNull(target), other = lstatOrNull(alias)
      const auxiliary = [target, alias].some(name => SIDECARS.some(suffix => lstatOrNull(`${name}${suffix}`)))
      if (auxiliary || !aliasIsSafe(alias, target, stampOf(published)) || !(current?.isFile() && other?.isFile() && current.nlink === 2n && sameFile(current, published) && sameFile(current, other))) {
        throw unresolved(`nlink=${published.nlink}; no existe el alias exacto del intento`)
      }
      unlinkSync(alias)
      fsyncDirectorySync(directory)
    } finally { await release() }
  } finally { await releaseMutex() }
}

function needsAction(message: string, detail: string, extra: { blocking?: boolean; code?: string } = {}): Error {
  return Object.assign(failure(message, detail), { actionRequired: true }, extra)
}

/**
 * The reservation: a DIRECTORY named like the 0.15.12 temporary file. That importer removes it with a
 * non-recursive rmSync, which cannot remove a directory, and cannot open one as SQLite, so it never imports
 * while the reservation exists. It stays after publishing as a tombstone: with a lost database it is
 * evidence for both importers. Only the mark of the attempt in course counts as ours.
 */
function readTomb(directory: string): { kind: "absent" } | { kind: "own"; attempt: string; identity: string; staging?: { dev: string; ino: string } } | { kind: "foreign" } {
  const path = join(directory, OLD_WORKER_TEMP)
  const info = lstatOrNull(path)
  if (!info) return { kind: "absent" }
  if (!info.isDirectory()) return { kind: "foreign" }
  try {
    // The mark, and at most an empty database file moved in by an attempt of ours.
    const entries = readdirSync(path)
    const marker = join(path, TOMB_MARK), file = lstatOrNull(marker)
    if (!entries.includes(TOMB_MARK) || !file?.isFile() || file.nlink !== 1n || file.size > 4096n ||
        !info.dev || !info.ino || !file.dev || !file.ino) return { kind: "foreign" }
    type Identity = { dev: string; ino: string }
    const mark = JSON.parse(readFileSync(marker, "utf8")) as {
      version: number; kind: string; attempt: string; staging?: Identity; empty?: Identity & { name: string }
    }
    if (mark.version !== 1 || mark.kind !== TOMB_KIND || typeof mark.attempt !== "string" || !ATTEMPT_ID.test(mark.attempt)) return { kind: "foreign" }
    for (const entry of entries) {
      if (entry === TOMB_MARK) continue
      if (entry !== `empty-${mark.attempt}` || entry !== mark.empty?.name) return { kind: "foreign" }
      const empty = lstatOrNull(join(path, entry))
      if (!empty?.isFile() || empty.nlink !== 1n || empty.size || !empty.dev || !empty.ino ||
        String(empty.dev) !== mark.empty.dev || String(empty.ino) !== mark.empty.ino) return { kind: "foreign" }
    }
    const identity = [info.dev, info.ino, info.ctimeNs, file.dev, file.ino, file.ctimeNs, mark.attempt].join(":")
    return { kind: "own", attempt: mark.attempt, identity, ...(mark.staging ? { staging: mark.staging } : {}) }
  } catch { return { kind: "foreign" } }
}

/** The mark is written whole to a temporary name and renamed over the old one, with fsync of file and directory. */
function writeMark(tombDirectory: string, value: Record<string, unknown>): void {
  const mark = join(tombDirectory, TOMB_MARK), temp = `${mark}.tmp`
  const fd = openSync(temp, "wx", 0o600)
  try { writeFileSync(fd, JSON.stringify(value)); fsyncSync(fd) } finally { closeSync(fd) }
  renameWithRetrySync(temp, mark)
  fsyncDirectorySync(tombDirectory)
}

function reserveTomb(directory: string, attempt: string, previous: ReturnType<typeof readTomb>): "created" | "reused" {
  const path = join(directory, OLD_WORKER_TEMP)
  let created = true
  try { mkdirSync(path, { mode: 0o700 }) } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error
    const current = readTomb(directory)
    if (previous.kind !== "own" || current.kind !== "own" || current.attempt !== previous.attempt || previous.identity !== current.identity || retryReservations.get(progressKey(directory)) !== current.identity) throw needsAction("Hay algo que no es de esta versión en el lugar de la reserva de la importación. No se borra ni se adopta: revisalo y cerrá cualquier versión anterior de Agent Hub.", OLD_WORKER_TEMP)
    created = false
  }
  fsyncDirectorySync(directory)
  writeMark(path, { version: 1, kind: TOMB_KIND, attempt })
  retryReservations.delete(progressKey(directory))
  return created ? "created" : "reused"
}

/** A sidecar can contain the seal even if the main image does not. */
function inspectStaging(path: string): "sealed" | "unsealed" | "unknown" {
  if (SIDECARS.some(suffix => lstatOrNull(path + suffix))) return "unknown"
  const db = new DatabaseSync(`${pathToFileURL(path).href}?immutable=1`, { readOnly: true })
  try {
    if (!db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='settings'").get()) return "unknown"
    return db.prepare("SELECT 1 FROM settings WHERE key=?").get(PROVENANCE_KEY) ? "sealed" : "unsealed"
  } finally { db.close() }
}

const verifiedCopies = new Map<string, string>()
function survivingCopy(directory: string, refresh: boolean): string | null {
  const tomb = readTomb(directory)
  if (tomb.kind !== "own") return null
  const path = stagingFile(directory, tomb.attempt)
  try {
    const info = lstatOrNull(path)
    if (!info?.isFile() || info.nlink !== 1n || SIDECARS.some(s => lstatOrNull(path + s))) return null
    assertReservation(directory, tomb.attempt, info)
    const id = tomb.identity + ":" + entryStamp(path)
    if (refresh || verifiedCopies.get(directory) !== id) {
      const row = readProvenance(path)
      if (row.attempt !== tomb.attempt || row.source !== "postgres") return null
      verifyImage(path, row)
      assertStagingIntact(path, stampOf(info))
      verifiedCopies.set(directory, id)
    }
    return tomb.attempt
  } catch { return null }
}

/** The surviving copy's own provenance row, read without touching the file. */
function readProvenance(path: string): Provenance {
  const db = new DatabaseSync(`${pathToFileURL(path).href}?immutable=1`, { readOnly: true })
  try {
    const row = db.prepare("SELECT value FROM settings WHERE key=?").get(PROVENANCE_KEY) as { value: string } | undefined
    const value = JSON.parse(row?.value ?? "null") as Provenance | null
    if (!value || value.version !== PROVENANCE_VERSION || typeof value.attempt !== "string" || !ATTEMPT_ID.test(value.attempt) || !value.tables) throw failure("La copia importada no tiene una procedencia válida")
    return value
  } finally { try { db.close() } catch { /* read-only handle */ } }
}

/** Abort and parent liveness are read right before the link; the 0.15.12 importer never read them after its last fetch. */
function assertStillOwned(signal?: AbortSignal): void {
  signal?.throwIfAborted()
  // The parent's channel: IPC where there is one, otherwise the end of stdin, which the supervisor uses.
  const channelClosed = typeof process.send === "function" ? process.connected === false : process.stdin.destroyed || process.stdin.readableEnded
  if (channelClosed) throw failure("El proceso padre terminó; la importación no se publica")
}

/** Activity of another importer, or activity that cannot be read: what stops an immediate action. */
export function migrationBlockers(directory: string): string[] {
  const activity = collectActivity(directory)
  return [...activity.activity, ...activity.indeterminate]
}

/**
 * The immediate action for a surviving sealed copy. Everything is decided now, in this call: the import
 * mutex, no database or auxiliary file, no activity of another importer, the copy read back verified, and
 * then the usual publication under the data exclusive, which revalidates the evidence right before the link.
 * No authorization is kept between calls; every failure is a typed conflict.
 */
export async function recoverSurvivingCopy(directory: string): Promise<void> {
  const typed = (code: string, message: string) => Object.assign(new Error(message), { code })
  await drainCloses(directory)
  const release = await acquireFileLock(importMutex(directory), { timeoutMs: MUTEX_TIMEOUT_MS })
  try {
    if (inspectDataFile(directory) === "database") throw typed("memory_present", "La memoria local ya existe.")
    const activity = collectActivity(directory)
    if (activity.activity.length || activity.indeterminate.length) throw typed("migration_activity", "Hay otra importación en curso o no se pudo comprobar. Cerrá la versión anterior de Agent Hub y esperá unos minutos.")
    const attempt = survivingCopy(directory, true)
    if (!attempt) throw typed("legacy_copy_not_found", "No hay una copia importada y sellada para recuperar.")
    const path = stagingFile(directory, attempt)
    const info = lstatOrNull(path)
    if (!info?.isFile() || info.nlink !== 1n) throw typed("legacy_copy_invalid", "La copia importada ya no es un archivo regular único.")
    try {
      const expected = readProvenance(path)
      if (expected.attempt !== attempt) throw new Error("procedencia distinta de su nombre")
      verifyImage(path, expected)
    } catch (error) { throw typed("legacy_copy_invalid", `La copia importada no se pudo verificar: ${error instanceof Error ? error.message : String(error)}`) }
    // The copy's own reservation and staging are ours; anything else is evidence and is part of the digest.
    const startDigest = evidenceDigest(collectEvidence(directory, attempt))
    try { await publishStaging(directory, attempt, stampOf(info), startDigest) } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "legacy_link_unsupported") throw error
      throw typed((error as { code?: string }).code === "legacy_publication_unresolved" ? "legacy_publication_unresolved" : "legacy_copy_conflict", error instanceof Error ? error.message : String(error))
    }
    retryReservations.delete(progressKey(directory))
  } finally { await release() }
}

function checkEvidence(directory: string, evidence: Map<string, string>): void {
  const activity = collectActivity(directory)
  const blocked = [...activity.activity, ...activity.indeterminate]
  if (blocked.length) {
    throw needsAction(activity.indeterminate.length
      ? "No se pudo comprobar si otra versión de Agent Hub está importando. Cerrala si la tenés abierta y esperá unos minutos."
      : "Hay una importación de otra versión de Agent Hub en curso o reciente sobre estos datos. Cerrá esa versión y esperá a que termine.", blocked.join("; "), { blocking: true })
  }
  if (evidence.size) {
    const surviving = survivingCopy(directory, false)
    throw surviving
      ? needsAction("Quedó una copia importada y verificada de PostgreSQL, pero falta la memoria local. Podés recuperarla: se publica tal cual.", surviving, { code: "legacy_surviving_copy" })
      : needsAction("Hay indicios de una importación anterior y falta la memoria local. PostgreSQL no se tocó. Si tenés abierta una versión anterior de Agent Hub, cerrala; después restaurá una copia de seguridad o pedí ayuda con el código del diagnóstico.", [...evidence.keys()].slice(0, 20).join("; "))
  }
}

/** Read-only refresh. Only the worker can initiate another import. */
export function migrationDiagnosis(directory: string): MigrationState | null {
  const key = progressKey(directory)
  const previous = migrationState(directory)
  if (active.has(key) || !previous?.action_required || !migrationDue(directory)) return previous
  try {
    assertNoRestore(directory)
    const evidence = collectEvidence(directory)
    checkEvidence(directory, evidence)
    progress.delete(key)
    return null
  } catch (error) {
    const reason = error as { message?: string; detail?: string; blocking?: boolean; code?: string }
    const state = { ...previous, error: reason.message ?? "No se pudo comprobar el estado de la importación" }
    delete state.detail
    delete state.code
    delete state.blocking
    if (reason.detail) state.detail = reason.detail
    if (reason.code) state.code = reason.code === "legacy_surviving_copy" && previous.code === "legacy_link_unsupported" ? previous.code : reason.code
    if (reason.blocking) state.blocking = true
    touch(state)
    progress.set(key, state)
    return migrationState(directory)
  }
}

async function runMigration(directory: string, vault: Vault, signal?: AbortSignal): Promise<MigrationState> {
  const key = progressKey(directory)
  const previous = progress.get(key)
  const now = new Date().toISOString()
  const state: MigrationState = { state: "running", started_at: now, updated_at: now, attempts: (previous?.attempts ?? 0) + 1, copied: 0, total: 0, tables: {} }
  // Re-diagnosing a diagnosis does not flash "running": the previous state stays visible until an import starts.
  if (!previous?.action_required) progress.set(key, state)
  const result = () => ({ ...state, tables: { ...state.tables } })
  let release: (() => Promise<void>) | null = null
  try {
    await drainCloses(directory)
    // A second instance waits here without holding any data lock, still reported as running.
    release = await acquireFileLock(importMutex(directory), { timeoutMs: MUTEX_TIMEOUT_MS })
    signal?.throwIfAborted()
    assertNoRestore(directory)
    // Read again under the mutex: the instance that held it may have finished, or a restore may have put an image there.
    if (hasDatabase(directory)) {
      progress.set(key, state)
      state.state = "completed"
      touch(state)
      return result()
    }
    const previousTomb = readTomb(directory)
    if (previousTomb.kind === "own") discardUnpublished(directory, previousTomb.attempt)
    const evidence = collectEvidence(directory)
    checkEvidence(directory, evidence)
    // The URL is read once and validated; the same value is used to connect.
    const url = legacyDatabaseUrl(vault)
    if (!url) throw new Error("No hay una base PostgreSQL configurada para migrar")
    progress.set(key, state)
    const attempt = randomUUID()
    assertStillOwned(signal)
    reserveTomb(directory, attempt, previousTomb)
    revalidateEvidence(directory, evidenceDigest(evidence), attempt)
    if (restoreStateBlock(databaseFile(directory)) || hasDatabase(directory)) throw conflict("El destino cambió al reservar la importación")
    assertStillOwned(signal)
    const stamp = await importToStaging(directory, url, attempt, state, signal)
    delete state.table
    await drainCloses(directory)
    await publishStaging(directory, attempt, stamp, evidenceDigest(evidence), signal)
    retryReservations.delete(progressKey(directory))
    state.state = "completed"
    touch(state)
    return result()
  } catch (error) {
    progress.set(key, state)
    delete state.table
    delete state.action_required
    delete state.blocking
    delete state.code
    state.state = "failed"
    state.error = error instanceof Error ? error.message : String(error)
    const detail = (error as { detail?: string }).detail
    if (detail) state.detail = detail
    if ((error as { actionRequired?: boolean }).actionRequired) {
      state.action_required = true
      if ((error as { blocking?: boolean }).blocking) state.blocking = true
      const code = (error as { code?: string }).code
      if (code) state.code = code
    } else state.next_attempt_at = new Date(Date.now() + RETRY_DELAY_MS).toISOString()
    // Typed failures keep their code for the interface and for support.
    const failureCode = (error as { code?: string }).code
    if (typeof failureCode === "string" && /^(legacy|memory|restore)_/.test(failureCode)) state.code = failureCode
    touch(state)
    return result()
  } finally {
    await release?.()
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
