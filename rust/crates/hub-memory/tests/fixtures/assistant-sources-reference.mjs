// Runs the steps of argv[3] with the sources of the 1.0.3 assistants over the memory of argv[2]; prints what each one answers.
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
const { inspectThread, channelAccess, connectedSlackIdentity, readSlackName } = await load("assistants/slack.js")
const { notificationAgenda, proximity } = await load("assistants/agenda.js")
const { AssistantJira } = await load("assistants/jira.js")
const { projectSignals, pullRequests } = await load("assistants/signals.js")
const { profile } = await load("assistants/contracts.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

const tokens = {}
const vault = { read: (id) => (tokens[id] ? { token: tokens[id] } : undefined) }
let answers = []
let requests = []
async function fetcher(url, init) {
  requests.push({ method: init.method ?? "GET", url: String(url), authorization: init.headers.Authorization, body: init.body ?? null })
  const next = answers.shift()
  if (!next || next === "network") throw new Error("fetch failed")
  return new Response(JSON.stringify(next.body ?? {}), { status: next.status ?? 200, headers: next.headers ?? {} })
}
const identity = connectedSlackIdentity(vault, fetcher)
let open = true
let access

const sorted = (value) =>
  Array.isArray(value) ? value.map(sorted)
  : value && typeof value === "object" ? Object.fromEntries(Object.keys(value).sort().filter((key) => value[key] !== undefined).map((key) => [key, sorted(value[key])]))
  : value

let off = []
let script
const reader = async (query, take) => {
  const { signal: _, ...asked } = query
  requests.push(sorted(asked))
  if (script.sql) await db.query(script.sql)
  if (script.fail) throw Object.assign(new Error(script.fail), { statusCode: 502 })
  for (const page of script.pages ?? []) await take(page.issues, page.site)
}
const jira = () => new AssistantJira(db, (module) => !off.includes(module), script === null ? undefined : reader)

async function run(step) {
  if (step.clock) return void (now = Real.parse(step.clock))
  if (step.sql) return void (await db.query(step.sql))
  if (step.token) return void (tokens[step.token.id] = step.token.value)
  if (step.enabled !== undefined) return void (open = step.enabled)
  if (step.inspect) {
    const { watch, root, messages, assistant } = step.inspect
    return inspectThread(watch, root, messages, assistant ?? undefined)
  }
  if (step.open) {
    access = undefined
    access = await channelAccess(db, vault, step.open.project, step.open.watch, () => open, new AbortController().signal, fetcher)
    return null
  }
  if (step.roots !== undefined) return await access.roots(step.roots)
  if (step.thread) return await access.thread(step.thread.ts, step.thread.refresh)
  if (step.send) return await access.send(step.send.ts, step.send.text, step.send.request)
  if (step.name) return await readSlackName(vault, step.name.id, step.name.channel, fetcher)
  if (step.identity) return await identity(step.identity)
  if (step.off) return void (off = step.off)
  const signal = new AbortController().signal
  if (step.issues) {
    script = step.issues.reader
    const issues = await jira().projectIssues(step.issues.project, signal)
    return sorted(issues?.map(({ absent: _, ...issue }) => issue) ?? null)
  }
  if (step.evidence) {
    script = step.evidence.reader
    const { project, row, question } = step.evidence
    return sorted(await jira().evidence(project, row, question, signal))
  }
  if (step.signals) {
    script = step.signals.reader
    const { project, config, at } = step.signals
    const issues = script ? await jira().projectIssues(project, signal) : []
    return sorted(await projectSignals(db, project, profile.parse(config), new Date(at), issues ?? []))
  }
  if (step.prs) {
    const { repo, login, own, review } = step.prs
    const gh = async (args) => {
      requests.push(args)
      if (args[0] === "api") return login
      return JSON.stringify(args.includes("--author") ? own : review)
    }
    return sorted(await pullRequests(repo, signal, gh))
  }
  const { at, connections, calendar, evaluated } = step.agenda
  const live = calendar === null ? undefined : async () => {
    if (calendar === "error") throw new Error("unreadable")
    return calendar
  }
  const agenda = await notificationAgenda(db, new Date(at), connections, live, () => new Date(evaluated))
  const upcoming = [...agenda.upcoming].sort(([a], [b]) => (a < b ? -1 : 1)).map(([project, event]) => [project, event.title, event.minutes, proximity(event)])
  return { busy: agenda.busy, upcoming, unverified: agenda.unverified }
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  answers = [...(step.answers ?? [])]
  requests = []
  let answer
  try {
    answer = (await run(step)) ?? null
  } catch (error) {
    answer = { error: error.message, status: error.statusCode ?? 500, code: error.code ?? null }
  }
  process.stdout.write(`${JSON.stringify({ answer, requests })}\n`)
}
await db.close()
