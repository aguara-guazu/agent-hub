// Runs the steps of argv[3] with the media operations and routes of 1.0.3 under the folder of argv[2]; prints every answer and the final tables.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs"
import { createRequire } from "node:module"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const require = createRequire(`${process.env.REPOSITORY}/packages/memory/package.json`)
const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { default: Fastify } = await import(pathToFileURL(require.resolve("fastify")).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError, parse } = await load("contracts.js")
const { transcriptionDefinitions, callTranscription, rebuildMediaEmbeddings } = await load("transcriptions/operations.js")
const { mediaCapabilities } = await load("transcriptions/context.js")
const { registerTranscriptions } = await load("transcriptions/routes.js")
const { scheduleTranscriptions } = await load("transcriptions/jobs.js")

const [, , root, steps] = process.argv
const memory = join(root, "memory")
mkdirSync(memory, { recursive: true })
const db = new MemoryDatabase(join(memory, "memory-v1.sqlite"))
await db.migrate()
const store = new MemoryStore(db, memory, () => {})

const states = {}
const media = { status: () => Object.fromEntries(Object.keys(states).map((name) => [name, media[name].status()])) }
for (const name of ["ocr", "decoder", "vision", "audio", "speech", "speech_small", "diarization"]) {
  states[name] = "missing"
  media[name] = {
    installed: () => states[name] === "ready",
    status: () => ({ state: states[name] }),
    install: () => { if (states[name] !== "ready") states[name] = "downloading"; return { state: states[name] } },
    cancelInstall: async () => { if (states[name] === "downloading") states[name] = "missing"; return { state: states[name] } },
  }
}
const app = Fastify()
const service = { get: async () => ({ store }), media, google: null }
let on = true
registerTranscriptions(app, service, async () => {}, { directory: memory, authorize: async () => {} }, () => on)

const ids = new Map([["$ROOT", root]])
const fill = (value) => {
  if (typeof value === "string") return ids.get(value) ?? value.replace("$ROOT", root)
  if (Array.isArray(value)) return value.map(fill)
  if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, fill(item)]))
  return value
}
const jobs = () => db.query("SELECT kind,payload,dedupe_key,state FROM jobs WHERE kind='media' ORDER BY dedupe_key,state")
const run = {
  switch: (value) => { on = value; return null },
  directory: (name, meta, files) => {
    const path = join(root, "in", name)
    mkdirSync(path, { recursive: true })
    writeFileSync(join(path, "meta.json"), meta)
    for (const [file, text] of Object.entries(files)) writeFileSync(join(path, file), text)
    return null
  },
  ready: async (id, label, speakers) => {
    await db.query("UPDATE recordings SET state='ready',entity_id=$2,speakers=$3 WHERE id=$1", [id, ids.get(`@${label}.entity`), JSON.stringify(speakers)])
    return null
  },
  engine: (name, state) => { states[name] = state; return null },
  entity: async (label, input) => { ids.set(`@${label}`, (await store.create(input, "tester")).id); return null },
  import: async (label, input) => {
    await store.ingest(input, "tester")
    const [source] = await db.query("SELECT entity_id,current_version_id FROM sources WHERE external_id=$1", [label])
    ids.set(`@${label}.entity`, source.entity_id)
    ids.set(`@${label}.version`, source.current_version_id)
    const fragments = await db.query("SELECT id FROM fragments WHERE version_id=$1 ORDER BY ordinal", [source.current_version_id])
    fragments.forEach((fragment, at) => ids.set(`@${label}.${at}`, fragment.id))
    return null
  },
  call: (operation, input) => callTranscription(store, media, operation, parse(transcriptionDefinitions[operation][1], fill(input)), "tester"),
  route: async (method, path, params, body) => {
    const url = path.replace(/:(\w+)/g, (_, key) => params[key])
    const options = body === null ? {} : { payload: JSON.stringify(fill(body)), headers: { "content-type": "application/json" } }
    const reply = await app.inject({ method, url, ...options })
    const answer = reply.json()
    return [reply.statusCode, reply.statusCode < 300 ? answer : answer.message]
  },
  schedule: () => on ? scheduleTranscriptions(store, media) : null,
  capabilities: () => mediaCapabilities(store),
  rebuild: (model) => rebuildMediaEmbeddings(store, media, model),
  jobs,
  sql: async (statement) => { await db.query(statement); return null },
  mark: async (label) => {
    const [job] = await db.query("SELECT payload FROM jobs WHERE kind='media'")
    const version = ids.get(`@${label}.version`)
    await db.query("UPDATE versions SET metadata=jsonb_merge(metadata,$2) WHERE id=$1", [version, JSON.stringify({ media_processing: { key: job.payload.key } })])
    return null
  },
}

const answers = []
for (const [name, ...args] of JSON.parse(readFileSync(steps, "utf8"))) {
  try {
    answers.push((await run[name](...args)) ?? null)
  } catch (error) {
    if (process.env.EXPLAIN) console.error(name, error)
    answers.push({ refused: error instanceof MemoryError ? [error.statusCode, error.message] : "other" })
  }
}
const tables = {
  recordings: await db.query("SELECT * FROM recordings ORDER BY id"),
  identities: await db.query("SELECT provider,account,external_id,person_id,display_name,email,verified FROM identities ORDER BY external_id"),
  people: await db.query("SELECT id,title,data FROM entities WHERE kind='person' ORDER BY title"),
  jobs: await db.query("SELECT kind,payload,dedupe_key,state FROM jobs ORDER BY dedupe_key,state"),
  settings: await db.query("SELECT key,value FROM settings WHERE key='media'"),
  fragments: await db.query("SELECT id,speaker_id,metadata FROM fragments ORDER BY version_id,ordinal"),
  fragment_projects: await db.query("SELECT fragment_id,project_id FROM fragment_projects ORDER BY fragment_id,project_id"),
  links: await db.query("SELECT from_id,to_id,type FROM links ORDER BY from_id,to_id,type"),
  audit: await db.query("SELECT entity_id,action,actor,before_value,after_value FROM changes WHERE action='fragment.assigned' OR actor='recording' ORDER BY rowid"),
}
await app.close()
await db.close()
process.stdout.write(JSON.stringify({ answers, tables, ids: Object.fromEntries(ids) }))
