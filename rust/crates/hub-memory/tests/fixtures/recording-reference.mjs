// Runs the steps of argv[3] with the recording job of 1.0.3 over the memory of argv[2], with models that answer what the files say.
import { mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs"
import { registerHooks } from "node:module"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const fake = (name) => pathToFileURL(join(import.meta.dirname, "analysis", name)).href
registerHooks({
  resolve(specifier, context, next) {
    if (context.parentURL?.endsWith("recording-processing.js")) {
      if (specifier === "../speech-detection.js") return { url: fake("speech-detection.mjs"), shortCircuit: true }
      if (specifier === "../diarization.js") return { url: fake("diarization.mjs"), shortCircuit: true }
    }
    return next(specifier, context)
  },
})
const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { processRecording } = await load("transcriptions/recording-processing.js")

const [, , root, steps] = process.argv
const memory = join(root, "memory")
mkdirSync(memory, { recursive: true })
const db = new MemoryDatabase(join(memory, "memory-v1.sqlite"))
await db.migrate()
const store = new MemoryStore(db, memory, () => {})
globalThis.calls = []

const states = {}, installs = {}
let spoken = {}, answers_of_model = []
const media = {}
for (const name of ["decoder", "speech", "speech_small", "diarization"]) {
  states[name] = "ready"
  media[name] = {
    installed: () => states[name] === "ready",
    status: () => ({ state: states[name] }),
    install: () => {
      globalThis.calls.push(["install", name])
      const after = installs[name] ?? states[name]
      if (!after.startsWith("soon:")) { states[name] = after; return }
      states[name] = "installing"
      setTimeout(() => { states[name] = after.slice(5) }, 500)
    },
    unload: async () => { globalThis.calls.push(["unload", name]) },
    executable: async () => join(root, process.platform === "win32" ? "fake-decoder.exe" : "fake-decoder"),
    transcribe: async (samples, _signal, language) => {
      let peak = 0
      for (const sample of samples) peak = Math.max(peak, Math.abs(sample))
      const code = Math.round(peak * 1000)
      globalThis.calls.push(["transcribe", name, samples.length, code, language])
      return { chunks: (spoken[code] ?? []).map(([start, end, text]) => ({ timestamp: [start, end], text })) }
    },
  }
}
let config = null
const ai = {
  extract: async (instructions, content, _schema, parse) => {
    globalThis.calls.push(["extract", instructions, content])
    const answer = answers_of_model.shift()
    if (answer === undefined || answer === "fail") throw new Error("no model")
    return { value: parse(answer) }
  },
}

const directory = (id) => join(root, "recordings", id)
const magic = Buffer.from([0x1a, 0x45, 0xdf, 0xa3])
const refused = (error) => ({ refused: error instanceof MemoryError ? [error.statusCode, error.message] : "other" })
const run = {
  import: async (input) => { await store.ingest(input, "tester"); return null },
  sql: async (statement) => { await db.query(statement.replaceAll("$DIR", directory(""))); return null },
  file: (id, name, spec) => {
    mkdirSync(directory(id), { recursive: true })
    writeFileSync(join(directory(id), name), typeof spec === "string" ? spec : name.endsWith(".webm") ? Buffer.concat([magic, Buffer.from(JSON.stringify(spec))]) : JSON.stringify(spec))
    return null
  },
  engine: (name, state, after) => { states[name] = state; installs[name] = after ?? state; return null },
  spoken: (map) => { spoken = map; return null },
  settings: (value) => { config = value; return db.query("INSERT INTO settings(key,value) VALUES('ai',$1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [JSON.stringify(value)]).then(() => null) },
  model: (list) => { answers_of_model = list; return null },
  run: async (id) => {
    const told = []
    try {
      told.push(await processRecording(store, media, { recording_id: id }, new AbortController().signal, async (value) => { told.push(structuredClone(value)) }, config ? { ai, config } : undefined))
    } catch (error) {
      if (process.env.EXPLAIN) console.error(error)
      told.push(refused(error))
    }
    return told
  },
  tamper: (id, track, patch) => {
    const path = join(directory(id), `${track}.f32.transcript.json`)
    writeFileSync(path, JSON.stringify({ ...JSON.parse(readFileSync(path, "utf8")), ...patch }))
    return null
  },
  pad: (id, track, size) => {
    const path = join(directory(id), `${track}.f32.transcript.json`)
    const stored = readFileSync(path)
    writeFileSync(path, Buffer.concat([stored, Buffer.alloc(size - stored.length, " ")]))
    return null
  },
  calls: () => { const all = globalThis.calls; globalThis.calls = []; return all },
  left: (id) => readdirSync(directory(id)).sort().map((name) => [name, name.endsWith(".json") ? readFileSync(join(directory(id), name), "utf8") : null]),
}

const answers = []
for (const [name, ...args] of JSON.parse(readFileSync(steps, "utf8"))) {
  try {
    answers.push((await run[name](...args)) ?? null)
  } catch (error) {
    if (process.env.EXPLAIN) console.error(name, error)
    answers.push(refused(error))
  }
}
const tables = {
  recordings: await db.query("SELECT id,state,error,entity_id IS NOT NULL AS linked,speakers,audio_expires_at IS NOT NULL AS expires FROM recordings ORDER BY id"),
  versions: await db.query("SELECT s.external_id,e.title,v.metadata FROM versions v JOIN sources s ON s.id=v.source_id JOIN entities e ON e.id=s.entity_id ORDER BY s.external_id,v.rowid"),
  fragments: await db.query("SELECT s.external_id,f.ordinal,f.text,f.offset_ms,f.start_time,f.end_time,f.metadata,p.title AS speaker FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id LEFT JOIN entities p ON p.id=f.speaker_id ORDER BY s.external_id,v.rowid,f.ordinal"),
  links: await db.query("SELECT a.title,b.title AS other,l.type FROM links l JOIN entities a ON a.id=l.from_id JOIN entities b ON b.id=l.to_id ORDER BY 1,2,3"),
  identities: await db.query("SELECT i.external_id,p.title,p.data->>'email' AS email FROM identities i JOIN entities p ON p.id=i.person_id ORDER BY 1"),
  jobs: await db.query("SELECT kind,count(*) AS count FROM jobs GROUP BY kind ORDER BY kind"),
}
const originals = []
for (const row of await db.query("SELECT v.id FROM versions v JOIN sources s ON s.id=v.source_id ORDER BY s.external_id,v.rowid")) originals.push((await store.original(row.id)).original ?? null)
await db.close()
process.stdout.write(JSON.stringify({ answers, tables, originals }))
