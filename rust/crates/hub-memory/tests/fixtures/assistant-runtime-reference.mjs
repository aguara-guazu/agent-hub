// Runs the steps of argv[3] with the scan of the 1.0.3 assistants over the memory of argv[2]; prints what each one answers.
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
const { Resident } = await load("assistants/runtime.js")
const { MemoryError } = await load("contracts.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

const off = new Set()
let script = {}
let calls = []
const call = (name, value) => calls.push([name, value])
const model = {
  async run(role, project, config, prompt, input, schema, remoteAllowed) {
    call("model", { role, project, prompt, input, remoteAllowed })
    const answer = input.objective === undefined ? script.assessment : script.work
    if (!answer) throw new Error("sin respuesta")
    return answer
  },
  async external() { return false },
  async gap() { return script.gap ?? null },
}
const lookup = async (project) => {
  call("lookup", { project })
  return []
}
const access = async (project, watch) => {
  call("channel", { project, channel: watch.channel })
  return {
    async roots(since) {
      call("roots", { since })
      if (script.roots_fail) throw new Error(script.roots_fail)
      return script.roots ?? []
    },
    async thread(ts, refresh) {
      call("thread", { ts, refresh: !!refresh })
      const read = script.threads?.[ts]
      if (!read) throw new MemoryError(404, "El hilo ya no existe")
      if (read.fail) throw new Error(read.fail)
      return structuredClone(read)
    },
    async send() { throw new Error("sin envíos") },
  }
}
const reader = async (query, take) => {
  const { signal: _, ...asked } = query
  call("jira", { key: asked.key ?? null })
  if (script.jira?.fail) throw Object.assign(new Error(script.jira.fail), { statusCode: 502 })
  for (const page of script.jira?.pages ?? []) await take(page.issues, page.site)
}
const prs = async (repo) => {
  call("prs", { repo })
  if (script.prs_fail) throw new Error(script.prs_fail)
  return []
}
const resident = new Resident(
  db, model, lookup, access, (id) => !off.has(id), () => new Date(), prs, undefined, undefined, reader,
  async (project, issues) => call("mirror", { project, keys: issues.map((issue) => issue.key) }),
)

async function run(step) {
  if (step.clock) return void (now = Real.parse(step.clock))
  if (step.sql) return void (await db.query(step.sql))
  if (step.dump) return await db.query(step.dump)
  if (step.off) {
    off.clear()
    for (const id of step.off) off.add(id)
    return null
  }
  if (step.tick !== undefined) return void (await resident.tick(step.tick))
  if (step.scan) return void (await resident.scan(step.scan, step.force))
  if (step.changed) return void resident.trackingChanged(step.changed)
  if (step.status) return await resident.modelStatus()
  await resident.stop()
  return null
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  script = structuredClone(step.script ?? {})
  calls = []
  let answer
  try {
    answer = (await run(step)) ?? null
  } catch (error) {
    answer = { error: error.message }
  }
  process.stdout.write(`${JSON.stringify({ answer, calls })}\n`)
}
await db.close()
