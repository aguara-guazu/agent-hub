// Runs the steps of argv[3] with the media job of 1.0.3 over the memory of argv[2], with models and a decoder that answer what the files say.
import { appendFileSync, mkdirSync, readFileSync } from "node:fs"
import { registerHooks } from "node:module"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const fake = (name) => pathToFileURL(join(import.meta.dirname, "analysis", name)).href
registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "tesseract.js") return { url: fake("tesseract.mjs"), shortCircuit: true }
    if (specifier === "sharp") return { url: fake("sharp.mjs"), shortCircuit: true }
    if (specifier === "../pdf.js" && context.parentURL.endsWith("media-runtime.js")) return { url: fake("pdf.mjs"), shortCircuit: true }
    return next(specifier, context)
  },
})
const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { MediaRuntime } = await load("transcriptions/media-runtime.js")
const { spec } = await import(fake("tesseract.mjs"))
const { queueMedia, processMedia } = await load("transcriptions/media-processing.js")

const [, , root, steps] = process.argv
const memory = join(root, "memory")
mkdirSync(memory, { recursive: true })
const db = new MemoryDatabase(join(memory, "memory-v1.sqlite"))
await db.migrate()
const store = new MemoryStore(db, memory, () => {})
globalThis.calls = []
globalThis.db = db

const states = {}
const runtime = new MediaRuntime(join(root, "models"))
const vector = (first, kind) => Array.from({ length: 768 }, (_, index) => (index === 0 ? first : index === 1 ? kind : 0.5))
const spoken = { 100: [[0, 2.5, "hola"], [-1, null, "  fin "], [29, 40, "largo"], [3, 4, "   "]], 200: [[1.0006, 1.0016, "dos"]] }
for (const name of ["ocr", "decoder", "vision", "audio", "speech", "speech_small", "diarization"]) {
  states[name] = "ready"
  runtime[name].installed = () => states[name] === "ready"
  runtime[name].status = () => ({ state: states[name] })
  runtime[name].unload = async () => { globalThis.calls.push(["unload", name]) }
}
runtime.decoder.executable = async () => join(root, process.platform === "win32" ? "fake-decoder.exe" : "fake-decoder")
runtime.speech.transcribe = async (samples, _signal, language) => {
  const code = Math.round(samples[0] * 1000)
  globalThis.calls.push(["transcribe", samples.length, code, language])
  return { chunks: (spoken[code] ?? []).map(([start, end, text]) => ({ timestamp: [start, end], text })) }
}
runtime.vision.embedMedia = async (input) => {
  const size = input.kind === "video" ? input.frames.length * 1000 + input.duration : input.image.length
  globalThis.calls.push(["embed", input.kind, size])
  const wrong = input.kind === "image" ? spec(input.image).vector : undefined
  if (wrong === "short") return vector(size, 1).slice(1)
  if (wrong === "nan") return vector(Number.NaN, 1)
  return vector(size, input.kind === "video" ? 3 : 1)
}
runtime.audio.embedMedia = async (input) => {
  globalThis.calls.push(["embed", "audio", input.audio.length])
  return vector(input.audio.length, 2)
}

const refused = (error) => ({ refused: error instanceof MemoryError ? [error.statusCode, error.message] : "other" })
const run = {
  import: async (input) => { await store.ingest(input, "tester"); return null },
  sql: async (statement) => { await db.query(statement); return null },
  engine: (name, state) => { states[name] = state; return null },
  queue: (input) => queueMedia(store, input, false, runtime),
  run: async () => {
    const jobs = await db.query("SELECT id,payload FROM jobs WHERE kind='media' AND state='queued' ORDER BY (SELECT s.external_id FROM versions v JOIN sources s ON s.id=v.source_id WHERE v.id=json_extract(jobs.payload,'$.version_id'))")
    const done = []
    for (const job of jobs) {
      const told = []
      try {
        const last = await processMedia(store, runtime, job.payload, new AbortController().signal, async (value) => { told.push(value) })
        told.push(last)
      } catch (error) {
        if (process.env.EXPLAIN) console.error(error)
        told.push(refused(error))
      }
      await db.query("UPDATE jobs SET state='completed' WHERE id=$1", [job.id])
      done.push(told)
    }
    return done
  },
  calls: () => { const all = globalThis.calls; globalThis.calls = []; return all },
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
  versions: await db.query("SELECT s.external_id,v.metadata,s.current_version_id=v.id AS current FROM versions v JOIN sources s ON s.id=v.source_id ORDER BY s.external_id,v.rowid"),
  fragments: await db.query("SELECT s.external_id,f.ordinal,f.text,f.offset_ms,f.metadata FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id ORDER BY s.external_id,v.rowid,f.ordinal"),
  embeddings: await db.query("SELECT s.external_id,f.ordinal,e.model,e.dimension,hex(substr(e.embedding,1,32)) AS head FROM embeddings e JOIN fragments f ON f.id=e.fragment_id JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id ORDER BY s.external_id,v.rowid,f.ordinal"),
  jobs: await db.query("SELECT kind,payload->>'index_only' AS only,count(*) AS count FROM jobs GROUP BY 1,2 ORDER BY 1,2"),
  links: await db.query("SELECT e.title,p.title AS project,l.type FROM links l JOIN entities e ON e.id=l.from_id JOIN entities p ON p.id=l.to_id ORDER BY 1,2"),
}
const decoder = (() => { try { return readFileSync(join(root, "decoder.log"), "utf8") } catch { return "" } })()
await db.close()
process.stdout.write(JSON.stringify({ answers, tables, decoder }))
