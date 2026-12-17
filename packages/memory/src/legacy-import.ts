import { createHash, randomUUID, type Hash } from "node:crypto"
import { constants, createReadStream, existsSync, type ReadStream } from "node:fs"
import { lstat, mkdir, mkdtemp, open, readFile, readdir, realpath, rm, unlink } from "node:fs/promises"
import { basename, dirname, join, resolve } from "node:path"
import { fsyncDirectory, renameWithRetryAsync } from "./durable-fs.js"
import type { MemoryStore } from "./store.js"
import { storageConverter, type MemoryDatabase } from "./database.js"
import { acquireFileLock } from "./file-lock.js"
import { BACKUP_SCHEMA_VERSION, requiredTables, tables, applyRestoredState, normalizeBackupRow } from "./backup.js"
import { check } from "./contracts.js"

type Token =
  | { type: "string"; value: string }
  | { type: "number"; value: string }
  | { type: "literal"; value: boolean | null }
  | { type: "punct"; value: "{" | "}" | "[" | "]" | ":" | "," }

type TokenState = "idle" | "string" | "number" | "literal"

const ORIGINAL_PATH = /^[a-f0-9]{64}\.json$/
const JSON_NUMBER = /^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?$/
const NUMBER_PART = /[0-9eE+.-]/
const WHITESPACE = /\s/
const MAX_STRING_TOKEN_BYTES = 16 * 1024 * 1024
const MAX_NUMBER_TOKEN_BYTES = 64 * 1024
const MAX_BATCH_BYTES = 4 * 1024 * 1024
const MAX_NESTED_VALUE_BYTES = 32 * 1024 * 1024
const TOP_LEVEL_KEYS = new Set(["format", "schema_version", "exported_at", "tables", "originals"])

/**
 * Incremental JSON tokenizer. An unfinished token keeps its scan state between chunks,
 * so a long string is never rescanned from its first byte for every block.
 */
class JsonTokenizer {
  private state: TokenState = "idle"
  private parts: string[] = []
  private tokenBytes = 0
  private tokenLimit = 0
  private escaped = false
  private literal = ""
  private literalIndex = 0

  push(chunk: string): Token[] {
    const tokens: Token[] = []
    let index = 0
    while (index < chunk.length) {
      if (this.state === "string") {
        index = this.consumeString(chunk, index, tokens)
        continue
      }
      if (this.state === "number") {
        if (index < chunk.length && NUMBER_PART.test(chunk[index]!)) {
          index = this.consumeNumber(chunk, index)
          continue
        }
        tokens.push(this.finishNumber())
        continue
      }
      if (this.state === "literal") {
        index = this.consumeLiteral(chunk, index, tokens)
        continue
      }
      const char = chunk[index]!
      if (WHITESPACE.test(char)) {
        index++
        continue
      }
      if (char === "\"") {
        this.startString()
        index++
        continue
      }
      if (char === "-" || (char >= "0" && char <= "9")) {
        this.startNumber(char)
        index++
        continue
      }
      if (char === "t" || char === "f" || char === "n") {
        this.startLiteral(char)
        index++
        continue
      }
      if ("{}[]:,".includes(char)) {
        tokens.push({ type: "punct", value: char as "{" | "}" | "[" | "]" | ":" | "," })
        index++
        continue
      }
      throw new Error("json_invalid")
    }
    return tokens
  }

  end(): Token[] {
    if (this.state === "number") return [this.finishNumber()]
    if (this.state !== "idle") throw new Error("json_invalid")
    return []
  }

  private startString(): void {
    this.reset()
    this.state = "string"
    this.tokenLimit = MAX_STRING_TOKEN_BYTES
    this.appendPart("\"")
  }

  private startNumber(char: string): void {
    this.reset()
    this.state = "number"
    this.tokenLimit = MAX_NUMBER_TOKEN_BYTES
    this.appendPart(char)
  }

  private startLiteral(char: string): void {
    this.reset()
    this.state = "literal"
    this.literal = char === "t" ? "true" : char === "f" ? "false" : "null"
    this.literalIndex = 1
  }

  private consumeString(chunk: string, start: number, tokens: Token[]): number {
    let index = start
    while (index < chunk.length) {
      const char = chunk[index]!
      if (this.escaped) {
        this.escaped = false
        index++
        continue
      }
      if (char === "\\") {
        this.escaped = true
        index++
        continue
      }
      if (char === "\"") {
        index++
        this.appendPart(chunk.slice(start, index))
        const raw = this.parts.join("")
        this.reset()
        tokens.push({ type: "string", value: JSON.parse(raw) as string })
        return index
      }
      index++
    }
    this.appendPart(chunk.slice(start, index))
    return index
  }

  private consumeNumber(chunk: string, start: number): number {
    let index = start
    while (index < chunk.length && NUMBER_PART.test(chunk[index]!)) index++
    this.appendPart(chunk.slice(start, index))
    return index
  }

  private consumeLiteral(chunk: string, start: number, tokens: Token[]): number {
    let index = start
    while (index < chunk.length && this.literalIndex < this.literal.length) {
      if (chunk[index] !== this.literal[this.literalIndex]) throw new Error("json_invalid")
      index++
      this.literalIndex++
    }
    if (this.literalIndex === this.literal.length) {
      const value = this.literal === "true" ? true : this.literal === "false" ? false : null
      this.reset()
      tokens.push({ type: "literal", value })
    }
    return index
  }

  private finishNumber(): Token {
    const raw = this.parts.join("")
    if (!JSON_NUMBER.test(raw)) throw new Error("json_invalid")
    this.reset()
    return { type: "number", value: raw }
  }

