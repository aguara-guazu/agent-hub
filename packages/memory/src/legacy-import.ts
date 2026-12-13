import { createHash, randomUUID } from "node:crypto"
import { createReadStream } from "node:fs"
import { mkdir, readFile, rm, writeFile, copyFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import type { MemoryStore } from "./store.js"
import { hash } from "./store.js"
import { storageConverter } from "./database.js"
import { BACKUP_SCHEMA_VERSION, requiredTables, tables, applyRestoredState, normalizeBackupRow } from "./backup.js"
import { check } from "./contracts.js"

type Token =
  | { type: "string"; value: string }
  | { type: "number"; value: string }
  | { type: "literal"; value: boolean | null }
  | { type: "punct"; value: "{" | "}" | "[" | "]" | ":" | "," }

/** Small streaming JSON tokenizer; it keeps memory bounded regardless of the backup size. */
class JsonTokenizer {
  private buffer = ""
  private position = 0
  push(chunk: string): Token[] {
    this.buffer += chunk
    return this.drain(false)
  }
  end(): Token[] {
    const tokens = this.drain(true)
    if (this.buffer.slice(this.position).trim()) throw new Error("json_invalid")
    return tokens
  }
  private drain(final: boolean): Token[] {
    const tokens: Token[] = []
    for (;;) {
      while (/\s/.test(this.buffer[this.position] ?? "")) this.position++
      if (this.position >= this.buffer.length) break
      const start = this.position, char = this.buffer[this.position]!
      if (char === '"') {
        let index = start + 1, escaped = false, closed = false
        for (; index < this.buffer.length; index++) {
          const current = this.buffer[index]!
          if (escaped) { escaped = false; continue }
          if (current === "\\") { escaped = true; continue }
          if (current === '"') { closed = true; break }
        }
        if (!closed) break
        tokens.push({ type: "string", value: JSON.parse(this.buffer.slice(start, index + 1)) as string })
        this.position = index + 1
        continue
      }
      if (/[0-9-]/.test(char)) {
        let index = start + 1
        while (index < this.buffer.length && /[0-9eE+.-]/.test(this.buffer[index]!)) index++
        if (index >= this.buffer.length && !final) break
        const raw = this.buffer.slice(start, index)
        if (!/^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?$/.test(raw)) throw new Error("json_invalid")
        tokens.push({ type: "number", value: raw })
        this.position = index
        continue
      }
      if (char === "t" || char === "f" || char === "n") {
        const literal = char === "t" ? "true" : char === "f" ? "false" : "null"
        if (this.buffer.length - start < literal.length) break
        if (this.buffer.slice(start, start + literal.length) !== literal) throw new Error("json_invalid")
        tokens.push({ type: "literal", value: literal === "true" ? true : literal === "false" ? false : null })
        this.position = start + literal.length
        continue
      }
      if ("{}[]:,".includes(char)) {
        tokens.push({ type: "punct", value: char as "{" | "}" | "[" | "]" | ":" | "," })
        this.position++
        continue
      }
      throw new Error("json_invalid")
    }
    if (this.position > 0) {
      this.buffer = this.buffer.slice(this.position)
      this.position = 0
    }
    return tokens
  }
}

class TokenReader {
  private readonly tokenizer = new JsonTokenizer()
  private readonly iterator: AsyncIterator<string>
  private tokens: Token[] = []
  private unread: Token[] = []
  private ended = false
  constructor(path: string) {
    const stream = createReadStream(path, { encoding: "utf8" })
    this.iterator = stream[Symbol.asyncIterator]() as AsyncIterator<string>
  }
  async peek(): Promise<Token | undefined> {
    if (this.unread.length) return this.unread[this.unread.length - 1]
    while (!this.tokens.length && !this.ended) {
      const next = await this.iterator.next()
      if (next.done) { this.tokens.push(...this.tokenizer.end()); this.ended = true }
      else this.tokens.push(...this.tokenizer.push(String(next.value)))
    }
    const token = this.tokens.shift()
    if (!token) return undefined
    this.unread.push(token)
    return token
  }
  async next(): Promise<Token | undefined> {
    const token = await this.peek()
    if (token) this.unread.pop()
    return token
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

async function value(reader: TokenReader, depth = 0): Promise<unknown> {
  if (depth > 100) throw new Error("json_invalid")
  const token = await reader.next()
  if (!token) throw new Error("json_invalid")
  if (token.type === "string" || token.type === "literal") return token.value
  if (token.type === "number") return Number(token.value)
  if (token.value === "[") {
    const result: unknown[] = []
    for (;;) {
      const next = await reader.peek()
      if (!next) throw new Error("json_invalid")
      if (next.type === "punct" && next.value === "]") { await reader.next(); return result }
      if (next.type === "punct" && next.value === ",") { await reader.next(); continue }
      result.push(await value(reader, depth + 1))
    }
  }
  if (token.value === "{") {
    const result: Record<string, unknown> = {}
    for (;;) {
      const next = await reader.peek()
      if (!next) throw new Error("json_invalid")
      if (next.type === "punct" && next.value === "}") { await reader.next(); return result }
      if (next.type === "punct" && next.value === ",") { await reader.next(); continue }
      const key = await reader.key()
      await reader.expect(":")
      result[key] = await value(reader, depth + 1)
    }
  }
  throw new Error("json_invalid")
}

export interface LegacyImportResult {
  imported: true
  schema_version: number
  exported_at: string
  counts: Record<string, number>
  originals: number
  duration_ms: number
}

/** Streams the legacy agenthub-memory-v1 JSON into an empty memory without materializing the file. */
export async function importLegacyJson(store: MemoryStore, path: string): Promise<LegacyImportResult> {
  const started = Date.now()
  const staging = join(tmpdir(), `hub-import-${randomUUID()}`)
  await mkdir(staging, { mode: 0o700 })
  try {
    return await store.db.withOriginals(() => store.db.transaction(async sql => {
      check(!(await sql.query("SELECT id FROM entities LIMIT 1")).length, "La importación requiere una memoria vacía para preservar los datos existentes", 409)
      await sql.query("PRAGMA defer_foreign_keys=ON")
      const reader = new TokenReader(path)
      const header: Record<string, unknown> = {}
      const counts: Record<string, number> = {}
      const present = new Set<string>()
      const versionOriginals = new Map<string, string>()
      const batches = new Map<string, { keys: string[]; converters: Array<(value: unknown) => unknown>; rows: unknown[][] }>()
      let originals = 0
      const flush = async (table: string) => {
        const batch = batches.get(table)
        if (!batch?.rows.length) return
        const insert = `INSERT INTO ${table}(${batch.keys.map(key => `"${key}"`).join(",")}) VALUES(${batch.keys.map((_, index) => `$${index + 1}`).join(",")})`
        await sql.many(insert, batch.rows)
        batch.rows = []
      }
      const columnsFor = async (table: string) => {
        const columns = await sql.query<{ name: string; type: string }>(`SELECT name,type FROM pragma_table_info('${table}') WHERE name<>'rid'`)
        check(columns.length > 0, `Tabla desconocida en el respaldo: ${table}`)
        return columns
      }
      await reader.expect("{")
      for (;;) {
        const token = await reader.peek()
        if (!token) throw new Error("json_invalid")
        if (token.type === "punct" && token.value === "}") { await reader.next(); break }
        if (token.type === "punct" && token.value === ",") { await reader.next(); continue }
        const key = await reader.key()
        await reader.expect(":")
        if (!["format", "schema_version", "exported_at", "tables", "originals"].includes(key)) throw new Error("json_unknown_field")
        if (key === "tables") {
          await reader.expect("{")
          for (;;) {
            const tableToken = await reader.peek()
            if (!tableToken) throw new Error("json_invalid")
            if (tableToken.type === "punct" && tableToken.value === "}") { await reader.next(); break }
            if (tableToken.type === "punct" && tableToken.value === ",") { await reader.next(); continue }
            const table = await reader.key()
            check((tables as readonly string[]).includes(table), `Tabla desconocida en el respaldo: ${table}`)
            present.add(table)
            await reader.expect(":")
            await reader.expect("[")
            const columns = await columnsFor(table)
            for (;;) {
              const rowToken = await reader.peek()
              if (!rowToken) throw new Error("json_invalid")
              if (rowToken.type === "punct" && rowToken.value === "]") { await reader.next(); break }
              if (rowToken.type === "punct" && rowToken.value === ",") { await reader.next(); continue }
              const row = await value(reader) as Record<string, unknown>
              check(row && typeof row === "object" && !Array.isArray(row), "Fila inválida en el respaldo")
              const normalized = normalizeBackupRow(table, row, Number(header.schema_version ?? 0), String(header.exported_at ?? ""))
              const keys = [...new Set(Object.keys(normalized))].filter(key => key !== "search_text")
              check(keys.every(key => columns.some(column => column.name === key)), "El respaldo contiene columnas desconocidas")
              const batch = batches.get(table)
              const signature = keys.join("\u0000")
              if (!batch || batch.keys.join("\u0000") !== signature) {
                await flush(table)
                const converters = keys.map(key => storageConverter(columns.find(column => column.name === key)!.type))
                batches.set(table, { keys, converters, rows: [] })
              }
              const current = batches.get(table)!
              current.rows.push(current.keys.map((key, index) => current.converters[index]!(table === "connectors" && key === "enabled" ? false : normalized[key])))
              if (table === "versions") versionOriginals.set(String(normalized.original_path), String(normalized.content_hash))
              counts[table] = (counts[table] ?? 0) + 1
              if (current.rows.length >= 500) await flush(table)
            }
            await flush(table)
          }
          continue
        }
        if (key === "originals") {
          await reader.expect("{")
          for (;;) {
            const originalToken = await reader.peek()
            if (!originalToken) throw new Error("json_invalid")
            if (originalToken.type === "punct" && originalToken.value === "}") { await reader.next(); break }
            if (originalToken.type === "punct" && originalToken.value === ",") { await reader.next(); continue }
            const originalPath = await reader.key()
            await reader.expect(":")
            const content = await value(reader)
            check(typeof content === "string", "Original inválido en el respaldo")
            check(/^[a-f0-9]{64}\.json$/.test(originalPath), "Ruta de original inválida")
            await writeFile(join(staging, originalPath), content, { mode: 0o600 })
            originals++
          }
          continue
        }
        header[key] = await value(reader)
      }
      check(header.format === "agenthub-memory-v1", "Formato de respaldo inválido")
      const schemaVersion = Number(header.schema_version)
      check(Number.isInteger(schemaVersion) && schemaVersion >= 1 && schemaVersion <= BACKUP_SCHEMA_VERSION, "El respaldo requiere una versión de esquema compatible")
      const exportedAt = String(header.exported_at ?? "")
      check(exportedAt, "El respaldo no tiene fecha de exportación")
      for (const table of requiredTables) check(present.has(table), `Falta la tabla ${table}`)
      const actual: Record<string, number> = {}
      for (const table of present) actual[table] = Number((await sql.query<{ n: number }>(`SELECT count(*) AS n FROM ${table}`))[0]!.n)
      const keys = new Set([...Object.keys(actual), ...Object.keys(counts)])
      for (const table of keys) check((actual[table] ?? 0) === (counts[table] ?? 0), `Los conteos importados no coinciden: ${table} (${actual[table] ?? 0} != ${counts[table] ?? 0})`)
      await applyRestoredState(sql, schemaVersion, exportedAt)
      for (const [originalPath, contentHash] of versionOriginals) {
        const content = await readFile(join(staging, originalPath), "utf8").catch(() => null)
        check(content !== null, "El respaldo tiene un original faltante o inválido")
        check(hash(JSON.parse(content)) === contentHash, "El respaldo tiene un original alterado")
      }
      await mkdir(join(store.directory, "originals"), { recursive: true, mode: 0o700 })
      for (const originalPath of versionOriginals.keys()) await copyFile(join(staging, originalPath), join(store.directory, "originals", originalPath)).catch(error => {
        if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error
      })
      return { imported: true as const, schema_version: schemaVersion, exported_at: exportedAt, counts, originals, duration_ms: Date.now() - started }
    }))
  } finally {
    await rm(staging, { recursive: true, force: true }).catch(() => undefined)
  }
}

export function legacyImportDigest(path: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const hash = createHash("sha256")
    const stream = createReadStream(path)
    stream.on("data", chunk => hash.update(chunk))
    stream.on("error", reject)
    stream.on("end", () => resolve(hash.digest("hex")))
  })
}