// Short-lived read-only integrity check. Keeping it out of the service process
// prevents the check's page cache and worker heap from staying resident.
import { SqliteEngine } from "./database-engine.js"

interface QuickCheckResult {
  ok: boolean
  result?: string[]
  error?: string
}

function main(): void {
  const file = process.argv[2]
  if (!file) {
    process.stdout.write(`${JSON.stringify({ ok: false, error: "quick_check_file_missing" })}\n`)
    process.exitCode = 2
    return
  }
  let engine: SqliteEngine | null = null
  try {
    engine = new SqliteEngine(file, "maintenance", 30_000)
    const rows = engine.query("PRAGMA quick_check")
    try { engine.exec("PRAGMA shrink_memory") } catch { /* best effort */ }
    engine.close()
    engine = null
    const result: QuickCheckResult = {
      ok: true,
      result: rows.map(row => String(row.quick_check ?? Object.values(row)[0] ?? "")),
    }
    process.stdout.write(`${JSON.stringify(result)}\n`)
    process.exitCode = 0
  } catch (error) {
    const result: QuickCheckResult = { ok: false, error: error instanceof Error ? error.message : String(error) }
    process.stdout.write(`${JSON.stringify(result)}\n`)
    process.exitCode = 1
  } finally {
    try { engine?.close() } catch { /* already closed */ }
  }
}

main()
