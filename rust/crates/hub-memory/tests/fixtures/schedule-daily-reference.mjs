// Runs the steps of argv[3] with the daily templates of 1.0.3 over the memory of argv[2]; prints what each one collects and renders.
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
const { MemoryStore } = await load("store.js")
const { ScheduleStore } = await load("schedules/schedule-store.js")
const { dailyTemplates } = await load("daily-templates.js")
const { statusSynthesisSchema } = await load("projects/project-status.js")
const { closeSynthesisSchema } = await load("daily-close.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
const memory = new MemoryStore(db), store = new ScheduleStore(db)
const template = (id) => dailyTemplates.find((entry) => entry.id === id)
const own = {
  uncertain_deliveries: async () => (await store.uncertainDeliveries()).map((row) => ({ ref: String(row.id), summary: `Entrega ${row.target} incierta`, at: String(row.updated_at), ...(row.project_id ? { project_id: String(row.project_id) } : {}) })),
  overdue_close: async () => (await store.overdueCloses()).map((row) => ({ ref: String(row.id), summary: "Cierre del día no ejecutado", at: String(row.scheduled_for) })),
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  let answer = null
  if (step.clock) now = Real.parse(step.clock)
  else if (step.sql) await db.query(step.sql)
  else if (step.dump) answer = await db.query(step.dump)
  else if (step.status || step.close) {
    const { id, account, activated, pushes, assignees, automation, workday_hours, answer: told, model, ...ctx } = step.status ?? step.close
    const entry = template(id)
    const failing = (value) => async () => {
      if (value === null) throw new Error("unreadable")
      return value
    }
    const attention = step.close && automation !== false ? { activated_projects: failing(activated), push_candidates: failing(pushes) } : {}
    const assigneeOf = async (key) => {
      const seen = assignees?.[key] ?? [null, false]
      if (seen === "error") throw new Error("unreadable")
      return { account_id: seen[0], verified: seen[1] }
    }
    const deps = { store: memory, now: () => new Date(), statusProjects: () => store.statusProjects(), attention, options: { workday_hours },
      ...(account === undefined ? {} : { jira: { ownerAccountId: async () => account, assigneeOf } }) }
    const collected = await entry.collect({ ...ctx, params: {}, instructions: "" }, deps)
    const wanted = entry.synthesize.when(collected) ? { system: entry.synthesize.system, output: entry.synthesize.output, max_input_chars: entry.synthesize.max_input_chars } : null
    const accepted = told !== null && (step.status ? statusSynthesisSchema : closeSynthesisSchema).safeParse(told).success
    const draft = entry.render(ctx, collected, told, model ? { model } : {})
    for (const writer of draft.writers ?? []) await writer.write(db)
    const versions = []
    for (const snapshot of draft.snapshots ?? []) versions.push([snapshot.project_id, await snapshot.write(db)])
    answer = { project_ids: collected.project_ids, remote_allowed: collected.remote_allowed, sections: collected.sections, synthesis: wanted, accepted,
      draft: { kind: draft.kind, title: draft.title, body_md: draft.body_md, items: draft.items, proposed_effects: draft.proposed_effects ?? [] }, versions }
  }
  else {
    const { id, account, pending, carryover, ...ctx } = step.brief
    const entry = template(id)
    const attention = { ...own, ...(pending ? { pending_responses: async () => pending, carryover_items: async () => carryover } : {}) }
    const deps = { store: memory, now: () => new Date(), statusProjects: () => store.statusProjects(), attention,
      ...(account === undefined ? {} : { jira: { ownerAccountId: async () => account, assigneeOf: async () => ({ account_id: null, verified: false }) } }) }
    const collected = await entry.collect(ctx, deps)
    const draft = entry.render(ctx, collected, null)
    answer = { project_ids: collected.project_ids, data: collected.sections[0].data,
      draft: { kind: draft.kind, title: draft.title, body_md: draft.body_md, items: draft.items, proposed_effects: draft.proposed_effects, snapshot_refs: draft.snapshot_refs } }
  }
  process.stdout.write(`${JSON.stringify(answer)}\n`)
}
await db.close()