  private appendPart(part: string): void {
    if (!part) return
    const bytes = Buffer.byteLength(part, "utf8")
    if (this.tokenBytes + bytes > this.tokenLimit) throw new Error("json_token_too_large")
    this.parts.push(part)
    this.tokenBytes += bytes
  }

  private reset(): void {
    this.state = "idle"
    this.parts = []
    this.tokenBytes = 0
    this.tokenLimit = 0
    this.escaped = false
    this.literal = ""
    this.literalIndex = 0
  }
}

class TokenReader {
  private readonly tokenizer = new JsonTokenizer()
  private readonly stream: ReadStream
  private readonly iterator: AsyncIterator<string>
  private tokens: Token[] = []
  private tokenIndex = 0
  private lookahead: Token | undefined
  private hasLookahead = false
  private ended = false

  constructor(path: string) {
    this.stream = createReadStream(path, { encoding: "utf8" })
    this.iterator = this.stream[Symbol.asyncIterator]() as AsyncIterator<string>
  }

  private async read(): Promise<Token | undefined> {
    for (;;) {
      if (this.tokenIndex < this.tokens.length) return this.tokens[this.tokenIndex++]!
      this.tokens = []
      this.tokenIndex = 0
      if (this.ended) return undefined
      const next = await this.iterator.next()
      if (next.done) {
        this.tokens = this.tokenizer.end()
        this.ended = true
      } else {
        this.tokens = this.tokenizer.push(String(next.value))
      }
    }
  }

  async peek(): Promise<Token | undefined> {
    if (!this.hasLookahead) {
      this.lookahead = await this.read()
      this.hasLookahead = true
    }
    return this.lookahead
  }

  async next(): Promise<Token | undefined> {
    const token = await this.peek()
    this.hasLookahead = false
    this.lookahead = undefined
    return token
  }

  async finish(): Promise<void> {
    if (await this.next()) throw new Error("json_invalid")
  }

  close(): void {
    this.stream.destroy()
  }

  async expect(value: string): Promise<void> {
    const token = await this.next()
    if (token?.type !== "punct" || token.value !== value) throw new Error("json_invalid")
  }

  async key(): Promise<string> {
    const token = await this.next()
    if (token?.type !== "string") throw new Error("json_invalid")
    return token.value
  }
}

function isPunct(token: Token | undefined, value: string): boolean {
  return token?.type === "punct" && token.value === value
}

async function take(reader: TokenReader, value: string): Promise<boolean> {
  if (!isPunct(await reader.peek(), value)) return false
  await reader.next()
  return true
}

/** Consumes the separator after a completed array/object item; a trailing comma is left for the caller to reject. */
async function separator(reader: TokenReader, closing: "]" | "}"): Promise<boolean> {
  const token = await reader.next()
  if (token?.type === "punct") {
    if (token.value === closing) return false
    if (token.value === ",") return true
  }
  throw new Error("json_invalid")
}

function setOwn(target: Record<string, unknown>, key: string, value: unknown): void {
  Object.defineProperty(target, key, { value, enumerable: true, configurable: true, writable: true })
}

async function value(reader: TokenReader, depth = 0, budget = { bytes: 0 }): Promise<unknown> {
  if (depth > 100) throw new Error("json_invalid")
  const charge = (bytes: number) => {
    budget.bytes += bytes
    if (budget.bytes > MAX_NESTED_VALUE_BYTES) throw new Error("json_token_too_large")
  }
  const token = await reader.next()
  if (!token) throw new Error("json_invalid")
  if (token.type === "string") { charge(Buffer.byteLength(token.value, "utf8") + 2); return token.value }
  if (token.type === "literal") { charge(8); return token.value }
  if (token.type === "number") { charge(token.value.length); return Number(token.value) }
  if (token.value === "[") {
    charge(32)
    const result: unknown[] = []
    if (await take(reader, "]")) return result
    for (;;) {
      result.push(await value(reader, depth + 1, budget))
      charge(8)
      if (!(await separator(reader, "]"))) return result
    }
  }
  if (token.value === "{") {
    charge(32)
    const result: Record<string, unknown> = {}
    if (await take(reader, "}")) return result
    for (;;) {
      const key = await reader.key()
      charge(Buffer.byteLength(key, "utf8") + 32)
      await reader.expect(":")
      setOwn(result, key, await value(reader, depth + 1, budget))
      charge(8)
      if (!(await separator(reader, "}"))) return result
    }
  }
  throw new Error("json_invalid")
}

function retainedBytes(value: unknown): number {
  if (typeof value === "string") return 24 + value.length * 2
  if (typeof value === "number") return 16
  if (typeof value === "boolean") return 8
  if (value === null || value === undefined) return 8
  if (value instanceof Uint8Array) return 32 + value.byteLength
  if (Array.isArray(value)) {
    let total = 32
    for (const item of value) total += retainedBytes(item)
    return total
  }
  if (typeof value === "object") {
    let total = 32
    for (const [key, item] of Object.entries(value)) total += 32 + key.length * 2 + retainedBytes(item)
    return total
  }
  return 8
}

function confined(directory: string, name: string): string {
  check(ORIGINAL_PATH.test(name), "Ruta de original inválida")
  const root = resolve(directory)
  const target = resolve(root, name)
  check(dirname(target) === root, "Ruta de original inválida")
  return target
}

async function ensureRealDirectory(path: string): Promise<string> {
  await mkdir(path, { recursive: true, mode: 0o700 })
  const info = await lstat(path)
  check(info.isDirectory() && !info.isSymbolicLink(), "El directorio de originales no es seguro")
  return realpath(path)
}

