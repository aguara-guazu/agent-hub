// Short-lived migration process. Runs on process.execPath with
// ELECTRON_RUN_AS_NODE=1; the service process never keeps this working set.
import { statSync } from 'node:fs'
import { SqliteEngine } from './database-engine.js'
import { acquireFileLocks } from './file-lock.js'
import { migrations } from './migrations.js'

interface ChildResult {
  ok: boolean
  dev?: number
  ino?: number
  versions?: number[]
  quick_check?: string
  applied?: number
  error?: string
}

function write(result: ChildResult): void {
  process.stdout.write(`${JSON.stringify(result)}\n`)
}

async function main(): Promise<void> {
  const file = process.argv[2]
  if (!file) {
    write({ ok: false, error: 'memory_migration_file_missing' })
    process.exitCode = 2
    return
  }
  let release: (() => Promise<void>) | null = null
  let engine: SqliteEngine | null = null
  try {
    // The child takes the data exclusive itself; the parent only waits.
    release = await acquireFileLocks([file], { timeoutMs: 600_000 })
    engine = new SqliteEngine(file, 'writer')
    let applied = 0
    engine.exec('BEGIN IMMEDIATE')
    try {
      engine.exec('CREATE TABLE IF NOT EXISTS schema_versions (version INTEGER PRIMARY KEY, applied_at TIMESTAMP NOT NULL DEFAULT (strftime(\'%Y-%m-%dT%H:%M:%fZ\',\'now\')))')
      const done = new Set(engine.query('SELECT version FROM schema_versions').map(row => Number(row.version)))
      for (let i = 0; i < migrations.length; i++) {
        if (done.has(i + 1)) continue
        engine.exec(migrations[i]!)
        engine.query('INSERT INTO schema_versions(version) VALUES($1)', [i + 1])
        applied++
      }
      engine.exec('COMMIT')
    } catch (error) {
      try { engine.exec('ROLLBACK') } catch { /* no transaction */ }
      throw error
    }
    const quick = engine.query('PRAGMA quick_check')[0]?.quick_check
    if (quick !== 'ok') throw new Error(`quick_check:${quick ?? 'unknown'}`)
    const versions = engine.query('SELECT version FROM schema_versions ORDER BY version').map(row => Number(row.version))
    engine.close()
    engine = null
    const info = statSync(file)
    write({ ok: true, dev: info.dev, ino: info.ino, versions, quick_check: quick, applied })
    process.exitCode = 0
  } catch (error) {
    write({ ok: false, error: error instanceof Error ? error.message : String(error) })
    process.exitCode = 1
  } finally {
    try { engine?.close() } catch { /* already closed */ }
    try { await release?.() } catch { /* the OS releases the lock on exit */ }
  }
}

void main()