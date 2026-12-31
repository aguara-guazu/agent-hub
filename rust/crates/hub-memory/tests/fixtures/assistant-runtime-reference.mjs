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
const { overviewChat } = await load("assistants/overview.js")
const { MemoryError } = await load("contracts.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

const off = new Set()
let script = {}
let calls = []
const call = (name, value) => calls.push([name, value])
let notion = []
let holding
const notionRead = async (tool) => {
  call("notion", { tool })
  const next = notion.shift()
  if (!next) throw new Error("sin respuesta")
  return next
}
const model = {
  async run(role, project, config, prompt, input, schema, remoteAllowed, ...rest) {
    const asked = { role, project, prompt, input, remoteAllowed }
    const talking = /^(Respondé directamente|Respondé en el idioma|Contestá al dueño)/.test(prompt)
    if (talking) {
      asked.conversation = rest[1]?.conversation ?? null
      asked.team = rest[1]?.team ?? true
      asked.owner = rest[1]?.owner ?? false
    }
    call("model", asked)
    const name = talking ? "chat" : input.objective === undefined ? "assessment" : "work"
    if (script.hold === name) {
      holding()
      await new Promise((resume) => rest[0].addEventListener("abort", resume, { once: true }))
    }
    const answer = talking ? script.chat : input.objective === undefined ? script.assessment : script.work
    if (!answer) throw new Error("sin respuesta")
    return answer
  },
  async external() { return !!script.external },
  async gap() { return script.gap ?? null },
}
const lookup = async (project, query, exclude = {}) => {
  const { jira, ...rest } = exclude
  call("lookup", { project, query, ...rest, ...(jira ? { jira } : {}) })
  return structuredClone(script.memory ?? [])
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
    async send() {
      call("send", {})
      if (!script.receipt) throw new Error("sin envíos")
      return script.receipt
    },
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
  notionRead,
)

async function found(table, column, value) {
  if (!value) return null
  const [row] = await db.query(`SELECT * FROM ${table} WHERE ${column}=$1`, [value])
  return row ?? null
}

const revision = (asked, row) => (asked.revision === "current" ? row?.revision : asked.revision)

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
  if (step.now) return void (await resident.scanNow())
  if (step.pair) return void (await Promise.all([resident.scan(step.pair, false), resident.scan(step.pair, true)]))
  if (step.joined) {
    const waiting = new Promise((resume) => (holding = resume))
    const running = step.force.map((force) => resident.scan(step.joined, force).then(() => null, (error) => error.message))
    if (step.script?.hold) {
      await waiting
      await resident.stop()
    }
    return await Promise.all(running)
  }
  if (step.changed) return void resident.trackingChanged(step.changed)
  if (step.chat) {
    const asked = step.chat
    const row = await found("assistant_cases", "source_key", asked.source)
    return await resident.chat(asked.project, row?.id ?? null, asked.text, asked.mode ?? "chat", revision(asked, row), asked.request)
  }
  if (step.cut) {
    const waiting = new Promise((resume) => (holding = resume))
    const row = await found("assistant_cases", "source_key", step.cut.source)
    const { project, text, overview } = step.cut
    const running = overview
      ? overviewChat(resident, { text, caseId: row?.id ?? null, workId: null, mode: "chat", revision: undefined })
      : resident.chat(project, row?.id ?? null, text, "chat", undefined, undefined)
    const turn = running.then(
      (value) => ({ value }),
      (error) => ({ error }),
    )
    const asked = await Promise.race([waiting.then(() => true), turn.then(() => false)])
    if (!asked) throw new Error("the model is never asked")
    await resident.stop()
    const { value, error } = await turn
    if (error) throw error
    return value
  }
  if (step.overview) {
    const asked = step.overview
    const row = await found("assistant_cases", "source_key", asked.source)
    const work = await found("assistant_work", "request_key", asked.work)
    const input = asked.text === undefined ? undefined : {
      text: asked.text, caseId: row?.id ?? null, workId: work?.id ?? null,
      mode: asked.mode ?? "chat", revision: revision(asked, row),
    }
    return await overviewChat(resident, input)
  }
  if (step.shadow) return await resident.shadow(step.shadow.project, step.shadow.profile)
  if (step.interrupt !== undefined) {
    const waiting = new Promise((resume) => (holding = resume))
    const cycle = resident.tick(step.interrupt)
    const asked = await Promise.race([waiting.then(() => true), cycle.then(() => false)])
    if (!asked) throw new Error("the model is never asked")
    await resident.stop()
    await cycle
    return null
  }
  if (step.activities) return await resident.contracts.activities(step.activities)
  if (step.status) return await resident.modelStatus()
  await resident.stop()
  return null
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  script = structuredClone(step.script ?? {})
  calls = []
  notion = [...(script.notion ?? [])]
  let answer
  try {
    answer = (await run(step)) ?? null
  } catch (error) {
    answer = { error: error.message }
  }
  process.stdout.write(`${JSON.stringify({ answer, calls })}\n`)
}
await db.close()