async function writeStaged(directory: string, name: string, content: string): Promise<string> {
  const path = confined(directory, name)
  const handle = await open(path, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600)
  try {
    await handle.writeFile(content, "utf8")
    await handle.sync()
  } finally {
    await handle.close()
  }
  return path
}

async function fileDigest(path: string): Promise<string> {
  const digest = createHash("sha256")
  for await (const chunk of createReadStream(path)) digest.update(chunk as Buffer)
  return digest.digest("hex")
}

function appendCanonical(digest: Hash, value: unknown): void {
  if (Array.isArray(value)) {
    digest.update("[")
    for (const [index, item] of value.entries()) {
      if (index) digest.update(",")
      appendCanonical(digest, item)
    }
    digest.update("]")
    return
  }
  if (value !== null && typeof value === "object") {
    digest.update("{")
    const entries = Object.entries(value).sort(([a], [b]) => a.localeCompare(b))
    for (const [index, [key, item]] of entries.entries()) {
      if (index) digest.update(",")
      digest.update(JSON.stringify(key) ?? "null")
      digest.update(":")
      appendCanonical(digest, item)
    }
    digest.update("}")
    return
  }
  digest.update(JSON.stringify(value) ?? "null")
}

/** Parses the staged original from disk, keeping the raw text and a full canonical string out of memory together. */
async function canonicalHashFile(path: string): Promise<string> {
  const reader = new TokenReader(path)
  try {
    const content = await value(reader)
    await reader.finish()
    const digest = createHash("sha256")
    appendCanonical(digest, content)
    return digest.digest("hex")
  } finally {
    reader.close()
  }
}

function ignoreMissing(error: unknown): void {
  if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
}

const IMPORT_JOURNAL = ".legacy-import-journal.json"
const IMPORT_STAGING = /^\.legacy-import-[A-Za-z0-9]+$/

interface LegacyImportJournal {
  version: 1
  id: string
  staging: string
  names: string[]
  published: string[]
  backups: string[]
  /** SHA-256 of each file published from staging. */
  published_hashes?: Record<string, string>
  /** SHA-256 of each previous destination moved into rollback. */
  backup_hashes?: Record<string, string>
  state: "publishing" | "published" | "committed" | "finalizing" | "rolled_back"
  updated_at: string
}

function importJournalPath(root: string): string {
  return join(root, IMPORT_JOURNAL)
}

async function writeImportJournal(root: string, journal: LegacyImportJournal): Promise<void> {
  const path = importJournalPath(root)
  let existing: LegacyImportJournal | null = null
  try { existing = await readImportJournal(root) } catch { throw new Error("legacy_import_cleanup_pending") }
  if (existing && existing.id !== journal.id) throw new Error("legacy_import_cleanup_pending")
  const temp = `${path}.${process.pid}.${randomUUID()}.tmp`
  const handle = await open(temp, "wx", 0o600)
  try { await handle.writeFile(JSON.stringify(journal)); await handle.sync() } finally { await handle.close() }
  await renameWithRetryAsync(temp, path)
  await fsyncDirectory(root)
}

async function readImportJournal(root: string): Promise<LegacyImportJournal | null> {
  const text = await readFile(importJournalPath(root), "utf8").catch(error => {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  })
  if (text === null) return null
  let value: Partial<LegacyImportJournal>
  try { value = JSON.parse(text) as Partial<LegacyImportJournal> } catch { throw new Error("legacy_import_journal_invalid") }
  if (value.version !== 1 || typeof value.id !== "string" || !value.id || typeof value.staging !== "string" || !IMPORT_STAGING.test(value.staging)) throw new Error("legacy_import_journal_invalid")
  if (!Array.isArray(value.names) || !Array.isArray(value.published) || !Array.isArray(value.backups)) throw new Error("legacy_import_journal_invalid")
  for (const name of [...value.names, ...value.published, ...value.backups]) {
    if (typeof name !== "string" || !ORIGINAL_PATH.test(name)) throw new Error("legacy_import_journal_invalid")
  }
  const validHashes = (input: unknown): input is Record<string, string> => {
    if (input === undefined) return true
    if (typeof input !== "object" || input === null || Array.isArray(input)) return false
    return Object.entries(input).every(([name, hash]) => ORIGINAL_PATH.test(name) && typeof hash === "string" && /^[a-f0-9]{64}$/.test(hash))
  }
  if (!validHashes(value.published_hashes) || !validHashes(value.backup_hashes)) throw new Error("legacy_import_journal_invalid")
  if (value.state !== "publishing" && value.state !== "published" && value.state !== "committed" && value.state !== "finalizing" && value.state !== "rolled_back") throw new Error("legacy_import_journal_invalid")
  if (typeof value.updated_at !== "string") throw new Error("legacy_import_journal_invalid")
  return {
    version: 1,
    id: value.id,
    staging: value.staging,
    names: [...new Set(value.names)],
    published: [...new Set(value.published)],
    backups: [...new Set(value.backups)],
    ...(value.published_hashes ? { published_hashes: { ...value.published_hashes } } : {}),
    ...(value.backup_hashes ? { backup_hashes: { ...value.backup_hashes } } : {}),
    state: value.state,
    updated_at: value.updated_at,
  }
}

async function withLegacyImportLock<T>(directory: string, action: () => Promise<T>): Promise<T> {
  const backups = join(directory, "backups")
  await mkdir(backups, { recursive: true, mode: 0o700 })
  const release = await acquireFileLock(join(backups, ".legacy-import.lock"), { timeoutMs: 10 * 60_000 })
  try { return await action() } finally { await release() }
}

