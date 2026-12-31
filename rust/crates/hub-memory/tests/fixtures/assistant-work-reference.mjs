// Runs the steps of argv[3] with the microtasks of the 1.0.3 assistants over the memory of argv[2]; prints what each one answers.
import { readFileSync } from "node:fs"
import { registerHooks } from "node:module"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

// Deliberate difference with 1.0.3: on Windows it compares the root that git writes with `/` to a path with `\\`, and refuses every repository.
if (process.platform === "win32") {
  registerHooks({
    load(url, context, nextLoad) {
      const loaded = nextLoad(url, context)
      if (!url.endsWith("/assistants/developer.js")) return loaded
      const source = String(loaded.source)
      const root = "(await git(repo, ['rev-parse', '--show-toplevel'], signal)) === repo"
      if (!source.includes(root)) throw new Error("The root of the repository is compared in another way")
      return { ...loaded, source: source.replace(root, "(await realpath(await git(repo, ['rev-parse', '--show-toplevel'], signal))) === repo") }
    },
  })
}

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { WorkQueue } = await load("assistants/work.js")
const { profile } = await load("assistants/contracts.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

let script = {}
let calls = []
let contractsOn = true
let abort
const next = (name, fallback) => {
  const queue = script[name] ?? []
  const value = queue.length ? queue.shift() : fallback
  if (value && value.fail) throw new Error(value.fail)
  return value
}
const model = {
  async run(role, project, config, prompt, input, schema, remoteAllowed, signal, turn) {
    const citations = schema.shape.citations?.element?.options ?? []
    calls.push(["model", { role, project, prompt, input, citations: [...citations], remoteAllowed, worktree: turn?.worktree ?? null, team: turn?.team ?? true, owner: turn?.owner ?? false }])
    const answer = next("model", { fail: "sin respuesta" })
    if (answer.meanwhile) await db.query(answer.meanwhile)
    if (answer.then) throw new Error(answer.then)
    if (answer.abort) {
      abort.abort()
      throw new Error("This operation was aborted")
    }
    return answer
  },
  async external() { return false },
}
const lookup = async (project, query, exclude) => {
  calls.push(["lookup", { project, query, jira: exclude.jira }])
  return next("lookup", [])
}
const live = async (project, row, question) => {
  calls.push(["live", { project, kind: row?.kind ?? null, question }])
  return next("live", { status: "not_applicable", detail: "", evidence: [] })
}
const contracts = {
  enabled: () => contractsOn,
  now: () => new Date("2026-09-06T15:00:00.000Z"),
  evidence: async () => next("contracts", []),
  activities: async () => next("activities", []),
}
const work = new WorkQueue(db, model, lookup, directory, live, contracts)

async function run(step) {
  if (step.sql) return void (await db.query(step.sql))
  if (step.dump) return await db.query(step.dump)
  if (step.contracts !== undefined) return void (contractsOn = step.contracts)
  abort = new AbortController()
  if (step.enqueue) {
    const { project, config, job } = step.enqueue
    return await work.enqueue(project, profile.parse(config), 1, job, abort.signal)
  }
  if (step.recover) return void (await work.recover())
  if (step.estimates) return await work.estimates(step.estimates)
  const { project, config } = step.next
  return await work.next(project, profile.parse(config), 1, abort.signal)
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
