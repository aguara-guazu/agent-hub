// Short-lived migration process. Runs on process.execPath with
// ELECTRON_RUN_AS_NODE=1; the service process never keeps this working set.
import { compactMigration } from "./projects/change-history.js"
import { readFileSync } from "node:fs"
import { createHash } from "node:crypto"
import { changeBackfillMigration, migrations } from "./migrations.js"
import { SqliteEngine } from "./database-engine.js"
import { acquireFileLocks } from "./file-lock.js"
import { applyMigrations } from "./migration-apply.js"
import { MIGRATION_QUICK_CHECK_SETTING, readMigrationVersions, validateMigrationVersions } from "./migration-state.js"
import { statFileIdentity, type DurableFileIdentity } from "./migration-identity.js"

interface ChildResult {
  ok: boolean
  code?: string
  dev?: string
  ino?: string
  versions?: number[]
  applied?: number
  error?: string
}

function resultIdentity(file: string): DurableFileIdentity {
  const identity = statFileIdentity(file)
  if (!identity) throw new Error("database_identity_unavailable")
  return identity
}

let finished = false

function write(result: ChildResult): void {
  finished = true
  const line = `${JSON.stringify(result)}\n`
  process.stdout.write(line, () => {
    if (process.connected) {
      try { process.disconnect() } catch { /* already disconnected */ }
    }
  })
}

function errorCode(error: unknown): string {
  const code = (error as { code?: unknown })?.code
  return code === "memory_schema_newer" ? "memory_schema_newer" : "memory_migration_failed"
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function freshSchema(): string | null {
  try {
    const artifact = JSON.parse(readFileSync(new URL("./fresh-schema.json", import.meta.url), "utf8"))
    const hash = createHash("sha256").update(JSON.stringify(migrations)).digest("hex")
    return artifact.hash === hash && typeof artifact.sql === "string" ? artifact.sql : null
  } catch { return null }
}

async function main(): Promise<void> {
  const file = process.argv[2]
  const parentPid = Number(process.env.AGENTHUB_MIGRATION_PARENT_PID ?? 0)
  const timeoutMs = Math.max(1, Number(process.env.AGENTHUB_MIGRATION_TIMEOUT_MS ?? 600_000))
  const deadline = Date.now() + timeoutMs
  let disconnected = false
  let release: (() => Promise<void>) | null = null
  let engine: SqliteEngine | null = null
  let timer: NodeJS.Timeout | null = null
  let committed = false
  if (process.connected) {
    process.on("disconnect", () => {
      disconnected = true
      if (finished) return
      try { engine?.exec("ROLLBACK") } catch { /* no transaction */ }
      write({ ok: false, code: "memory_migration_failed", error: "parent_gone" })
      process.exit(1)
    })
  }
  const parentAlive = (): boolean => {
    if (disconnected || process.connected === false) return false
    if (parentPid > 0 && process.ppid !== parentPid) return false
    if (!parentPid) return true
    try { process.kill(parentPid, 0); return true } catch (error) {
      return (error as NodeJS.ErrnoException).code === "EPERM"
    }
  }
  const checkpoint = (): void => {
    if (Date.now() > deadline) throw Object.assign(new Error("timeout"), { code: "memory_migration_failed" })
    if (!parentAlive()) throw Object.assign(new Error("parent_gone"), { code: "memory_migration_failed" })
  }
  if (!file) {
    write({ ok: false, code: "memory_migration_failed", error: "memory_migration_file_missing" })
    process.exitCode = 2
    return
  }
  try {
    // Validate before opening a writer: a newer or inconsistent schema stays untouched.
    const initialVersions = readMigrationVersions(file)
    const initial = validateMigrationVersions(initialVersions)
    if (initial === "current") {
      const info = resultIdentity(file)
      write({ ok: true, dev: info.dev, ino: info.ino, versions: initialVersions, applied: 0 })
      process.exitCode = 0
      return
    }
    timer = setTimeout(() => {
      if (committed) return
      try { engine?.exec("ROLLBACK") } catch { /* no transaction */ }
      write({ ok: false, code: "memory_migration_failed", error: "timeout" })
      process.exit(2)
    }, timeoutMs)
    // The child takes the data exclusive itself; the parent only waits.
    release = await acquireFileLocks([file], { timeoutMs })
    // Recheck under the exclusive: a concurrent writer may have completed the schema.
    const versions = readMigrationVersions(file)
    const state = validateMigrationVersions(versions)
    if (state === "current") {
      const info = resultIdentity(file)
      write({ ok: true, dev: info.dev, ino: info.ino, versions, applied: 0 })
      process.exitCode = 0
      return
    }
    engine = new SqliteEngine(file, "writer")
    engine.exec("PRAGMA temp_store=FILE; PRAGMA mmap_size=0")
    let applied = 0
    engine.exec("BEGIN IMMEDIATE")
    try {
      const direct = !versions.length && !engine.query("SELECT 1 FROM sqlite_schema LIMIT 1").length ? freshSchema() : null
      engine.exec("CREATE TABLE IF NOT EXISTS schema_versions (version INTEGER PRIMARY KEY, applied_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')))")
      if (direct) {
        engine.exec(direct)
        applied = migrations.length
        engine.many("INSERT INTO schema_versions(version) VALUES($1)", migrations.map((_, i) => [i + 1]))
      } else applied = await applyMigrations({
        exec: sql => {
          checkpoint()
          if (sql === changeBackfillMigration) compactMigration(engine!, checkpoint)
          engine!.exec(sql)
        },
        query: <T,>(sql: string, params?: unknown[]) => { checkpoint(); return engine!.query(sql, params) as T[] },
      }, new Set(versions))
      if (applied > 0 && process.env.AGENTHUB_MIGRATION_QUICK_CHECK === "1") {
        checkpoint()
        engine.query("INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
          [MIGRATION_QUICK_CHECK_SETTING, JSON.stringify({ migrated_at: new Date().toISOString() })])
      }
      // Last liveness check before the irreversible publish.
      checkpoint()
      engine.exec("COMMIT")
      committed = true
    } catch (error) {
      try { engine.exec("ROLLBACK") } catch { /* no transaction */ }
      throw error
    }
    if (timer) clearTimeout(timer)
    engine.close()
    engine = null
    const info = resultIdentity(file)
    write({
      ok: true,
      dev: info.dev,
      ino: info.ino,
      versions: Array.from({ length: versions.length + applied }, (_, index) => index + 1),
      applied,
    })
    process.exitCode = 0
  } catch (error) {
    write({ ok: false, code: errorCode(error), error: errorText(error) })
    process.exitCode = 1
  } finally {
    if (timer) clearTimeout(timer)
    try { engine?.close() } catch { /* already closed */ }
    try { await release?.() } catch { /* the OS releases the lock on exit */ }
  }
}

void main()