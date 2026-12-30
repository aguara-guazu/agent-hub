// Runs the steps of argv[3] with the job queue of 1.0.3 over the memory of argv[2] and prints every answer.
// A process that ends in the middle of a job leaves it as a killed one would.
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { defaultAI } = await load("config.js")
const { JobRunner } = await load("jobs.js")
const { ProviderError } = await load("connectors/http.js")
const { retainCompletedJobs } = await load("projects/retention.js")
const { compactChanges } = await load("projects/change-history.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
let off = [], during = {}, texts = [], stop
const refused = ({ error: [status, message, transient, seconds] }) =>
  seconds ? new ProviderError(status, seconds) : status ? new MemoryError(status, message, transient) : new Error(message)
/** What happens while the engine works, and what it answers. */
const embed = async (batch) => {
  texts.push(batch)
  for (const query of during.sql ?? []) await db.query(query)
  if (during.off) { off = during.off; runner.refreshModules() }
  if (during.stop) stop.abort()
  if (during.error) throw refused(during)
  return { model: during.model ?? "model", vectors: batch.map((text) => [text.length, text.codePointAt(0), 1]) }
}
const settings = async () => ({ ...defaultAI, ...(await db.query("SELECT value FROM settings WHERE key='ai'"))[0]?.value })
const runner = new JobRunner(new MemoryStore(db, directory), { forJob: () => ({ embed }) }, null, null, settings, fetch, undefined, (id) => !off.includes(id))
const seconds = (at) => (at === null ? null : (at - Date.now()) / 1000)
const run = {
  sql: ([...queries]) => queries.reduce((before, query) => before.then(() => db.query(query)), Promise.resolve()).then(() => null),
  rows: ([query]) => db.query(query),
  modules: ([ids]) => { off = ids; return null },
  claim: async () => { const job = await runner.claim(); return job ? [job.id, job.kind, job.attempts, job.max_attempts, job.payload] : null },
  next: async () => [await runner.nextJobAt(), await runner.nextLeaseAt()],
  schedule: async () => ({ seconds: seconds(await runner.schedule()) }),
  // On Windows the clock of SQLite, which dates a new job, may be ahead of the one that takes it.
  once: async ([what]) => { if (process.platform === "win32") await new Promise((resolve) => setTimeout(resolve, 20)); during = what; texts = []; stop = new AbortController(); return [await runner.once(stop.signal), texts] },
  retain: async () => ({ seconds: seconds(await retainCompletedJobs(db)) }),
  compact: async () => ({ seconds: seconds(await compactChanges(db)) }),
  // Takes jobs next to another process until none is left.
  drain: async () => {
    await db.query("INSERT INTO settings(key,value) VALUES('ready','{}')")
    const taken = []
    for (;;) {
      const job = await runner.claim()
      if (!job) return taken
      taken.push(job.id)
      await db.query("UPDATE jobs SET state='completed' WHERE id=$1", [job.id])
      await new Promise((resolve) => setTimeout(resolve, 2))
    }
  },
}
const answers = []
console.error = () => {}
for (const [name, ...args] of JSON.parse(readFileSync(steps, "utf8"))) answers.push(await run[name](args))
await db.close()
process.stdout.write(JSON.stringify(answers), () => process.exit(0))
