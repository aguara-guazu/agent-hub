// `seed <folder> <cases>` writes the memory database of each case for both sides.
// `run <folder> <cases>` approves the item of each case and dispatches it with the effects of 1.0.3
// wired as its app does, over the catalog of the case.
import { mkdirSync, readFileSync } from "node:fs"
import { join } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { pathToFileURL } from "node:url"

const [, , mode, root, file] = process.argv
const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/${path}`).href)

const { MemoryDatabase } = await load("memory/dist/database.js")
const { Vault } = await load("memory/dist/config.js")
const { ScheduleStore } = await load("memory/dist/schedules/schedule-store.js")
const { delegatedPushPolicy } = await load("memory/dist/index.js")
const { ConnectionPool } = await load("gateway/dist/index.js")
const { Database } = await load("core/dist/db/database.js")
const { runMigrations } = await load("core/dist/db/migrations.js")
const { Store } = await load("core/dist/store.js")
const { ensureLocalOwner } = await load("core/dist/local.js")
const { createCoreScheduleEffects } = await load("core/dist/effects/wiring.js")
const { createJiraAdapters } = await load("core/dist/effects/jira.js")
const { createGitPushAdapter } = await load("core/dist/effects/git-push-adapter.js")
const { createPoolCallAudit } = await load("core/dist/effects/call-audit.js")
const { jiraWriteServerId } = await load("core/dist/effects/jira-server.js")
const { automationsEnabled } = await load("core/dist/automations.js")
const { moduleEnabled } = await load("core/dist/modules/settings.js")
const { moduleDefinition } = await load("shared/dist/modules/index.js")

const cases = JSON.parse(readFileSync(file, "utf8"))

async function seed(directory) {
  mkdirSync(directory, { recursive: true })
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  await db.query("INSERT INTO schedules(id,scope,template,template_version,kind,title,recurrence,delivery,misfire,grace_minutes,target_key,state,created_by_kind) VALUES('s','owner','daily_close',1,'synthesis','T','{}','[]','skip',0,'s','active','system')")
  await db.query("INSERT INTO schedule_runs(id,schedule_id,scheduled_for,schedule_revision,definition,trigger,state,phase) VALUES('r','s','2027-01-01T00:00:00.000Z',1,'{}','clock','succeeded','done')")
  await db.query("INSERT INTO schedule_artifacts(id,run_id,kind,title,body_md) VALUES('a-r','r','close','Cierre','x')")
  await db.close()
}

async function run(directory, one) {
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  const schedules = new ScheduleStore(db)
  const core = new Database(":memory:")
  runMigrations(core, ":memory:")
  const store = new Store(core)
  const owner = ensureLocalOwner(store)
  store.insertMachine({ user_id: owner.id, hostname: "test", os: "test", daemon_version: "test" })
  const ids = {}
  for (const slug of one.servers) {
    const server = store.insertServer({ user_id: owner.id, slug, display_name: slug, description: "", transport: "http", auth: "none", url: "https://mcp.atlassian.com/v1/mcp", command: "", args: [], env: {}, cwd: "", headers: {},
      secret_refs: { Authorization: "env://AGENTHUB_TEST_ABSENT_REFERENCE" }, requires_host_access: false, container_image: "", allow_hosts: [], allow_ports: [], read_mounts: [], write_mounts: [] })
    ids[slug] = server.id
    for (const name of one.tools) store.insertTool({ server_id: server.id, name, title: name, exposed_name: `${slug}_${name}`, description: "", input_schema: { type: "object" }, definition_hash: "h" })
  }
  if (one.chosen !== null) store.setSetting("jira.server_id", ids[one.chosen] ?? one.chosen)
  if (one.memory_off) store.setSetting(moduleDefinition("memory").setting, "0")
  const pool = new ConnectionPool(undefined, { detectContainers: false, onCall: createPoolCallAudit(store, owner.id) })
  const vault = new Vault(directory)
  const effects = createCoreScheduleEffects({ store, pool, ownerId: owner.id, moduleEnabled: (name) => moduleEnabled(store, name),
    automationsEnabled: () => automationsEnabled(store) && moduleEnabled(store, "memory"),
    adapters: ({ db }) => [...createJiraAdapters({ serverId: () => jiraWriteServerId(store, owner.id) }), createGitPushAdapter({ policy: (repoId) => delegatedPushPolicy(db, repoId) })],
    host: { directory, vault, google: { granted: () => false }, load: async () => ({ db, schedules }) } })

  const prepared = await effects.decisions.prepareDecision({ run_id: "r", artifact_id: "a-r", owner_id: "runtime", project_ids: ["p"], expires_at: "2099-01-01T00:00:00.000Z", items: [one.item] })
  await schedules.setDecisionRef("a-r", prepared.decision_request_ref)
  store.setSetting("automations_enabled", "0")
  const view = await effects.review.view("r")
  await effects.review.decide("r", { kind: "approve", ordinals: [1], digest: view.digest })
  await new Promise((resolve) => setTimeout(resolve, 100))
  if (one.automations !== "0") store.setSetting("automations_enabled", "1")
  const told = [await effects.actionTick(), await effects.replyTick()]
  const decisions = new DatabaseSync(join(directory, "decisions.sqlite"), { readOnly: true })
  const intents = decisions.prepare("SELECT state, error_code FROM action_intents").all().map((row) => ({ ...row }))
  const owned = decisions.prepare("SELECT owner_id FROM decision_requests").all().every((row) => row.owner_id === owner.id)
  decisions.close()
  const calls = store.toolCalls({ orgId: owner.organization_id, userId: owner.id, limit: 50 })
    .map((row) => [row.server_slug, row.tool_name, row.decision, row.denial_reason, row.principal]).sort()
  await pool.close()
  await db.close()
  core.close()
  return [...told, intents, calls, owned]
}

const results = []
for (const [index, one] of cases.entries()) {
  if (mode === "seed") {
    await seed(join(root, "theirs", String(index)))
    await seed(join(root, "ours", String(index)))
  } else results.push(await run(join(root, "theirs", String(index)), one))
}
if (mode === "run") process.stdout.write(JSON.stringify(results))
process.exitCode = 0
