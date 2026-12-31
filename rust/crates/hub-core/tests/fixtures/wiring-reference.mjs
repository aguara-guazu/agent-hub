// `seed <folder> <cases>` writes the memory database of each case for both sides.
// `run <folder> <cases>` runs the steps of each case with the effects of 1.0.3 over its database.
import { mkdirSync, readFileSync } from "node:fs"
import { join } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { setTimeout as sleep } from "node:timers/promises"
import { pathToFileURL } from "node:url"

const [, , mode, root, file] = process.argv
const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/${path}`).href)

let web = []
let log = []
const mail = (raw) => {
  const part = Buffer.from(raw, "base64url").toString("utf8").split("Content-Transfer-Encoding: base64\r\n\r\n")[1].split("\r\n--")[0]
  return Buffer.from(part.replace(/\s/g, ""), "base64").toString("utf8")
}
globalThis.fetch = async (url, init = {}) => {
  log.push(["web", init.method ?? "GET", String(url), ...(init.body ? [mail(JSON.parse(init.body).raw)] : [])])
  const next = web.shift()
  if (!next) throw new Error("offline")
  return new Response(JSON.stringify(next.body), { status: next.status })
}

const { MemoryDatabase } = await load("memory/dist/database.js")
const { Vault } = await load("memory/dist/config.js")
const { ScheduleStore } = await load("memory/dist/schedules/schedule-store.js")
const { GoogleAuth } = await load("memory/dist/connectors/google-auth.js")
const { Database } = await load("core/dist/db/database.js")
const { runMigrations } = await load("core/dist/db/migrations.js")
const { Store } = await load("core/dist/store.js")
const { ensureLocalOwner } = await load("core/dist/local.js")
const { createCoreScheduleEffects } = await load("core/dist/effects/wiring.js")

const CODE = /[2-9A-HJ-NP-TV-Z]{4}-[2-9A-HJ-NP-TV-Z]{4}/
const SCHEDULE = "INSERT INTO schedules(id,scope,template,template_version,kind,title,recurrence,delivery,misfire,grace_minutes,target_key,state,created_by_kind) VALUES('s','owner','daily_close',1,'synthesis','T','{}','[]','skip',0,'s','active','system')"

const cases = JSON.parse(readFileSync(file, "utf8"))

async function seed(directory, one) {
  mkdirSync(directory, { recursive: true })
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  await db.query(SCHEDULE)
  for (const [index, [run, kind, title, body]] of one.runs.entries()) {
    await db.query("INSERT INTO schedule_runs(id,schedule_id,scheduled_for,schedule_revision,definition,trigger,state,phase) VALUES($1,'s',$2,1,'{}','clock','succeeded','done')",
      [run, `2027-01-01T00:0${index}:00.000Z`])
    await db.query("INSERT INTO schedule_artifacts(id,run_id,kind,title,body_md) VALUES($1,$2,$3,$4,$5)", [`a-${run}`, run, kind, title, body])
  }
  for (const statement of one.seed ?? []) await db.query(statement)
  await db.close()
  new Vault(directory).save("g", { access_token: "access", refresh_token: "refresh", expires_at: 4102444800000,
    scope: "https://www.googleapis.com/auth/gmail.send https://www.googleapis.com/auth/gmail.readonly" })
}

const EXPIRY = { "@future": () => "2099-01-05T09:05:00.000Z", "@past": () => new Date(Date.now() - 3600_000).toISOString(), "@old": () => new Date(Date.now() - 5 * 86400_000).toISOString() }

async function run(directory, one) {
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  const schedules = new ScheduleStore(db)
  const core = new Database(":memory:")
  runMigrations(core, ":memory:")
  const store = new Store(core)
  const ownerId = ensureLocalOwner(store).id
  const vault = new Vault(directory)
  const switches = { ...one.switches }
  let automations = true
  web = [...(one.web ?? [])]
  log = []
  const fetcher = globalThis.fetch
  let code = ""
  const replies = {
    slack_read_user_profile: () => ({ content: [{ type: "text", text: JSON.stringify({ user: { id: "U0AAAAAAA", team_id: "T1" } }) }] }),
    slack_send_message: () => ({ content: [], structured_content: { ts: "1700000000.000100", channel: "D0BBBBBBB" } }),
    slack_read_thread: () => ({ content: [], structured_content: { messages: [{ ts: "1700000000.000200", thread_ts: "1700000000.000100", user: "U0AAAAAAA", team: "T1", text: `${code} ok` }] } }),
  }
  const pool = { callTool: async (_agent, _spec, tool, args) => {
    log.push(["call", tool])
    if (tool === "slack_send_message") code = JSON.stringify(args).match(CODE)[0]
    return { is_error: false, ...replies[tool]() }
  } }
  if (one.slack) {
    store.insertMachine({ user_id: ownerId, hostname: "test", os: "test", daemon_version: "test" })
    const server = store.insertServer({ user_id: ownerId, slug: "slack", display_name: "Slack", description: "", transport: "http", auth: "none", url: "https://slack.com/mcp", command: "", args: [], env: {}, cwd: "", headers: {},
      secret_refs: {}, requires_host_access: false, container_image: "", allow_hosts: [], allow_ports: [], read_mounts: [], write_mounts: [] })
    for (const name of Object.keys(replies)) store.insertTool({ server_id: server.id, name, title: name, exposed_name: `slack_${name}`, description: "", input_schema: { type: "object" }, definition_hash: "h" })
  }
  const effects = createCoreScheduleEffects({
    store, pool, ownerId,
    automationsEnabled: () => automations,
    moduleEnabled: (name) => switches[name] !== false,
    adapters: [{
      kind: "jira_worklog", tools: [], effect: { parse: (raw) => raw },
      prepare: async (_context, effect) => {
        log.push(["prepare", effect])
        if (effect.result === "rejected") throw new Error("no")
        return effect
      },
      execute: async (_context, prepared) => {
        log.push(["execute", prepared])
        if (prepared.result === "throw") throw new Error("lost")
        return { state: prepared.result ?? "succeeded", ...(prepared.result ? {} : { remote_ref: "R-1" }) }
      },
      reconcile: async () => null,
    }],
    host: { directory, vault, google: new GoogleAuth(vault, "http://127.0.0.1:4100/api/memory/google/callback", fetcher), load: async () => ({ db, schedules }) },
  })
  const prepared = {}
  const told = []
  for (const [step, ...args] of one.steps) {
    let answer
    try {
      if (step === "prepare") {
        const [name, items, expiry, projects = ["p"]] = args
        const done = await effects.decisions.prepareDecision({ run_id: name, artifact_id: `a-${name}`, owner_id: "runtime", project_ids: projects, items, expires_at: EXPIRY[expiry]() })
        answer = ["request", done.decision_request_ref]
        prepared[name] = done.decision_request_ref
      } else if (step === "link") {
        await schedules.setDecisionRef(`a-${args[0]}`, prepared[args[0]])
        answer = null
      } else if (step === "ref") {
        const artifact = await schedules.artifactOfRun(args[0])
        answer = artifact.decision_request_ref === null ? "none" : artifact.decision_request_ref === prepared[args[0]] ? "first" : "other"
      } else if (step === "pending") answer = await effects.attention.pending_responses()
      else if (step === "carryover") answer = await effects.attention.carryover_items()
      else if (step === "view") answer = await effects.review.view(args[0])
      else if (step === "decide") {
        const [name, approve, ordinals, digest] = args
        const view = digest === "shown" ? await effects.review.view(name) : null
        answer = await effects.review.decide(name, { kind: approve ? "approve" : "reject", ordinals, digest: view?.digest ?? digest })
        await sleep(300)
      } else if (step === "revise") answer = await effects.review.revise(args[0], { ordinal: args[1], seconds: args[2] })
      else if (step === "repropose") answer = await effects.review.repropose(args[0])
      else if (step === "release") answer = await effects.review.releaseDelivery(args[0], args[1])
      else if (step === "replies") answer = await effects.replyTick()
      else if (step === "actions") answer = await effects.actionTick()
      else if (step === "revokeAll") answer = await effects.decisions.revokeAll()
      else if (step === "available") answer = await effects.deliveries.available()
      else if (step === "deliver") answer = await effects.deliveries.executeDelivery({ delivery_id: "d", run_id: args[0], artifact_id: args[1], target: args[2], generation: 1 })
      else if (step === "automations") { automations = args[0]; answer = null }
      else if (step === "switch") { switches[args[0]] = args[1]; answer = null }
      else if (step === "sql") { await db.query(args[0]); answer = null }
      else if (step === "states") answer = await db.query("SELECT run_id,ordinal,kind,state FROM schedule_item_states ORDER BY run_id,ordinal")
      else if (step === "owners") {
        const decisions = new DatabaseSync(join(directory, "decisions.sqlite"), { readOnly: true })
        answer = decisions.prepare("SELECT owner_id FROM decision_requests").all().map((row) => row.owner_id === ownerId ? "owner" : row.owner_id)
        decisions.close()
      }
      else if (step === "set") {
        const patch = { sending: { state: "sending", attempts: 2 }, cut: { state: "uncertain", error_code: "retry_failed" }, sent: { state: "sent", outbox_ref: "o", error_code: null }, failed: { state: "failed", outbox_ref: null, error_code: "auth" } }[args[1]]
        await schedules.setDelivery(args[0], patch)
        answer = null
      } else if (step === "row") answer = (await db.query("SELECT state,attempts,outbox_ref,error_code FROM schedule_deliveries WHERE id=$1", [args[0]]))[0]
      else if (step === "reconcile") {
        const decisions = new DatabaseSync(join(directory, "decisions.sqlite"), { readOnly: true })
        const intent = decisions.prepare("SELECT a.intent_id FROM action_intents a JOIN decision_items i ON i.request_id = a.request_id AND i.item_id = a.item_id WHERE i.ordinal = ?").get(args[0])
        decisions.close()
        answer = await effects.actions.reconcile(intent?.intent_id ?? "00000000-0000-4000-8000-000000000000")
      }
      else if (step === "key") answer = Buffer.from(vault.read("decision-verifier")?.key ?? "", "base64").length
    } catch (error) {
      if (error.constructor.name === "NoActionableItems") answer = ["refused", "delivery_unavailable"]
      else if (error.constructor.name === "DecisionAuthorityUnavailable") answer = ["refused", "hub_restart"]
      else if (error.status) answer = ["refused", error.status, error.code]
      else answer = ["threw"]
    }
    if (step === "deliver" && answer.outbox_ref) answer.outbox_ref = "<outbox>"
    told.push([step, answer ?? null, log.splice(0)])
  }
  await db.close()
  core.close()
  return told
}

const answers = []
for (const [index, one] of cases.entries()) {
  if (mode === "seed") {
    await seed(join(root, "theirs", String(index)), one)
    await seed(join(root, "ours", String(index)), one)
  } else answers.push(await run(join(root, "theirs", String(index)), one))
}
if (mode === "run") process.stdout.write(JSON.stringify(answers))
