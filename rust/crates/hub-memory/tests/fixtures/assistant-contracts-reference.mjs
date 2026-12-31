// Runs the steps of argv[3] with the contracts of the 1.0.3 assistants over the memory of argv[2]; prints what each one answers.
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
const { ContractTracker, contractSignals, withContractContext, forgetContracts } = await load("assistants/notion-contracts.js")
const { profile } = await load("assistants/contracts.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

let answers = []
let requests = []
let meanwhile
async function reader(tool, args) {
  requests.push([tool, args])
  if (meanwhile) await db.query(meanwhile)
  const next = answers.shift()
  if (!next) throw new Error("sin respuesta")
  if (next.fail) throw new Error(next.fail)
  return next
}
let open = true
let tracker
const build = (connected) => (tracker = new ContractTracker(db, connected ? reader : undefined, () => open, () => new Date()))
build(true)

async function run(step) {
  if (step.clock) return void (now = Real.parse(step.clock))
  if (step.sql) return void (await db.query(step.sql))
  if (step.dump) return await db.query(step.dump)
  if (step.enabled !== undefined) return void (open = step.enabled)
  if (step.tracker !== undefined) return void build(step.tracker)
  if (step.refresh !== undefined) {
    meanwhile = step.meanwhile
    return await tracker.refresh(step.refresh)
  }
  if (step.invalidate) return void tracker.invalidate()
  if (step.project) return await tracker.project(step.project)
  if (step.evidence) return await tracker.evidence(step.evidence)
  if (step.activities) return await tracker.activities(step.activities)
  if (step.progress) {
    const { project, config, issues } = step.progress
    return void tracker.recordProgress(project, profile.parse(config), issues && issues.map((i) => i.issue))
  }
  if (step.clear) return void tracker.clearProgress(step.clear)
  if (step.forget !== undefined) return void (await forgetContracts(db, step.forget ?? undefined))
  if (step.signals) return contractSignals(step.signals.items, step.signals.today, step.signals.remote)
  const { signal, items, today, remote } = step.context
  return withContractContext(signal, items, today, remote)
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  answers = [...(step.answers ?? [])]
  requests = []
  meanwhile = undefined
  let answer
  try {
    answer = (await run(step)) ?? null
  } catch (error) {
    answer = { error: error.message }
  }
  process.stdout.write(`${JSON.stringify({ answer, requests })}\n`)
}
await db.close()