/**
 * Publishes staged originals with a persistent rollback journal. Existing files are moved aside,
 * never followed or overwritten through a link, and restored if the SQL transaction fails.
 */
class OriginalPublication {
  private readonly journal: LegacyImportJournal
  private active = false

  constructor(
    private readonly root: string,
    private readonly staging: string,
    private readonly directory: string,
    names: readonly string[],
    id: string,
  ) {
    this.journal = {
      version: 1,
      id,
      staging: basename(staging),
      names: [...names],
      published: [],
      backups: [],
      state: "publishing",
      updated_at: new Date().toISOString(),
    }
  }

  private async persist(state: LegacyImportJournal["state"] = this.journal.state): Promise<void> {
    this.journal.state = state
    this.journal.updated_at = new Date().toISOString()
    await writeImportJournal(this.root, this.journal)
  }

  get record(): LegacyImportJournal {
    return {
      ...this.journal,
      names: [...this.journal.names],
      published: [...this.journal.published],
      backups: [...this.journal.backups],
      published_hashes: { ...this.journal.published_hashes },
      backup_hashes: { ...this.journal.backup_hashes },
    }
  }

  async publish(): Promise<void> {
    const directory = await ensureRealDirectory(this.directory)
    const rollback = join(this.staging, "rollback")
    await mkdir(rollback, { mode: 0o700 })
    const targets = new Map<string, string>()
    for (const name of this.journal.names) {
      const target = confined(directory, name)
      const info = await lstat(target).catch(error => {
        if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
        throw error
      })
      check(!info || (info.isFile() && !info.isSymbolicLink()), "El destino de un original no es un archivo regular")
      targets.set(name, target)
    }
    this.journal.published_hashes = {}
    this.journal.backup_hashes = {}
    this.active = true
    await this.persist("publishing")
    for (const name of this.journal.names) {
      const target = targets.get(name)!
      const info = await lstat(target).catch(error => {
        if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
        throw error
      })
      if (info) {
        check(info.isFile() && !info.isSymbolicLink(), "El destino de un original no es un archivo regular")
        this.journal.backups = [...new Set([...this.journal.backups, name])]
        this.journal.backup_hashes[name] = await fileDigest(target)
        await this.persist()
        await renameWithRetryAsync(target, confined(rollback, name))
        await fsyncDirectory(rollback)
      }
      this.journal.published = [...new Set([...this.journal.published, name])]
      this.journal.published_hashes[name] = await fileDigest(confined(this.staging, name))
      await this.persist()
      await renameWithRetryAsync(confined(this.staging, name), target)
      await fsyncDirectory(dirname(target))
    }
    await this.persist("published")
  }

  async rollback(): Promise<void> {
    if (!this.active && !existsSync(importJournalPath(this.root))) return
    this.active = false
    const journal = await readImportJournal(this.root) ?? this.journal
    await rollbackImportFiles(this.root, journal)
  }

  async finalize(): Promise<void> {
    this.active = false
    await rm(join(this.staging, "rollback"), { recursive: true, force: true })
    await fsyncDirectory(this.staging)
  }
}

async function commitMarkerIds(db: MemoryDatabase, writer = false): Promise<string[]> {
  const query = <T,>(sql: string, params: unknown[] = []) => writer ? db.queryWriter<T>(sql, params) : db.query<T>(sql, params)
  const table = await query<{ name: string }>("SELECT name FROM sqlite_schema WHERE type='table' AND name='legacy_import_commits'")
  if (!table.length) return []
  const rows = await query<{ id: string }>("SELECT id FROM legacy_import_commits ORDER BY id")
  return rows.map(row => row.id)
}

async function hasCommitMarker(db: MemoryDatabase, id: string): Promise<boolean> {
  const table = await db.query<{ name: string }>("SELECT name FROM sqlite_schema WHERE type='table' AND name='legacy_import_commits'")
  if (!table.length) return false
  const rows = await db.query<{ id: string }>("SELECT id FROM legacy_import_commits WHERE id=$1", [id])
  return rows.length > 0
}

/** Roll-forward of a durable commit: files first, then the SQL marker. Never rolls back. */
async function finalizeCommittedImport(db: MemoryDatabase, root: string, journal: LegacyImportJournal): Promise<void> {
  // the journal enters a recoverable finalizing phase before anything is
  // removed. Recovery completes the same sequence whether or not the marker
  // and staging are still present.
  await writeImportJournal(root, { ...journal, state: "finalizing", updated_at: new Date().toISOString() })
  await rm(join(root, journal.staging, "rollback"), { recursive: true, force: true })
  await rm(join(root, journal.staging), { recursive: true, force: true })
  await fsyncDirectory(root)
  const markerTable = await db.query("SELECT name FROM sqlite_schema WHERE type='table' AND name='legacy_import_commits'")
  if (markerTable.length) {
    await db.transaction(async sql => { await sql.query("DELETE FROM legacy_import_commits WHERE id=$1", [journal.id]) })
  }
  await rm(importJournalPath(root), { force: true })
  await fsyncDirectory(root)
}

async function removeImportJournal(root: string): Promise<void> {
  await rm(importJournalPath(root), { force: true })
  await fsyncDirectory(root)
}

function legacyStateUncertain(cause: string): Error {
  return Object.assign(new Error("legacy_import_state_uncertain"), { code: "legacy_import_state_uncertain", detail: cause })
}

