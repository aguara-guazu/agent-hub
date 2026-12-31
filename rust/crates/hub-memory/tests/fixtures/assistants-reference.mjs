// Runs the steps of argv[3] with the assistants of 1.0.3 over the memory of argv[2]; prints what each one answers.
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
const { discoverBindings } = await load("assistants/portfolio.js")
const { requireResidentProject } = await load("assistants/teams.js")
const { profile, portfolioPolicy } = await load("assistants/contracts.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

let identity = {}
let jira = true
const identities = {
  slack: async (id) => identity.slack?.[id] ?? null,
  jira: async () => {
    if (identity.jira === "error") throw new Error("unreadable")
    return identity.jira ?? null
  },
  channelName: async (_, channel) => identity.names?.[channel] ?? null,
  jiraFor: async (id) => identity.jira_for?.[id] ?? null,
}
const enabled = (module) => jira || (module !== "connections" && module !== "mcp")
const resident = new Resident(db, {}, async () => [], {}, enabled, () => new Date(), undefined, identities)
resident.notifications.agenda = async () => ({ upcoming: new Map() })

async function run(step) {
  if (step.clock) return void (now = Real.parse(step.clock))
  if (step.sql) return void (await db.query(step.sql))
  if (step.dump) return await db.query(step.dump)
  if (step.identities) return void (identity = step.identities)
  if (step.settings) return await resident.settings(step.settings)
  if (step.projects) return await resident.projects()
  if (step.save) return await resident.save(step.save.project, profile.parse(step.save.config), step.save.version)
  if (step.policy) return await resident.policy()
  if (step.set_policy) return await resident.setPolicy(portfolioPolicy.parse(step.set_policy.config), step.set_policy.version)
  if (step.homebrew) {
    const changed = []
    resident.trackingChanged = (project) => changed.push(project)
    await resident.reconcileHomebrew()
    return changed.sort()
  }
  if (step.discover) {
    const found = await discoverBindings(db, identities, step.discover.connections)
    if (step.discover.moved) await db.query("UPDATE assistant_profiles SET version=version+1")
    const stored = []
    for (const row of found) {
      const next = profile.parse({ ...row.previous, ...row.bindings })
      if (JSON.stringify(next) === JSON.stringify(row.previous)) continue
      const changed = await db.transaction(async (sql) => {
        const [p] = await sql.query("SELECT version FROM assistant_profiles WHERE project_id=$1", [row.id])
        if (p?.version !== row.version) return false
        await resident.applyConfig(sql, row.id, row.previous, next, row.version)
        return true
      })
      if (changed) stored.push(row.id)
    }
    return { found, stored }
  }
  if (step.require) return void (await db.transaction((sql) => requireResidentProject(sql, step.require.project, step.require.delegates)))
  const listing = step.inbox ?? step.totals
  if (listing) {
    jira = listing.jira
    return step.inbox
      ? await resident.inbox(listing.project ?? undefined, listing.view, listing.limit, listing.offset, listing.search)
      : await resident.inboxTotals(listing.project ?? undefined, listing.view, listing.search)
  }
  jira = step.conversation.jira
  return await resident.conversation(step.conversation.project, step.conversation.case)
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  let answer
  try {
    answer = (await run(step)) ?? null
  } catch (error) {
    answer = { error: error.message, status: error.statusCode ?? null }
  }
  process.stdout.write(`${JSON.stringify(answer)}\n`)
}
await db.close()
