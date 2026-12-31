// Runs the steps of argv[3] with the clock of the schedules of 1.0.3 over the memory of argv[2]; prints what each step did and the final tables.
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
const { ScheduleAdmin } = await load("schedules/schedule-admin.js")
const { ScheduleRuntime } = await load("schedules/schedule-runtime.js")
const { AdmissionGate } = await load("admission-gate.js")
const { callScheduleTool } = await load("schedules/schedule-tools.js")
const { summarizeReplyTick, summarizeActionTick } = await load("service.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
let automations = true, seen = []
const off = new Set(), processes = new Map(), fake = {}
const unavailable = { available: false, reason: "not_connected" }
const store = new ScheduleStore(db)
const zone = () => process.env.TZ
const failed = (code) => Object.assign(new Error(code), { code, name: code })
const effects = {
  decisions: {
    async prepareDecision(input) {
      seen.push(["prepare", input])
      if (fake.decision) throw failed(fake.decision)
      return { decision_request_ref: `request-${input.run_id}` }
    },
    async revokeAll() { seen.push(["revoke"]); return fake.revoked ?? 0 },
  },
  deliveries: {
    async available() { return fake.availability ?? { gmail_self: unavailable, slack_self: unavailable } },
    async executeDelivery(input) {
      seen.push(["deliver", input])
      if (fake.receipt === "throw") throw failed("offline")
      return fake.receipt ?? { state: "sent", outbox_ref: "outbox-1" }
    },
  },
  async replyTick() { return fake.replies ?? null },
  async actionTick() { return fake.actions },
}
const automation = { enabled: () => automations, moduleEnabled: (id) => !off.has(id), effects }
const admin = new ScheduleAdmin({ store, db, zone, automationsEnabled: () => automations, deliveryAvailability: () => effects.deliveries.available() })
const admission = new AdmissionGate()
let door
const runtime = new ScheduleRuntime({
  admission,
  store, db, memory: new MemoryStore(db), automation, zone, tickMs: 1 << 30,
  usage: { async forCli(cli, model) { seen.push(["quota", cli, model]); return fake.quota ?? { status: "available", pools: [] } } },
  synthesizer: {
    async engine() { return fake.engine === undefined ? null : fake.engine },
    async run(input) {
      seen.push(["synthesize", input.system, input.content, input.schema])
      if (fake.synthesis?.hang) await new Promise((_, reject) => input.signal.addEventListener("abort", () => reject(input.signal.reason), { once: true }))
      if (fake.synthesis?.fail) throw failed(fake.synthesis.fail)
      // The engine of 1.0.3 refuses an answer that does not meet the schema before the clock sees it.
      if (typeof fake.synthesis?.value?.summary !== "string") throw failed("invalid_answer")
      return { value: fake.synthesis?.value, usage: { model: "model-1", input_tokens: 10, output_tokens: 5 } }
    },
  },
  derivedPlans: { async closeAll(reason) { seen.push(["close_derived", reason]) } },
  processes: {
    async inspect(pid) { return processes.has(pid) ? { started: processes.get(pid) } : null },
    signal(pid, signal, group) { seen.push(["signal", pid, signal, group]); if (signal === "SIGKILL" || fake.obeys) processes.delete(pid) },
    async cwdHolders(dir) { return fake.holders },
  },
})
runtime.addPeriodic("reply_tick", async () => {
  const summary = summarizeReplyTick(await effects.replyTick())
  if (summary) await store.addEvent({ type: "replies.processed", actor_kind: "system", payload: summary })
}, 60_000)
runtime.addPeriodic("action_tick", async () => {
  const summary = summarizeActionTick(await effects.actionTick())
  if (summary) await store.addEvent({ type: "action.receipt", actor_kind: "system", payload: summary })
}, 30_000)
// `runs.changed` depends on how far a launched run got when the pass ends, so it is not compared.
for (const name of ["schedule.changed", "run.persisted", "run.finished"]) runtime.events.on(name, (payload) => seen.push([name, payload]))

const answers = []
const fill = (value) => {
  if (typeof value === "string" && value.startsWith("@")) return value.slice(1).split(".").reduce((found, key) => found?.[key], answers)
  if (Array.isArray(value)) return value.map(fill)
  if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, fill(item)]))
  return value
}
for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  let answer = null
  seen = []
  if (step.clock) now = Real.parse(step.clock)
  else if (step.sql) await db.query(step.sql)
  else if ("automations" in step) automations = step.automations
  else if ("module" in step) step.on ? off.delete(step.module) : off.add(step.module)
  else if (step.fake) Object.assign(fake, step.fake)
  else if (step.door === "closes") door = admission.close()
  else if (step.door === "opens") admission.reopen(door)
  else if (step.run === "actions") {
    runtime.kickPeriodic("action_tick")
    await new Promise((resolve) => setTimeout(resolve, 20))
    answer = { seen }
  }
  else if (step.process) processes.set(step.process, step.started)
  else if (step.tool) answer = await callScheduleTool(admin, step.tool, fill(step.args), step.agent).catch((error) => ({ error: error.message }))
  else {
    if (step.run === "start") await runtime.start()
    else {
      if (step.run === "restart") await runtime.reconcileOrphans()
      const ticking = runtime.tick()
      if (step.off) {
        const limit = Real.now() + 20000
        while (!seen.some((entry) => entry[0] === "synthesize")) {
          if (Real.now() > limit) throw new Error("no synthesis started")
          await new Promise((resolve) => setTimeout(resolve, 5))
        }
        off.add(step.off)
        runtime.modulesChanged()
      }
      await ticking
    }
    await runtime.idle()
    await new Promise((resolve) => setTimeout(resolve, 20))
    await runtime.idle()
    answer = { seen }
  }
  answers.push(answer)
  process.stdout.write(`${JSON.stringify(answer)}\n`)
}
for (const table of ["schedules", "schedule_runs", "schedule_run_phases", "schedule_run_attempts", "schedule_artifacts", "schedule_deliveries", "schedule_events", "process_incidents", "settings WHERE key='schedule_timezone'"])
  process.stdout.write(`${JSON.stringify(await db.query(`SELECT * FROM ${table} ORDER BY rowid`))}\n`)
await runtime.close()
await db.close()