async function fileDigestIfRegular(path: string): Promise<string | null> {
  try {
    const info = await lstat(path)
    if (!info.isFile() || info.isSymbolicLink()) return null
    return await fileDigest(path)
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
}

/** all rollback evidence is checked before the first mutation. */
async function rollbackEvidenceForName(root: string, journal: LegacyImportJournal, name: string): Promise<"restore" | "already_restored" | "remove" | "none"> {
  const target = confined(join(root, "originals"), name)
  const backup = confined(join(root, journal.staging, "rollback"), name)
  const targetDigest = await fileDigestIfRegular(target)
  if (journal.backups.includes(name)) {
    const expectedBackup = journal.backup_hashes?.[name]
    if (!expectedBackup) throw legacyStateUncertain("backup_hash_missing")
    const backupDigest = await fileDigestIfRegular(backup)
    if (backupDigest) {
      if (backupDigest !== expectedBackup) throw legacyStateUncertain("backup_hash_mismatch")
    } else if (targetDigest !== expectedBackup) {
      throw legacyStateUncertain("backup_missing")
    }
    if (!journal.published.includes(name)) {
      if (!targetDigest) return "restore"
      if (targetDigest === expectedBackup) return "already_restored"
      throw legacyStateUncertain("rollback_unproven")
    }
    if (targetDigest === expectedBackup) return "already_restored"
    const published = journal.published_hashes?.[name]
    if (targetDigest && published && targetDigest === published) return "restore"
    throw legacyStateUncertain("rollback_unproven")
  }
  if (journal.published.includes(name)) {
    if (!targetDigest) return "none"
    const published = journal.published_hashes?.[name]
    if (!published || targetDigest !== published) throw legacyStateUncertain("rollback_unproven")
    return "remove"
  }
  return "none"
}

async function assertRollbackEvidence(root: string, journal: LegacyImportJournal): Promise<void> {
  for (const name of journal.names) await rollbackEvidenceForName(root, journal, name)
}

async function rollbackImportFiles(root: string, journal: LegacyImportJournal): Promise<void> {
  await assertRollbackEvidence(root, journal)
  const directory = join(root, "originals")
  for (const name of [...journal.names].reverse()) {
    // revalidate under the same lock immediately before mutating.
    const action = await rollbackEvidenceForName(root, journal, name)
    const target = confined(directory, name)
    const backup = confined(join(root, journal.staging, "rollback"), name)
    if (action === "restore") {
      await mkdir(dirname(target), { recursive: true, mode: 0o700 })
      await renameWithRetryAsync(backup, target)
      await fsyncDirectory(dirname(target))
    } else if (action === "remove") {
      await unlink(target).catch(ignoreMissing)
    }
  }
  await rm(join(root, journal.staging), { recursive: true, force: true })
  await removeImportJournal(root)
}

async function hasAnyCommitMarker(db: MemoryDatabase): Promise<boolean> {
  return (await commitMarkerIds(db)).length > 0
}

export async function legacyImportCleanupPending(db: MemoryDatabase): Promise<boolean> {
  return hasAnyCommitMarker(db)
}

const CLEANUP_BACKOFF = [1_000, 2_000, 5_000, 10_000, 30_000, 60_000]
const MAX_CLEANUP_ATTEMPTS = 10

interface LegacyCleanupTask {
  generation: number
  attempts: number
  timer: NodeJS.Timeout | null
  inFlight: Promise<void> | null
  cancelled: boolean
}

const cleanupTasks = new Map<string, LegacyCleanupTask>()
let cleanupGeneration = 0

function cancelScheduledCleanup(directory: string): void {
  const task = cleanupTasks.get(directory)
  if (!task) return
  task.cancelled = true
  if (task.timer) clearTimeout(task.timer)
  cleanupTasks.delete(directory)
}

/** close() cancels timers and waits for the attempt already in flight. */
export async function closeLegacyImportCleanup(directory: string): Promise<void> {
  const task = cleanupTasks.get(directory)
  if (!task) return
  task.cancelled = true
  if (task.timer) clearTimeout(task.timer)
  cleanupTasks.delete(directory)
  if (task.inFlight) await task.inFlight.catch(() => undefined)
}

async function cleanupCommittedImport(db: MemoryDatabase, directory: string, expectedId: string): Promise<void> {
  const state = await classifyLegacyImport(db, directory)
  if (state.journalError) throw legacyStateUncertain("journal_invalid")
  if (state.markerIds.length > 1) throw legacyStateUncertain("markers_multiple")
  if (state.journal) {
    const journal = state.journal
    if (journal.id !== expectedId) throw legacyStateUncertain("id_mismatch")
    if (state.staging.some(name => name !== journal.staging)) throw legacyStateUncertain("staging_mismatch")
    if (state.markerIds.length === 1 && state.markerIds[0] !== journal.id) throw legacyStateUncertain("id_mismatch")
    if (journal.state === "rolled_back") throw legacyStateUncertain("journal_rolled_back")
    if (journal.state === "finalizing") {
      await finalizeCommittedImport(db, directory, journal)
      return
    }
    if (journal.state === "committed") {
      if (state.markerIds.length === 0) {
        if (state.staging.includes(journal.staging)) return
        await removeImportJournal(directory)
        return
      }
      await finalizeCommittedImport(db, directory, journal)
      return
    }
    if (state.markerIds.length !== 1 || state.markerIds[0] !== journal.id) return
    await finalizeCommittedImport(db, directory, journal)
    return
  }
  if (state.staging.length) throw legacyStateUncertain("staging_without_journal")
  if (state.markerIds.length === 0) return
  if (state.markerIds.length === 1 && state.markerIds[0] === expectedId) {
    // Legacy finalize order could leave the marker after removing the journal.
    await db.transaction(async sql => { await sql.query("DELETE FROM legacy_import_commits WHERE id=$1", [expectedId]) })
    return
  }
  throw legacyStateUncertain("marker_without_journal")
}

function scheduleCommittedCleanup(db: MemoryDatabase, directory: string, journal: LegacyImportJournal): void {
  cancelScheduledCleanup(directory)
  const task: LegacyCleanupTask = { generation: ++cleanupGeneration, attempts: 0, timer: null, inFlight: null, cancelled: false }
  cleanupTasks.set(directory, task)
  const run = async (): Promise<void> => {
    if (cleanupTasks.get(directory) !== task || task.cancelled) return
    task.attempts += 1
    if (task.attempts > MAX_CLEANUP_ATTEMPTS) {
      console.error(`[legacy-import] limpieza de commit pendiente: se agotaron ${MAX_CLEANUP_ATTEMPTS} intentos`)
      cleanupTasks.delete(directory)
      return
    }
    try {
      task.inFlight = withLegacyImportLock(directory, () => db.withOriginals(async () => {
        if (cleanupTasks.get(directory) !== task || task.cancelled) return
        // a closed database ends the task without rescheduling.
        await db.query("SELECT 1")
        // the retry uses the same full classification as recovery. An
        // unreadable or foreign journal/staging/marker is never treated as absent.
        await cleanupCommittedImport(db, directory, journal.id)
      }))
      await task.inFlight
      if (cleanupTasks.get(directory) === task) cleanupTasks.delete(directory)
    } catch (error) {
      const code = (error as NodeJS.ErrnoException)?.code ?? "error"
      console.error(`[legacy-import] limpieza de commit pendiente (${code})`)
      if (cleanupTasks.get(directory) !== task || task.cancelled) return
      if (task.attempts >= MAX_CLEANUP_ATTEMPTS) {
        cleanupTasks.delete(directory)
        return
      }
      const delay = CLEANUP_BACKOFF[Math.min(task.attempts - 1, CLEANUP_BACKOFF.length - 1)]!
      task.timer = setTimeout(() => { task.timer = null; void run() }, delay)
      task.timer.unref()
    }
  }
  task.timer = setTimeout(() => { task.timer = null; void run() }, CLEANUP_BACKOFF[0]!)
  task.timer.unref()
}

interface LegacyImportClassification {
  journal: LegacyImportJournal | null
  journalError: unknown
  markerIds: string[]
  staging: string[]
}

async function classifyLegacyImport(db: MemoryDatabase, directory: string): Promise<LegacyImportClassification> {
  let journal: LegacyImportJournal | null = null
  let journalError: unknown = null
  try { journal = await readImportJournal(directory) } catch (error) { journalError = error }
  const markerIds = await commitMarkerIds(db)
  const entries = await readdir(directory, { withFileTypes: true }).catch((error: NodeJS.ErrnoException) => {
    if (error.code === "ENOENT") return []
    throw error
  })
  const staging = entries.filter(entry => entry.isDirectory() && IMPORT_STAGING.test(entry.name)).map(entry => entry.name)
  return { journal, journalError, markerIds, staging }
}

let cleanDirectory: { path: string; stamp: string } | undefined

async function legacyImportFilesPending(directory: string): Promise<boolean> {
  if (existsSync(importJournalPath(directory))) return true
  const info = await lstat(directory, { bigint: true })
  const stamp = `${info.dev}:${info.ino}:${info.ctimeNs}:${info.mtimeNs}`
  if (info.isDirectory() && cleanDirectory?.path === directory && cleanDirectory.stamp === stamp) return false
  const entries = await readdir(directory, { withFileTypes: true }).catch((error: NodeJS.ErrnoException) => {
    if (error.code === "ENOENT") return []
    throw error
  })
  const pending = entries.some(entry => entry.isDirectory() && IMPORT_STAGING.test(entry.name))
  if (!pending && info.isDirectory()) cleanDirectory = { path: directory, stamp }
  return pending
}

export interface LegacyImportRecovery {
  action: "none" | "committed" | "rolled_back"
  cleanup_pending?: boolean
}

/** Resolves an interrupted legacy import before the memory opens: the COMMIT marker decides SQL and files together. */
export async function recoverLegacyImports(db: MemoryDatabase, directory: string): Promise<LegacyImportRecovery> {
  // with no journal or staging, the first reader stays in stop.initialize.
  // still blocks a SQL marker without a journal, read through the open writer.
  if (!(await legacyImportFilesPending(directory))) {
    const markerIds = await commitMarkerIds(db, true)
    if (markerIds.length) throw legacyStateUncertain("marker_without_journal")
    return { action: "none" }
  }
  return withLegacyImportLock(directory, () => db.withOriginals(async () => {
    const state = await classifyLegacyImport(db, directory)
    if (state.journalError) throw legacyStateUncertain("journal_invalid")
    if (state.markerIds.length > 1) throw legacyStateUncertain("markers_multiple")
    if (state.journal) {
      const journal = state.journal
      if (state.staging.some(name => name !== journal.staging)) throw legacyStateUncertain("staging_mismatch")
      const stagingPresent = state.staging.includes(journal.staging)
      if (journal.state === "finalizing" || state.markerIds.length === 1) {
        if (state.markerIds.length === 1 && state.markerIds[0] !== journal.id) throw legacyStateUncertain("id_mismatch")
        if (journal.state === "rolled_back") throw legacyStateUncertain("journal_rolled_back")
        try {
          await finalizeCommittedImport(db, directory, journal)
          cancelScheduledCleanup(directory)
          return { action: "committed" }
        } catch {
          scheduleCommittedCleanup(db, directory, journal)
          return { action: "committed", cleanup_pending: true }
        }
      }
      if (journal.state === "committed") {
        throw legacyStateUncertain("marker_missing")
      }
      if (journal.state === "rolled_back") throw legacyStateUncertain("journal_rolled_back")
      if (!stagingPresent) throw legacyStateUncertain("staging_missing")
      await assertRollbackEvidence(directory, journal)
      await rollbackImportFiles(directory, journal)
      cancelScheduledCleanup(directory)
      return { action: "rolled_back" }
    }
    if (state.staging.length) throw legacyStateUncertain("staging_without_journal")
    if (state.markerIds.length) throw legacyStateUncertain("marker_without_journal")
    return { action: "none" }
  }))
}

interface PendingBatch {
  table: string
  signature: string
  insert: string
  keys: string[]
  converters: Array<(value: unknown) => unknown>
  rows: unknown[][]
  bytes: number
}

export interface LegacyImportResult {
  imported: true
  schema_version: number
  exported_at: string
  counts: Record<string, number>
  originals: number
  duration_ms: number
  cleanup_pending?: boolean
}

/** Streams the legacy agenthub-memory-v1 JSON into an empty memory. */
export async function importLegacyJson(store: MemoryStore, path: string): Promise<LegacyImportResult> {
  const started = Date.now()
  const journalId = randomUUID()
  let staging: string | undefined
  let reader: TokenReader | undefined
  let publication: OriginalPublication | undefined
  let result: LegacyImportResult | undefined
  let committed = false
  let rollbackFailed = false
  let preserveStaging = false
  try {
    const recovery = await recoverLegacyImports(store.db, store.directory)
    if (recovery.cleanup_pending || await legacyImportCleanupPending(store.db)) throw new Error("legacy_import_cleanup_pending")
    return await withLegacyImportLock(store.directory, async () => {
      await mkdir(store.directory, { recursive: true, mode: 0o700 })
      return await store.db.withOriginals(async () => {
      // preconditions are checked inside the critical section, before staging.
      const pending = await classifyLegacyImport(store.db, store.directory)
      if (pending.journalError || pending.journal || pending.staging.length || pending.markerIds.length) {
        throw new Error("legacy_import_cleanup_pending")
      }
      const stagingDirectory = await mkdtemp(join(await realpath(store.directory), ".legacy-import-"))
      staging = stagingDirectory
      try {
        result = await store.db.transaction(async sql => {
      check(!(await sql.query("SELECT id FROM entities LIMIT 1")).length, "La importación requiere una memoria vacía para preservar los datos existentes", 409)
      await sql.query("PRAGMA defer_foreign_keys=ON")
      reader = new TokenReader(path)
      const header: Record<string, unknown> = {}
      const counts: Record<string, number> = {}
      const present = new Set<string>()
      const versionOriginals = new Map<string, string>()
      const staged = new Map<string, string>()
      let originals = 0
      let batch: PendingBatch | undefined
      const flush = async () => {
        const current = batch
        if (!current?.rows.length) return
        const rows = current.rows
        current.rows = []
        current.bytes = 0
        await sql.many(current.insert, rows)
      }
      const columnsFor = async (table: string) => {
        const columns = await sql.query<{ name: string; type: string }>(`SELECT name,type FROM pragma_table_info('${table}') WHERE name<>'rid' AND name NOT IN ('values_z','values_version')`)
        check(columns.length > 0, `Tabla desconocida en el respaldo: ${table}`)
        return columns
      }
      await reader.expect("{")
      if (!(await take(reader, "}"))) {
        for (;;) {
          const key = await reader.key()
          await reader.expect(":")
          if (!TOP_LEVEL_KEYS.has(key)) throw new Error("json_unknown_field")
          if (key === "tables") {
            await reader.expect("{")
            if (!(await take(reader, "}"))) {
              for (;;) {
                const table = await reader.key()
                check((tables as readonly string[]).includes(table), `Tabla desconocida en el respaldo: ${table}`)
                present.add(table)
                await reader.expect(":")
                await reader.expect("[")
                const columns = await columnsFor(table)
                if (!(await take(reader, "]"))) {
                  for (;;) {
                    const row = await value(reader) as Record<string, unknown>
                    check(row && typeof row === "object" && !Array.isArray(row), "Fila inválida en el respaldo")
                    const normalized = normalizeBackupRow(table, row, Number(header.schema_version ?? 0), String(header.exported_at ?? ""))
                    const keys = [...new Set(Object.keys(normalized))].filter(key => key !== "search_text")
                    check(keys.every(key => columns.some(column => column.name === key)), "El respaldo contiene columnas desconocidas")
                    const signature = keys.join("\u0000")
                    if (!batch || batch.table !== table || batch.signature !== signature) {
                      await flush()
                      const converters = keys.map(key => storageConverter(columns.find(column => column.name === key)!.type))
                      const insert = `INSERT INTO ${table}(${keys.map(key => `"${key}"`).join(",")}) VALUES(${keys.map((_, index) => `$${index + 1}`).join(",")})`
                      batch = { table, signature, insert, keys, converters, rows: [], bytes: 0 }
                    }
                    const current = batch
                    const values = current.keys.map((key, index) => current.converters[index]!(table === "connectors" && key === "enabled" ? false : normalized[key]))
                    const rowBytes = retainedBytes(values)
                    if (current.rows.length && current.bytes + rowBytes > MAX_BATCH_BYTES) {
                      await flush()
                    }
                    current.rows.push(values)
                    current.bytes += rowBytes
                    if (table === "versions") {
                      const originalPath = String(normalized.original_path)
                      check(ORIGINAL_PATH.test(originalPath), "Ruta de original inválida")
                      const contentHash = String(normalized.content_hash)
                      const previous = versionOriginals.get(originalPath)
                      check(previous === undefined || previous === contentHash, "El respaldo tiene un original con hashes contradictorios")
                      versionOriginals.set(originalPath, contentHash)
                    }
                    counts[table] = (counts[table] ?? 0) + 1
                    if (current.bytes >= MAX_BATCH_BYTES) await flush()
                    if (!(await separator(reader, "]"))) break
                  }
                }
                await flush()
                if (!(await separator(reader, "}"))) break
              }
            }
            if (!(await separator(reader, "}"))) break
            continue
          }
          if (key === "originals") {
            await reader.expect("{")
            if (!(await take(reader, "}"))) {
              for (;;) {
                const originalPath = await reader.key()
                check(ORIGINAL_PATH.test(originalPath), "Ruta de original inválida")
                check(!staged.has(originalPath), "El respaldo contiene un original duplicado")
                await reader.expect(":")
                const content = await value(reader)
                check(typeof content === "string", "Original inválido en el respaldo")
                staged.set(originalPath, await writeStaged(stagingDirectory, originalPath, content))
                originals++
                if (!(await separator(reader, "}"))) break
              }
            }
            if (!(await separator(reader, "}"))) break
            continue
          }
          header[key] = await value(reader)
          if (!(await separator(reader, "}"))) break
        }
      }
      await reader.finish()
      reader.close()
      reader = undefined
      check(header.format === "agenthub-memory-v1", "Formato de respaldo inválido")
      const schemaVersion = Number(header.schema_version)
      check(Number.isInteger(schemaVersion) && schemaVersion >= 1 && schemaVersion <= BACKUP_SCHEMA_VERSION, "El respaldo requiere una versión de esquema compatible")
      const exportedAt = String(header.exported_at ?? "")
      check(exportedAt, "El respaldo no tiene fecha de exportación")
      for (const table of requiredTables) check(present.has(table), `Falta la tabla ${table}`)
      const actual: Record<string, number> = {}
      for (const table of present) actual[table] = Number((await sql.query<{ n: number }>(`SELECT count(*) AS n FROM ${table}`))[0]!.n)
      const countKeys = new Set([...Object.keys(actual), ...Object.keys(counts)])
      for (const table of countKeys) check((actual[table] ?? 0) === (counts[table] ?? 0), `Los conteos importados no coinciden: ${table} (${actual[table] ?? 0} != ${counts[table] ?? 0})`)
      await applyRestoredState(sql, schemaVersion, exportedAt)
      // El control de entrada usa las filas del archivo. El informe refleja los recibos reconstruidos.
      counts.chat_read_receipts = Number((await sql.query("SELECT count(*) AS n FROM chat_read_receipts"))[0]!.n)
      for (const [originalPath, contentHash] of versionOriginals) {
        const stagedPath = staged.get(originalPath)
        check(stagedPath, "El respaldo tiene un original faltante o inválido")
        const rawHash = await fileDigest(stagedPath)
        // Originals written by the exporter are already canonical JSON, so hashing their bytes is
        // equivalent to hash(canonical(JSON.parse(...))). Other valid JSON uses the compatibility path.
        const actualHash = rawHash === contentHash ? rawHash : await canonicalHashFile(stagedPath)
        check(actualHash === contentHash, "El respaldo tiene un original alterado")
      }
      for (const originalPath of staged.keys()) check(versionOriginals.has(originalPath), "El respaldo tiene un original que no corresponde a ninguna versión")
      check(staged.size === versionOriginals.size, "El respaldo tiene originales que no corresponden a sus versiones")
      // The SQL statements, restored state and original hashes are confirmed at this point.
      // Publication is journaled so any later failure, including COMMIT, restores the destination.
      publication = new OriginalPublication(store.directory, stagingDirectory, join(store.directory, "originals"), [...staged.keys()], journalId)
      await publication.publish()
      await sql.query("CREATE TABLE IF NOT EXISTS legacy_import_commits (id TEXT PRIMARY KEY, committed_at TEXT NOT NULL)")
      await sql.query("INSERT INTO legacy_import_commits(id,committed_at) VALUES($1,$2)", [journalId, new Date().toISOString()])
      result = { imported: true, schema_version: schemaVersion, exported_at: exportedAt, counts, originals, duration_ms: Date.now() - started }
      return result
        })
        committed = true
        const record = publication!.record
        try {
          await finalizeCommittedImport(store.db, store.directory, record)
          cancelScheduledCleanup(store.directory)
          return result
        } catch {
          scheduleCommittedCleanup(store.db, store.directory, record)
          return { ...result, cleanup_pending: true }
        }
      } catch (error) {
        // a failed marker read is not proof that COMMIT did not happen.
        let marker = false
        if (publication) {
          try {
            marker = await hasCommitMarker(store.db, journalId)
          } catch {
            preserveStaging = true
            throw legacyStateUncertain("commit_marker_read_failed")
          }
        }
        if (committed || marker) {
          preserveStaging = true
          const record = publication?.record
          if (record) scheduleCommittedCleanup(store.db, store.directory, record)
          if (result) return { ...result, cleanup_pending: true }
          throw new Error("legacy_import_cleanup_pending")
        }
        if (!committed) {
          try { await publication?.rollback() } catch (rollbackError) {
            rollbackFailed = true
            throw new AggregateError([error, rollbackError], "legacy_import_rollback_failed")
          }
        }
        throw error
      }
    })
    })
  } finally {
    reader?.close()
    if (staging && !rollbackFailed && !committed && !preserveStaging) await rm(staging, { recursive: true, force: true }).catch(() => undefined)
  }
}

export function legacyImportDigest(path: string): Promise<string> {
  return fileDigest(path)
}
