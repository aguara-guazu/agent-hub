// Runs the steps of argv[3] with the attention of the 1.0.3 assistants over the memory of argv[2]; prints what each one answers.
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
const { Attention, acceptance } = await load("assistants/attention.js")
const { profile } = await load("assistants/contracts.js")
const { MemoryError } = await load("contracts.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

let script = {}
let calls = []
let external = false
let jiraOn = true
let current = true
let stop = new AbortController()
const after = async (name) => {
  for (const query of script[`after_${name}`] ?? []) await db.query(query)
}
const next = (name, fallback) => {
  if (script.stop?.includes(name)) stop.abort()
  const queue = script[name] ?? []
  const value = queue.length ? queue.shift() : fallback
  if (value && value.fail) throw new Error(value.fail)
  return value
}
const model = {
  async run(role, project, config, prompt, input, schema, remoteAllowed, signal, turn) {
    const citations = schema.shape.citations.element?.options ?? []
    calls.push(["model", { role, project, prompt, input, citations: [...citations], remoteAllowed, owner: !!turn?.owner, team: turn?.team ?? true }])
    await after("model")
    return next("model", { fail: "sin respuesta" })
  },
  async external() { return external },
}
const lookup = async (project, query, exclude) => {
  calls.push(["lookup", { project, query, exclude }])
  return next("lookup", [])
}
const access = async (project, watch) => {
  calls.push(["channel", { project, channel: watch.channel }])
  return {
    async thread(ts, refresh) {
      calls.push(["thread", { ts, refresh }])
      return next("thread", { messages: [], fingerprint: "none", handled: false })
    },
    async send(ts, text, request) {
      calls.push(["send", { ts, text }])
      await after("send")
      const answer = (script.send ?? []).shift() ?? "1.1"
      if (answer.rejected) throw new MemoryError(429, answer.rejected, false, "slack_rejected")
      if (answer.fail) throw new Error(answer.fail)
      return answer
    },
  }
}
const live = async (project, row, question) => {
  calls.push(["live", { project, kind: row.kind, key: row.source_key, question }])
  return next("live", { status: "not_applicable", detail: "", evidence: [] })
}
const contracts = async () => next("contracts", [])
const attention = new Attention(db, model, lookup, access, () => new Date(), async () => current, live, () => jiraOn, contracts)

async function run(step) {
  if (step.clock) return void (now = Real.parse(step.clock))
  if (step.sql) return void (await db.query(step.sql))
  if (step.dump) return await db.query(step.dump)
  if (step.set) {
    external = step.set.external ?? external
    jiraOn = step.set.jira ?? jiraOn
    current = step.set.current ?? current
    return null
  }
  if (step.observe) {
    const { project, config, signal, thread, instruction, defer, expected } = step.observe
    return await attention.observe(project, profile.parse(config), 1, signal, stop.signal, thread, instruction, defer, expected)
  }
  if (step.get) return await attention.get(step.get)
  if (step.dismiss) return await attention.dismiss(step.dismiss)
  if (step.restore) return await attention.restore(step.restore)
  if (step.recover) return void (await attention.recover())
  if (step.accepts !== undefined) return acceptance.test(step.accepts)
  const { id, revision, config } = step.approve
  return await attention.approve(id, revision, profile.parse(config), 1, stop.signal)
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  script = structuredClone(step.script ?? {})
  calls = []
  stop = new AbortController()
  let answer
  try {
    answer = (await run(step)) ?? null
  } catch (error) {
    answer = { error: error.message }
  }
  process.stdout.write(`${JSON.stringify({ answer, calls })}\n`)
}
await db.close()
