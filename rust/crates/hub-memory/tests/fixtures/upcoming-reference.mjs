// Runs the steps of argv[3] with the route of the next meetings of 1.0.3 over the memory of argv[2]; prints every answer.
import { readFileSync } from "node:fs"
import { createRequire } from "node:module"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const Fastify = createRequire(`${process.env.REPOSITORY}/packages/memory/package.json`)("fastify")
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { Vault } = await load("config.js")
const { GoogleAuth } = await load("connectors/google-auth.js")
const { UpcomingEvents } = await load("transcriptions/upcoming-events.js")
const { registerRecordingRoutes } = await load("transcriptions/recording-routes.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
const store = new MemoryStore(db, directory, () => {})
const vault = new Vault(directory)

/** The clock of the steps, which `later` moves forward. */
const real = Date.now
let ahead = 0
Date.now = () => real() + ahead

let says = [], asked = []
const fetcher = async (url, { method, headers, body }) => {
  asked.push({ method, url: String(url), login: headers?.Authorization ?? null, body: body ? String(body) : null })
  const answer = says.shift()
  if (!answer) throw new Error("no answer")
  return new Response(JSON.stringify(answer.body ?? null), { status: answer.status })
}
const google = new GoogleAuth(vault, "http://127.0.0.1:4100/api/memory/google/callback", fetcher)
let off = []
const app = Fastify()
registerRecordingRoutes(app, async () => ({ store, directory }), new UpcomingEvents(async () => store, google, fetcher), async () => {}, (module) => !off.includes(module))

/** "@+90" is the instant ninety minutes from now. */
const fill = (value) => {
  if (typeof value === "string" && /^@[+-]\d+$/.test(value)) return new Date(Date.now() + Number(value.slice(1)) * 60000).toISOString()
  if (Array.isArray(value)) return value.map(fill)
  if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, fill(item)]))
  return value
}
const run = {
  sql: (statement) => db.query(statement.replace(/"(@[+-]\d+)"/g, (_, relative) => JSON.stringify(fill(relative)))).then(() => null),
  secret: (id, value) => { vault.save(id, value); return null },
  import: async (input) => { await store.ingest(fill(input), "tester"); return null },
  outside: (answers) => { says = fill(answers); return null },
  asked: () => { const all = asked; asked = []; return all },
  later: (milliseconds) => { ahead += milliseconds; return null },
  off: (modules) => { off = modules; return null },
  upcoming: async () => (await app.inject({ method: "GET", url: "/api/memory/recordings/upcoming" })).json(),
  settings: async (patch) => (await app.inject({ method: "PUT", url: "/api/memory/recordings/settings", payload: patch })).json(),
}

const answers = []
for (const [name, ...args] of JSON.parse(readFileSync(steps, "utf8"))) {
  try {
    answers.push((await run[name](...args)) ?? null)
  } catch (error) {
    if (process.env.EXPLAIN) console.error(name, error)
    answers.push("refused")
  }
}
await app.close()
await db.close()
process.stdout.write(JSON.stringify(answers))
