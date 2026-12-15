// Short-lived read-only integrity check. Keeping it out of the service process
// prevents the check's page cache and worker heap from staying resident.
import { constants, setPriority } from "node:os"
import { isMainThread, parentPort, Worker, workerData } from "node:worker_threads"
import { lstatFileIdentity, sameDurableIdentity } from "./migration-identity.js"
import { SqliteEngine } from "./database-engine.js"

interface QuickCheckResult {
  ok: boolean
  result?: string[]
  error?: string
}

function verify(): QuickCheckResult {
  const { file, dev, ino } = workerData as { file: string; dev: string; ino: string }
  const validate = () => {
    if (!sameDurableIdentity(lstatFileIdentity(file), { dev, ino })) throw new Error("quick_check_identity_changed")
  }
  validate()
  const db = new SqliteEngine(file, "maintenance", 30_000)
  try {
    validate()
    const rows = db.query("PRAGMA quick_check")
    validate()
    return { ok: true, result: rows.map(row => String(row.quick_check ?? Object.values(row)[0] ?? "")) }
  } finally { db.close() }
}

function supervise(): void {
  const [file, dev, ino, parent] = process.argv.slice(2)
  const parentPid = Number(parent)
  if (!process.connected || process.ppid !== parentPid || !file || !dev || !ino) process.exit(2)
  setPriority(0, constants.priority.PRIORITY_LOW)
  // process.exit waits for synchronous native SQLite work in the worker to return.
  // Only this read-only process can terminate itself on loss of its IPC owner.
  const abandon = () => process.kill(process.pid, "SIGKILL")
  process.once("disconnect", abandon)
  const watch = setInterval(() => {
    if (!process.connected || process.ppid !== parentPid) abandon()
  }, 1000)
  const worker = new Worker(new URL(import.meta.url), { workerData: { file, dev, ino } })
  let response: QuickCheckResult | undefined
  worker.once("message", message => { response = message })
  worker.once("error", error => { response = { ok: false, error: error instanceof Error ? error.message : "quick_check_worker_failed" } })
  worker.once("exit", code => {
    clearInterval(watch)
    const result = response ?? { ok: false, error: "quick_check_interrupted" }
    process.stdout.write(JSON.stringify(result) + "\n", () => process.exit(code || !result.ok ? 1 : 0))
  })
}

if (isMainThread) supervise()
else parentPort!.postMessage(verify())
