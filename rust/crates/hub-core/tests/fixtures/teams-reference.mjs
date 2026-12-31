// The teams of 1.0.3 with the same steps, over programs that `worker.mjs` pretends to be. Prints every answer.
// argv: folder of the memory, file of the steps.
import { execFileSync } from "node:child_process"
import { appendFileSync, existsSync, readFileSync, readdirSync, writeFileSync } from "node:fs"
import { basename, join } from "node:path"
import { pathToFileURL } from "node:url"

const load = path => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError, parse } = await load("contracts.js")
const { LocalChat, chatCoordinatorInput, chatDeleteChannelInput, chatKickInput } = await load("agents/local-chat.js")
const { HubTeamRuntime } = await load("agents/team-hub.js")
const { TeamOrchestration } = await load("agents/team-orchestration.js")
const { UsageQuotas } = await load("agents/usage-quotas.js")
const { UsageNotices } = await load("agents/usage-notices.js")
const { createFleetRecovery } = await load("agents/fleet-recovery.js")
const { LocalWatchdog } = await load("agents/local-watchdog.js")
const { requireResidentProject } = await load("assistants/teams.js")
const { AdmissionGate } = await load("admission-gate.js")
const { HubStopCoordinator } = await load("hub-stop.js")
const { UpdateDrain } = await load("update-drain.js")
const { SnapshotStore } = await load("snapshot.js")
const { Vault } = await load("config.js")
const { ScheduleRuntime } = await load("schedules/schedule-runtime.js")
const { ScheduleStore } = await load("schedules/schedule-store.js")

