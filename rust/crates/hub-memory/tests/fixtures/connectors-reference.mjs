// Runs the steps of argv[3] with the connectors of 1.0.3 over the memory of argv[2]; prints every answer, the final tables and the vault.
import { readFileSync, readdirSync } from "node:fs"
import { createRequire } from "node:module"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const Fastify = createRequire(`${process.env.REPOSITORY}/packages/memory/package.json`)("fastify")
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { MemoryOperations } = await load("operations.js")
const { Vault } = await load("config.js")
const { GoogleAuth, googleBearer } = await load("connectors/google-auth.js")
const { ProviderHttp, pages } = await load("connectors/http.js")
const { calendarAvailability } = await load("connectors/calendar-window.js")
const { registerConnections } = await load("connectors/routes.js")
const { runConnectorJob, scheduleImports } = await load("connectors/jobs.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
let told = [false, false]
const store = new MemoryStore(db, directory, () => { told = [true, true] })
const vault = new Vault(directory)
/** The providers answer what the last step `outside` says; `asked` is what they were asked. */
let says = {}, asked = []
const fetcher = async (url, { method, headers, body }) => {
  const form = body instanceof URLSearchParams
  // 1.0.3 names the channel of a permalink `conversation_id`; the port sends the name Slack reads.
  asked.push({ method, url: String(url).replace("chat.getPermalink?conversation_id=", "chat.getPermalink?channel="), login: headers?.Authorization ?? null, body: form ? [...body.entries()] : body ? JSON.parse(body) : null })
  const answer = says.web?.shift()
  if (!answer) throw new Error("no answer")
  return new Response(JSON.stringify(answer.body ?? null), { status: answer.status, headers: answer.headers })
}
const google = new GoogleAuth(vault, "http://127.0.0.1:4100/api/memory/google/callback", fetcher)
const operations = new MemoryOperations(store, {}, google, vault, fetcher)
operations.jobsChanged = () => { told[1] = true }
let enabled = true
const app = Fastify()
app.setErrorHandler((error, _request, reply) => reply.code(error instanceof MemoryError ? error.statusCode : error.statusCode ?? 500).send({ detail: error instanceof MemoryError ? error.message : "error interno" }))
registerConnections(app, { get: async () => ({ db, store }), vault, google }, async () => {}, () => enabled)

const refused = (error) => ({ refused: error instanceof MemoryError ? [error.statusCode, error.message] : [500, "error interno"] })
const calendars = calendarAvailability(db, google, fetcher)
const answers = [], notices = []
/** "@3.id" is that field of the answer of step 3, "@state:3" the state of its authorization URL, "@fixture:a" a file next to this one. */
const fill = (value) => {
  if (typeof value === "string" && value.startsWith("@now+")) return Date.now() + Number(value.slice(5))
  if (typeof value === "string" && value.startsWith("@fixture:")) return join(import.meta.dirname, value.slice(9))
  if (typeof value === "string" && value.startsWith("@state:")) return new URL(answers[value.slice(7)].authorization_url ?? answers[value.slice(7)].body.authorization_url).searchParams.get("state")
  if (typeof value === "string" && value.startsWith("@")) return value.slice(1).split(".").reduce((found, key) => found?.[key], answers)
  if (typeof value === "string") return value.replace(/\{(@[^}]+)\}/g, (_, reference) => fill(reference))
  if (Array.isArray(value)) return value.map(fill)
  if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, fill(item)]))
  return value
}
const run = {
  call: ([operation, raw]) => operations.call(operation, raw, "tester"),
  route: async ([method, url, body]) => {
    const reply = await app.inject({ method, url, ...(body === undefined ? {} : { payload: JSON.stringify(body), headers: { "content-type": "application/json" } }) })
    if (String(reply.headers["content-type"]).startsWith("text/html")) return { status: reply.statusCode, type: reply.headers["content-type"], cache: reply.headers["cache-control"], html: reply.body }
    if (reply.statusCode >= 400) return { refused: [reply.statusCode, reply.json().detail] }
    return { status: reply.statusCode, body: reply.json() }
  },
  token: ([connector, rejected]) => google.token(connector, rejected ?? undefined),
  tokens: ([connector, times]) => Promise.all(Array.from({ length: times }, () => google.token(connector).catch(refused))),
  pages: async ([url, connector, field]) => {
    const rows = []
    try { for await (const row of pages(new ProviderHttp(fetcher), url, googleBearer(google, connector), field)) rows.push(row) } catch (error) { return { rows, ...refused(error) } }
    return { rows }
  },
  // The worker notes the failure of a sync on its connector.
  job: async ([connector, extra]) => {
    const { kind = "sync", ...rest } = extra ?? {}
    const job = { kind, payload: { connector_id: connector, ...rest } }, progress = []
    try {
      await runConnectorJob({ store, vault, google, fetcher }, job, new AbortController().signal, async (value) => { progress.push(value) })
      return { progress }
    } catch (error) {
      if (error instanceof MemoryError && kind === "sync") await db.query("UPDATE connectors SET last_error=$2 WHERE id=$1", [connector, job.payload.since ? `Período histórico: ${error.message}` : error.message])
      return { ...refused(error), progress }
    }
  },
  window: ([now]) => calendars(new Date(now)),
  schedule: async () => {
    const next = await scheduleImports(store, google)
    return next === null ? null : Math.floor((Math.max(next - Date.now(), 0) + 30000) / 60000)
  },
  enabled: ([next]) => { enabled = next; return null },
  sql: ([query]) => db.query(query).then(() => null),
  outside: ([next]) => { says = structuredClone(next); return null },
  asked: () => { const all = asked; asked = []; return all },
  secret: ([id, value]) => { vault.save(id, value); return null },
}
for (const [name, ...args] of JSON.parse(readFileSync(steps, "utf8"))) {
  await new Promise((resolve) => setTimeout(resolve, 2))
  told = [false, false]
  try { answers.push((await run[name](fill(args))) ?? null) } catch (error) { answers.push(refused(error)) }
  notices.push(told)
}
const tables = {}
tables.links = await db.query("SELECT f.title AS source,t.title AS target,l.type,l.data FROM links l JOIN entities f ON f.id=l.from_id JOIN entities t ON t.id=l.to_id ORDER BY 1,2,3")
for (const table of ["identities", "connectors", "jobs", "settings", "entities", "sources", "fragments", "tasks"]) tables[table] = await db.query(`SELECT * FROM ${table} WHERE ${table === "settings" ? "key='jira'" : "1"} ORDER BY rowid`)
const secrets = readdirSync(join(directory, "secrets")).filter((name) => name.endsWith(".json")).map((name) => readFileSync(join(directory, "secrets", name), "utf8")).sort()
// Hashes cover ids of each run: what is stored of each mail is compared instead.
const mail = await db.query("SELECT v.original_path FROM versions v JOIN sources s ON s.id=v.source_id WHERE s.external_id LIKE 'gmail:%' ORDER BY v.rowid")
const originals = mail.map((row) => JSON.parse(readFileSync(join(directory, "originals", row.original_path), "utf8")))
await app.close()
await db.close()
process.stdout.write(JSON.stringify({ answers, notices, tables, secrets, originals }))
