// Runs the steps of argv[3] against the assistant routes of 1.0.3 over the memory of argv[2].
import { readFileSync } from "node:fs"
import { createRequire } from "node:module"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

let now = 0
const Real = Date
globalThis.Date = class extends Real {
  constructor(...given) {
    if (given.length) super(...given)
    else super(now)
  }
  static now() { return now }
}

const packageFile = `${process.env.REPOSITORY}/packages/memory/package.json`
const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { default: Fastify } = await import(pathToFileURL(createRequire(packageFile).resolve("fastify")).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { ScheduleStore } = await load("schedules/schedule-store.js")
const { registerAssistants } = await load("assistants/routes.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

const off = new Set()
let calls = []
const closeResidentTeams = async (project) => void calls.push(project ?? null)
const store = new MemoryStore(db), schedules = new ScheduleStore(db)
const service = {
  admission: { isClosed: () => false, track: (_, run) => run() },
  get: async () => ({
    db, ai: {}, store,
    operations: { teams: { closeResidentTeams } },
    schedules: { store: schedules, attention: () => ({ activated_projects: async () => [], push_candidates: async () => [] }) },
  }),
  vault: { read: () => null },
  google: {},
  closeResidentTeams,
}

const app = Fastify()
app.setErrorHandler((error, _request, reply) => reply.code(error.statusCode ?? 500).send({ detail: error.message }))
const assistants = registerAssistants(app, service, async () => {}, (id) => !off.has(id), () => undefined)
await app.ready()

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  let answer = null
  calls = []
  if (step.clock) now = Real.parse(step.clock)
  else if (step.sql) await db.query(step.sql)
  else if (step.off) {
    off.clear()
    for (const id of step.off) off.add(id)
    if (step.changed) await assistants.update(step.changed)
  } else if (step.tracking) await assistants.trackingChanged(step.tracking)
  else {
    const response = await app.inject({ method: step.method, url: step.url, ...(step.body === undefined ? {} : { payload: step.body }) })
    answer = [response.statusCode, response.json()]
  }
  process.stdout.write(`${JSON.stringify([answer, calls])}\n`)
}
await assistants.close()
await db.close()
