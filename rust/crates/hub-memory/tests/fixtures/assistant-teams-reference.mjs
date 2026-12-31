// Runs the steps of argv[2] against the resident teams route of 1.0.3.
import { readFileSync } from "node:fs"
import { createRequire } from "node:module"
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

// The hour long timers of a grant follow the clock of the steps.
const timers = new Set()
const wait = globalThis.setTimeout
const stop = globalThis.clearTimeout
globalThis.setTimeout = (run, delay, ...given) => {
  if (delay < 600_000) return wait(run, delay, ...given)
  const timer = { at: now + delay, run, unref() { return this } }
  timers.add(timer)
  return timer
}
globalThis.clearTimeout = (timer) => { if (!timers.delete(timer)) stop(timer) }
const due = () => { for (const timer of [...timers]) if (timer.at <= now) { timers.delete(timer); timer.run() } }

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const packageFile = `${process.env.REPOSITORY}/packages/memory/package.json`
const { default: Fastify } = await import(pathToFileURL(createRequire(packageFile).resolve("fastify")).href)
const { registerResidentTeams } = await load("assistants/teams.js")

let available = true, closed = false
const backend = { callForResident: async (grant, operation, input) => {
  grant.active()
  return { project: grant.projectId, cwd: grant.cwd, operation, input }
} }
const app = Fastify()
app.setErrorHandler((error, _request, reply) => reply.code(error.statusCode ?? 500).send({ detail: error.message }))
const open = registerResidentTeams(app, {
  backend: async () => backend, available: () => available, baseUrl: "http://127.0.0.1:8123/",
  admission: { isClosed: () => closed, track: (_, run) => run() },
})
await app.ready()

const turns = {}
for (const step of JSON.parse(readFileSync(process.argv[2], "utf8"))) {
  let answer = null
  if (step.clock) {
    now = Real.parse(step.clock)
    due()
  } else if (step.open) {
    const controller = new AbortController()
    const turn = await open(step.project, step.cwd, controller.signal)
    turns[step.open] = { turn, controller }
    answer = turn ? { url: turn.env.AGENTHUB_RESIDENT_TEAM_URL, token: turn.env.AGENTHUB_RESIDENT_TEAM_TOKEN.length,
      names: Object.keys(turn.env).sort(), guidance: turn.guidance } : null
  } else if (step.drop) turns[step.drop].turn.close()
  else if (step.abort) turns[step.abort].controller.abort()
  else if (step.available !== undefined) available = step.available
  else if (step.door) closed = step.door === "closes"
  else {
    const token = step.use ? turns[step.use].turn.env.AGENTHUB_RESIDENT_TEAM_TOKEN : step.token
    const response = await app.inject({ method: "POST", url: "/api/assistants/teams/call",
      headers: token === undefined ? {} : { authorization: "Bearer " + token },
      ...(step.body === undefined ? {} : { payload: step.body }) })
    answer = [response.statusCode, response.json(), response.headers["cache-control"] ?? null]
  }
  process.stdout.write(`${JSON.stringify(answer)}\n`)
}
await app.close()
