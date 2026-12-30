// Runs the steps of argv[3] with the schedules of 1.0.3 over the memory of argv[2]; prints every answer and the final tables.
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

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { ScheduleStore } = await load("schedules/schedule-store.js")
const { ScheduleAdmin } = await load("schedules/schedule-admin.js")
const { callScheduleTool } = await load("schedules/schedule-tools.js")
const { registerScheduleRoutes } = await load("schedules/schedule-routes.js")
const fastify = createRequire(`${process.env.REPOSITORY}/packages/memory/package.json`)("fastify")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
let automations = true, availability = null
const unavailable = { available: false, reason: "not_connected" }
const store = new ScheduleStore(db)
const zone = () => process.env.TZ
const admin = new ScheduleAdmin({
  store, db, zone,
  automationsEnabled: () => automations,
  deliveryAvailability: async () => availability ?? { gmail_self: unavailable, slack_self: unavailable },
})
const app = fastify()
registerScheduleRoutes(app, { get: async () => ({ schedules: { admin, store, runtime: { kick() {} } } }) }, async () => ({ id: "owner-user" }))
const failure = (error) => ({ status: error.statusCode ?? 500, detail: error.message, ...(error.code ? { code: error.code } : {}) })
app.setErrorHandler((error, _request, reply) => reply.code(error.statusCode ?? 500).send(failure(error)))
await app.ready()

const answers = []
const fill = (value) => {
  if (typeof value === "string" && value.startsWith("@")) return value.slice(1).split(".").reduce((found, key) => found?.[key], answers)
  if (typeof value === "string") return value.replace(/\{(@[^}]+)\}/g, (_, reference) => fill(reference))
  if (Array.isArray(value)) return value.map(fill)
  if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, fill(item)]))
  return value
}
for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  let answer = null
  if (step.clock) now = Real.parse(step.clock)
  else if (step.sql) await db.query(step.sql)
  else if ("automations" in step) automations = step.automations
  else if ("availability" in step) availability = step.availability
  else if (step.tool) {
    try { answer = { ok: await callScheduleTool(admin, step.tool, fill(step.args), step.agent) } }
    catch (error) { answer = { error: failure(error) } }
  } else {
    const [method, url] = fill(step.http).split(" ")
    const sent = step.body === undefined ? {} : { payload: JSON.stringify(fill(step.body)), headers: { "content-type": "application/json" } }
    const response = await app.inject({ method, url, ...sent })
    answer = response.statusCode < 300 ? { status: response.statusCode, ok: response.json() } : { error: response.json() }
  }
  answers.push(answer?.ok ?? answer)
  answers.at(-1) === undefined && answers.splice(-1, 1, null)
  process.stdout.write(`${JSON.stringify(answer)}\n`)
}
for (const table of ["schedules", "schedule_runs", "schedule_events", "schedule_constraints", "schedule_artifacts", "schedule_deliveries"])
  process.stdout.write(`${JSON.stringify(await db.query(`SELECT * FROM ${table} ORDER BY rowid`))}\n`)
await app.close()
await db.close()
