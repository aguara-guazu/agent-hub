// `seed <folder> <cases>` writes the memory database of each case for both sides.
// `run <folder> <cases>` sends the requests of each case to the decision routes of 1.0.3.
import { mkdirSync, readFileSync } from "node:fs"
import { createRequire } from "node:module"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const [, , mode, root, file] = process.argv
const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/${path}`).href)
const required = createRequire(`${process.env.REPOSITORY}/packages/memory/package.json`)
const { default: Fastify } = await import(pathToFileURL(required.resolve("fastify")).href)
const { MemoryDatabase } = await load("memory/dist/database.js")
const { MemoryError } = await load("memory/dist/contracts.js")
const { DecisionReviewError } = await load("memory/dist/decisions/review.js")
const { registerDecisionRoutes } = await load("memory/dist/decision-routes.js")
const { Database } = await load("core/dist/db/database.js")
const { runMigrations } = await load("core/dist/db/migrations.js")
const { Store } = await load("core/dist/store.js")
const { installModuleGuards } = await load("core/dist/modules/routes.js")
const { moduleDefinition } = await load("shared/dist/modules/index.js")

const cases = JSON.parse(readFileSync(file, "utf8"))

async function seed(directory, one) {
  mkdirSync(directory, { recursive: true })
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  for (const statement of one.seed) await db.query(statement)
  await db.close()
}

async function run(directory, one) {
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  const core = new Database(":memory:")
  runMigrations(core, ":memory:")
  const store = new Store(core)
  let calls = []
  const answers = { ...one.answers }
  const used = {}
  const answered = (name) => {
    const list = answers[name] ?? [null]
    const answer = list[Math.min(used[name] ?? 0, list.length - 1)]
    used[name] = (used[name] ?? 0) + 1
    if (answer?.refused) throw new DecisionReviewError(...answer.refused)
    if (answer === "fails") throw new Error("fails")
    return structuredClone(answer)
  }
  const told = (name, ...given) => { calls.push([name, ...given]); return answered(name) }
  const effects = one.absent ? undefined : {
    review: {
      view: async (run) => told("view", run),
      decide: async (run, input) => told("decide", run, input.kind === "approve", input.ordinals, input.digest ?? null),
      revise: async (run, input) => told("revise", run, input.ordinal, input.seconds),
      repropose: async (run) => told("repropose", run),
      releaseDelivery: async (run, integration) => told("release", run, integration),
    },
    deliveries: {
      available: async () => told("available"),
      executeDelivery: async (input) => told("execute", input.delivery_id, input.run_id, input.artifact_id, input.target, input.expected_generation),
    },
    actions: { reconcile: async (intent) => told("reconcile", intent) },
  }
  const app = Fastify()
  app.setErrorHandler((error, _request, reply) => {
    if (error instanceof MemoryError) return reply.code(error.statusCode).send({ detail: error.message, ...(error.code ? { code: error.code } : {}), ...(error.location?.field ? { field: error.location.field } : {}), ...(error.location?.reason ? { reason: error.location.reason } : {}) })
    return reply.code(error.statusCode ?? 500).send({ detail: error.message })
  })
  installModuleGuards(app, store, async () => ({ id: "owner" }))
  const service = { get: async () => ({ db, schedules: { store: { setDelivery: async (id, patch) => { calls.push(["set", id, patch]) } } } }) }
  registerDecisionRoutes(app, effects, async () => ({ id: "owner" }), { service, automationsEnabled: () => true })
  await app.ready()
  const results = []
  for (const step of one.steps) {
    let answer = null
    calls = []
    if (step.sql) await db.query(step.sql)
    else if (step.off) {
      for (const id of ["memory", "schedules", "connections"]) store.setSetting(moduleDefinition(id).setting, step.off.includes(id) ? "0" : "1")
    } else {
      const response = await app.inject({ method: step.method, url: step.url, ...(step.body === undefined ? {} : { payload: step.body }) })
      const headers = Object.keys(response.headers).filter((name) => !["content-type", "content-length", "date", "connection"].includes(name))
      answer = [response.statusCode, response.statusCode === 500 ? null : response.json(), headers]
    }
    results.push([answer, calls])
  }
  await app.close()
  await db.close()
  core.close()
  return results
}

const results = []
for (const [index, one] of cases.entries()) {
  if (mode === "seed") {
    await seed(join(root, "theirs", String(index)), one)
    await seed(join(root, "ours", String(index)), one)
  } else results.push(await run(join(root, "theirs", String(index)), one))
}
if (mode === "run") process.stdout.write(JSON.stringify(results))
