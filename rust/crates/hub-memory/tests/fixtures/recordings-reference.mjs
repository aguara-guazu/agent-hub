// Runs the steps of argv[3] with the recordings of 1.0.3 under the folder of argv[2]; prints every answer, the final tables and files.
import { chmodSync, lstatSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError, parse } = await load("contracts.js")
const recordings = await load("transcriptions/recordings.js")

const [, , root, steps] = process.argv
const memory = join(root, "memory")
mkdirSync(memory, { recursive: true })
const db = new MemoryDatabase(join(memory, "memory-v1.sqlite"))
await db.migrate()
const store = new MemoryStore(db, memory, () => {})
const fill = (value) => JSON.parse(JSON.stringify(value).replaceAll("$ROOT", JSON.stringify(root).slice(1, -1)))

const run = {
  directory: (name, meta, files) => {
    const path = join(root, "in", name)
    mkdirSync(path, { recursive: true })
    writeFileSync(join(path, "meta.json"), meta)
    for (const [file, text] of Object.entries(files)) writeFileSync(join(path, file), text)
    return null
  },
  extra: (name, file) => { writeFileSync(join(root, "in", name, file), "x"); return null },
  register: (request) => recordings.registerRecording(store, memory, request ?? undefined),
  list: () => recordings.listRecordings(store),
  delete: (id) => recordings.deleteRecordingAudio(store, id),
  sweep: () => recordings.sweepRecordings(store),
  settings: () => recordings.recordingSettings(store),
  save: async (patch) => {
    const value = parse(recordings.recordingSettingsPatch, patch)
    const [row] = await db.query("INSERT INTO settings(key,value) VALUES('recording',$1) ON CONFLICT(key) DO UPDATE SET value=json_patch(settings.value,excluded.value) RETURNING value", [JSON.stringify(value)])
    return parse(recordings.recordingSettingsInput, row.value)
  },
  jobs: async (state) => { await db.query("UPDATE jobs SET state=$1", [state]); return null },
  patch: async (id, assignments) => { await db.query(`UPDATE recordings SET ${assignments} WHERE id=$1`, [id]); return null },
  lock: (id) => { chmodSync(join(memory, "recordings", id), 0o500); return null },
  unlock: (id) => { chmodSync(join(memory, "recordings", id), 0o700); return null },
}

const answers = []
for (const [name, ...args] of JSON.parse(readFileSync(steps, "utf8"))) {
  try {
    answers.push((await run[name](...fill(args))) ?? null)
  } catch (error) {
    if (process.env.EXPLAIN) console.error(name, error)
    answers.push({ refused: error instanceof MemoryError ? [error.statusCode, error.message] : "other" })
  }
}
const tables = {
  recordings: await db.query("SELECT * FROM recordings ORDER BY id"),
  jobs: await db.query("SELECT kind,payload,dedupe_key,state FROM jobs ORDER BY dedupe_key,state"),
  settings: await db.query("SELECT key,value FROM settings WHERE key='recording'"),
}
const files = []
const walk = (path, shown) => {
  for (const name of readdirSync(path).sort()) {
    if (/\.sqlite|^logs$|lock/.test(name)) continue
    const inner = join(path, name), stat = lstatSync(inner), label = `${shown}/${name}`
    files.push([label, (stat.mode & 0o777).toString(8), stat.isDirectory() ? null : readFileSync(inner, "utf8")])
    if (stat.isDirectory()) walk(inner, label)
  }
}
walk(join(memory, "recordings"), "recordings")
walk(join(root, "in"), "in")
await db.close()
process.stdout.write(JSON.stringify({ answers, tables, files }))