const [, , directory, file] = process.argv
const { agents, steps, catalog, forgets } = JSON.parse(readFileSync(file, "utf8"))
const fakes = process.env.FAKE_DIR
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
const store = new MemoryStore(db, directory, () => {})
const on = { agents: true, priority: false }
const known = {
  catalog: async () => structuredClone(catalog),
  validate: async (cli, model, effort) => {
    const found = catalog.models.find(item => item.cli === cli && item.id === model)
    if (!found || (effort && !found.efforts.includes(effort))) throw new MemoryError(409, "El modelo no está disponible.")
    return structuredClone(found)
  },
}
const snapshots = new SnapshotStore(directory, new Vault(directory), { store, appVersion: "1.0.3" })
let chat, fleet, teams, usage, notices, watchdog, admission, drain, stop
const publish = state => state
  ? db.query("INSERT INTO settings(key,value) VALUES('update_admission',$1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [JSON.stringify(state)])
  : db.query("DELETE FROM settings WHERE key='update_admission'")
// What the service does around a copy, without the modules that are not here.
const quiet = async () => {
  const token = admission.close()
  await admission.flush()
  return () => admission.reopenConfirmed(token)
}
const open = async ({ transaction, previous_stop } = {}) => {
  if (previous_stop) process.env.AGENTHUB_PREVIOUS_STOP_SOURCE = previous_stop
  else delete process.env.AGENTHUB_PREVIOUS_STOP_SOURCE
  admission = new AdmissionGate(publish)
  chat = new LocalChat(store, 60_000, () => true)
  usage = new UsageQuotas(db)
  notices = new UsageNotices(chat)
  fleet = new HubTeamRuntime(chat, directory, () => on.agents, { admission })
  fleet.session.enabled = () => on.agents
  fleet.session.notify = notice => notices.publishSession(notice)
  teams = new TeamOrchestration(chat, known, fleet, usage, () => on.agents, (sql, project, delegates) => requireResidentProject(sql, project, delegates), () => on.priority)
  watchdog = new LocalWatchdog(chat)
  const blockers = async () => {
    await admission.flush()
    const [{ n }] = await db.query("SELECT count(*) AS n FROM jobs WHERE state='running'")
    return { fleet_live: fleet.liveCount(), jobs_nonresumable: n + admission.active() }
  }
  drain = new UpdateDrain({ gate: () => admission, nonMcpBlockers: () => blockers })
  drain.configureCommittedStop(() => {})
  stop = new HubStopCoordinator({
    db, chat, fleet, admission, log: { event: () => {} }, confirmUpdate: id => snapshots.confirmUpdate(id),
    backup: reason => snapshots.create({ ...(reason ? { reason } : {}), barrier: quiet }),
    ...(transaction ? { startupTransaction: transaction } : {}),
  })
  const starting = await stop.appliedTransaction() ?? transaction
  if (starting) drain.beginStartup(starting)
  await stop.initialize()
  await teams.initialize()
}
await open()
const recovery = fallback => createFleetRecovery(db, usage, fleet, notices, fallback)
const outcomes = list => list.map(({ evidence, ...outcome }) => outcome)
const nap = time => new Promise(resolve => setTimeout(resolve, time))
const member = async name => (await db.query("SELECT * FROM chat_team_members WHERE worktree_name=$1 ORDER BY rowid DESC LIMIT 1", [name]))[0]
const beside = async (name, kind) => join(fakes, `${basename((await member(name)).workspace_path)}.${kind}`)
const lines = path => existsSync(path) ? readFileSync(path, "utf8").split("\n").filter(Boolean).map(line => JSON.parse(line)) : []
const within = async (what, look) => {
  for (const limit = Date.now() + 20_000; Date.now() < limit; await nap(5)) if (await look()) return null
  return `never: ${what}`
}

const git = (folder, ...asked) => {
  const at = "2026-01-02T03:04:05Z", { GIT_DIR, ...env } = process.env
  return execFileSync("git", ["-C", folder, ...asked], { encoding: "utf8", env: { ...env, GIT_CONFIG_GLOBAL: "", GIT_AUTHOR_DATE: at, GIT_COMMITTER_DATE: at } })
}

/** "@name.id" is a part of an answer that was kept, and "@sql:" the first value of a query. */
const kept = {}
const lookup = async reference => {
  if (reference.startsWith("@sql:")) return Object.values((await db.query(reference.slice(5)))[0] ?? {})[0] ?? null
  return reference.slice(1).split(".").reduce((value, key) => value?.[key], kept) ?? null
}
const fill = async value => {
  if (typeof value === "string" && value.startsWith("@")) return await lookup(value)
  if (Array.isArray(value)) return Promise.all(value.map(fill))
  if (value && typeof value === "object") {
    const filled = await Promise.all(Object.entries(value).map(async ([key, item]) => [key, await fill(item), item]))
    return Object.fromEntries(filled.filter(([key, item, asked]) => !(item === null && typeof asked === "string" && key !== "expected_leader_id")))
  }
  return value
}
const stops = {
  request: input => stop.request(input),
  status: ({ stop_id }) => stop.status(stop_id),
  retry: ({ stop_id }) => stop.retry(stop_id),
  cancel: ({ stop_id, reason }) => stop.cancel(stop_id, reason),
  drain: ({ stop_id }) => stop.acquireDrain(stop_id, drain),
  commit: ({ stop_id, transaction_id }) => stop.commit(stop_id, drain, transaction_id),
  doors: () => drain.shutdownStatus(),
  admit: async ({ transaction_id, boot_id }) => {
    await stop.assertStartupTransaction(transaction_id)
    const result = await drain.admitStartup(transaction_id, boot_id)
    const again = !result.ok && result.reason === "not_starting" && boot_id === drain.bootId && drain.status().admitted_transaction === transaction_id
    if (result.ok || again) await stop.resumeApplied(transaction_id)
    return result.ok || again ? { admitted: true } : { admitted: false, reason: result.reason }
  },
}
const run = {
  // The order of two plans is the one of their ids.
  prepares: async (agent, input, first) => {
    for (;;) {
      const plan = await teams.call("team_prepare", input, agents[agent])
      if ((plan.id < "8") === first) return plan
      for (const query of forgets) await db.query(query.replace("PLAN", plan.id).replaceAll("ROOT", plan.root_thread_id))
    }
  },
  copied: async id => within("copied", async () => !(await stop.status(id)).backup_pending),
  stop: (operation, input) => stops[operation](input),
  reaches: async (id, state) => within(state, async () => (await stop.status(id)).state === state),
  confirm: (agent, input) => stop.confirm(agents[agent], input.session_key, input.stop_id),
  call: (agent, operation, input) => chat.call(operation, input, agents[agent]),
  hook: (agent, event) => chat.lifecycle(agents[agent], event).then(({ session, channel, team, pending }) => ({ session, channel, team, pending: pending?.map(({ message_id, thread_id, created_at }) => ({ message_id, thread_id, created_at })) })),
  team: (agent, operation, input) => teams.call(operation, input, agents[agent]),
  // Who works for a team is known by its folder.
  works: async (name, operation, input) => {
    const { workspace_path, cli } = await member(name)
    const agent = { agent_id: `worker-${name}`, cli_kind: cli, client: cli, session_id: `gateway-${name}`, cwd: workspace_path }
    agents[name] = agent
    if (operation === "hook") return run.hook(name, input)
    return operation.startsWith("team_") ? teams.call(operation, input, agent) : chat.call(operation, input, agent)
  },
  resident: (project, cwd, current, operation, input) => teams.callForResident({ projectId: project, cwd, active: () => { if (!current) throw new MemoryError(409, "El turno terminó.") } }, operation, input),
  order: async (name, order) => { appendFileSync(await beside(name, "orders"), `${JSON.stringify(order)}\n`); return null },
  until: async (name, state) => within(`${name} ${JSON.stringify(state)}`, async () => (await member(name))?.runtime?.state === state),
  heard: async name => lines(await beside(name, "log")),
  // Each one is random, so only that there is one is compared.
  invitation: async name => ({ private: JSON.stringify(lines(await beside(name, "log"))).match(/invitation=([\w-]{43})/g)?.at(-1)?.slice(11) }),
  happened: async (name, type, many) => within(`${name} ${type}`, async () => (await db.query("SELECT e.id FROM chat_team_events e JOIN chat_team_members m ON m.id=e.member_id WHERE m.worktree_name=$1 AND e.type=$2", [name, type])).length >= many),
  writes: async (name, file) => { writeFileSync(join((await member(name)).workspace_path, file), "algo"); return null },
  commits: async name => {
    const folder = (await member(name)).workspace_path
    git(folder, "add", "-A")
    git(folder, "-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", name)
    return null
  },
  disk: async () => {
    const folders = join(directory, "fleet-worktrees"), uno = join(directory, "..", "uno")
    return [existsSync(folders) ? readdirSync(folders).length : 0, git(uno, "worktree", "list", "--porcelain").split("\n").filter(line => line.startsWith("worktree ")).length,
      git(uno, "branch", "--list").split("\n").filter(Boolean).length]
  },
  settings: async value => { writeFileSync(join(fakes, "settings.json"), JSON.stringify(value)); return null },
  switch: async next => {
    Object.assign(on, next)
    if (!on.agents) await fleet.suspend()
    return null
  },
  // What a route does with what the person asks for in the screen.
  person: async (action, body) => {
    const user = "la-persona"
    const input = { kick: chatKickInput.strict(), coordinator: chatCoordinatorInput, "channels/delete": chatDeleteChannelInput }[action]
    if (input) body = parse(input, body)
    if (action === "kick") return chat.kick(body, { user_id: user })
    if (action === "channels/restore") return chat.restoreChannel(body.channel_id)
    const result = action === "coordinator" ? await chat.designateCoordinator(body, user) : await chat.deleteChannel(body, { user_id: user })
    return { ...result, ...await teams.stopTransferredPlans(result.affected_plans) }
  },
  git: async (folder, asked) => { git(join(directory, "..", folder), "-c", "user.name=t", "-c", "user.email=t@example.invalid", ...asked); return null },
  rest: time => nap(time).then(() => null),
  alive: many => within(`${many} alive`, async () => fleet.liveCount() === many),
  base: async (folder, revision) => git(join(directory, "..", folder), "rev-parse", revision).trim(),
  branches: async folder => git(join(directory, "..", folder), "for-each-ref", "--format=%(subject)", "refs/heads").split("\n").filter(Boolean).sort(),
  file: async (path, text) => { writeFileSync(join(directory, "..", path), text); return null },
  sees: async (binding, observation) => {
    const { transitions } = await usage.ingest(observation, await usage.bind(binding))
    return transitions.length
  },
  quota: async (binding, observation) => {
    const { transitions } = await usage.ingest(observation, await usage.bind(binding))
    return outcomes(await recovery().onTransitions(transitions))
  },
  recover: async () => outcomes(await recovery({ restart: ({ member_id, generation }) => teams.continueMemberFresh(member_id, generation) }).recover()),
  look: () => watchdog.tick().then(() => null),
  plan: id => teams.humanPlan(id),
  prefer: async backend => { await teams.setPreference(backend); return teams.preference() },
  finish: async (which, project, reason) => which === "resident" ? teams.closeResidentTeams(project ?? undefined) : teams.closeDerivedForProject(project, reason),
  activity: async name => fleet.activity((await member(name)).session_id, 0),
  ready: async name => {
    const { session_id } = await member(name)
    return [await fleet.readiness(session_id), (await fleet.activityAt(session_id))?.turn_id ?? null, fleet.liveCount()]
  },
  wake: async (name, text) => fleet.wake((await member(name)).session_id, text).then(() => "told", error => error.retryLater ? "busy" : error.retryable === false ? "uncertain" : "failed"),
  orphans: () => new ScheduleRuntime({ store: new ScheduleStore(db), db, zone: () => "UTC" }).reconcileOrphans().then(() => null),
  restart: async arrival => {
    await fleet.close()
    clearTimeout(stop.timer)
    stop.arm = () => {}
    await open(arrival)
    return null
  },
  sql: query => db.query(query).then(() => null),
  rows: query => db.query(query),
}
const ofAMember = new Set(["activity", "commits", "heard", "invitation", "order", "ready", "until", "wake", "works", "writes"])
const isNobody = async (step, name) => {
  const found = await member(name)
  return !found?.[["activity", "ready", "wake"].includes(step) ? "session_id" : "workspace_path"]
}
const answers = []
for (const [name, ...args] of steps) {
  const keep = run[name].length < args.length ? args.pop() : undefined
  await nap(2)
  let answer
  try {
    const filled = await fill(args)
    answer = ofAMember.has(name) && await isNobody(name, filled[0]) ? "nobody" : await run[name](...filled) ?? null
  } catch (error) {
    answer = { refused: error instanceof MemoryError ? [error.statusCode, error.message, error.code ?? null] : [500, "error interno", null], why: error instanceof MemoryError ? undefined : String(error.stack) }
  }
  if (keep) kept[keep] = answer?.private ?? JSON.parse(JSON.stringify(answer))
  answers.push(answer?.private ? "private" : answer)
}
await fleet.close()
clearTimeout(stop.timer)
await db.close()
process.stdout.write(JSON.stringify(answers), () => process.exit(0))
