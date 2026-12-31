// Runs the steps of argv[3] with the close comparison of 1.0.3 over the memory of argv[2].
import { readFileSync } from "node:fs"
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
const { MemoryStore } = await load("store.js")
const { ScheduleStore } = await load("schedules/schedule-store.js")
const { compareClose, compareInput } = await load("assistants/close-shadow.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
const memory = new MemoryStore(db), store = new ScheduleStore(db)
const jira = {
  ownerAccountId: async () => "me",
  assigneeOf: async () => ({ account_id: "me", verified: true }),
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  let answer = null
  if (step.clock) now = Real.parse(step.clock)
  else if (step.sql) await db.query(step.sql)
  else {
    const lines = async (key) => {
      if (!step.script[key]) throw Object.assign(new Error("Falló la operación interna"), { statusCode: 500 })
      return structuredClone(step.script[key])
    }
    const readers = { activated_projects: () => lines("activated"), push_candidates: () => lines("pushes") }
    try {
      answer = await compareClose(memory, step.compare, new Date(), () => store.statusProjects(), readers, jira, compareInput.parse(step.input))
    } catch (error) {
      answer = error.statusCode ?? String(error)
    }
  }
  process.stdout.write(`${JSON.stringify(answer)}\n`)
}
await db.close()
