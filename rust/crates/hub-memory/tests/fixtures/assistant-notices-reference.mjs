// Runs the steps of argv[3] with the notices of the 1.0.3 assistants over the memory of argv[2]; prints what each one answers.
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
const { NotificationQueue, briefEmailReminders } = await load("assistants/notifications.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

const off = new Set()
let calendar = { slots: [], calendars: [] }
const queue = new NotificationQueue(db, () => new Date(), (id) => !off.has(id), async () => {
  if (calendar === "fail") throw new Error("sin calendario")
  return calendar
})
let last

async function run(step) {
  if (step.clock) return void (now = Real.parse(step.clock))
  if (step.sql) return void (await db.query(step.sql))
  if (step.dump) return await db.query(step.dump)
  if (step.off) {
    off.clear()
    for (const id of step.off) off.add(id)
    return null
  }
  if (step.calendar) return void (calendar = step.calendar)
  if (step.next !== undefined) {
    const notices = await queue.next(step.next ?? undefined)
    last = notices[0] ?? last
    return notices
  }
  if (step.seen) return void (await queue.seen(last.id, last.revision, step.seen === "delivery" ? last.delivery_id : undefined))
  if (step.detail) return await queue.detail(step.detail === "last" ? last.delivery_id : step.detail)
  return await briefEmailReminders(db, new Date(), !off.has("connections"), !off.has("mcp"))
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  let answer
  try {
    answer = (await run(step)) ?? null
  } catch (error) {
    answer = { error: error.message }
  }
  process.stdout.write(`${JSON.stringify(answer)}\n`)
}
await db.close()
