// Runs the cases of argv[3] with the executor and the Jira adapters of 1.0.3, keeping the decisions of each in a folder of argv[2].
import { mkdirSync, readFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/${path}`).href)
const { DecisionStore } = await load("memory/dist/decisions/store.js")
const { DecisionService } = await load("memory/dist/decisions/service.js")
const { CoreActionExecutor } = await load("core/dist/effects/executor.js")
const { createJiraAdapters } = await load("core/dist/effects/jira.js")
const { EffectToolDenied } = await load("core/dist/effects/tools.js")

const [, , root, file] = process.argv
const answers = []
for (const [index, one] of JSON.parse(readFileSync(file, "utf8")).entries()) {
  const directory = join(root, String(index))
  mkdirSync(directory, { recursive: true })
  const open = () => new DecisionStore(join(directory, "decisions.sqlite"), { key: Buffer.alloc(32, 7), exclusions: { add: async () => {} } })
  let store = open()
  const calls = []
  const used = {}
  let intent = "", cut = () => {}
  const tools = (server) => ({
    server_id: server,
    enabled: () => true,
    call: (name, args) => {
      calls.push([server, name, args])
      const list = one.replies[name]
      const answer = list[Math.min(used[name] ?? 0, list.length - 1)]
      used[name] = (used[name] ?? 0) + 1
      if (answer.recover) store.recover()
      if (answer === "cut") { cut(); return new Promise(() => {}) }
      if (answer === "denied") return Promise.reject(new EffectToolDenied(name, "tool_off"))
      if (answer === "failed") return Promise.reject(new Error("failed"))
      const text = answer.text?.replaceAll("@intent", intent)
      const content = answer.content
      return Promise.resolve({ content: text === undefined ? [] : [{ type: "text", text }], is_error: !!answer.error, structured_content: content })
    },
  })
  const servers = one.servers ?? ["jira"]
  const bound = one.bound
  const executor = () => new CoreActionExecutor({
    decisions: new DecisionService(store, async () => one.authorityNow ?? "live"),
    adapters: createJiraAdapters(bound ? { serverId: () => bound } : {}),
    automationsEnabled: () => one.automations !== false,
    tools: { candidates: (names) => { calls.push(["candidates", names]); return servers }, forServer: (server) => tools(server) },
  })
  const approve = (run) => {
    const prepared = store.prepareDecision({ run_id: run, artifact_id: `${run}-artifact`, owner_id: "owner", project_ids: ["p"], expires_at: "2099-01-01T00:00:00.000Z",
      items: [{ ordinal: 1, kind: one.kind, project_id: "p", summary: "algo", exact_effect: one.effect }] })
    const request = store.publicRequest(prepared.request_id)
    store.consumeOwner({ request_id: prepared.request_id, approve: true, ordinals: [1], digest: request.canonical_digest })
    return prepared.request_id
  }
  const runs = one.twice ? ["a", "b"] : ["a"]
  const told = []
  try {
    const requests = runs.map(approve)
    const pending = store.pendingIntents()
    for (const request of requests) {
      const row = pending.find((candidate) => candidate.request_id === request)
      if (!row) { told.push(["threw", "no pending intent"]); break }
      intent = row.intent_id
      const seen = () => {
        const now = store.intent(row.intent_id)
        return [now.state, now.error_code, now.remote_ref]
      }
      const plain = (receipt) => [receipt.state, receipt.error_code ?? null, receipt.remote_ref ?? null]
      const execute = async (generation) => {
        const reached = new Promise((resolve) => { cut = () => resolve("cut") })
        if (one.authority) one.authorityNow = one.authority
        const outcome = await Promise.race([executor().executeApprovedAction({ intent_id: row.intent_id, expected_generation: generation }), reached])
        return outcome === "cut" ? "cut" : plain(outcome)
      }
      told.push(["execute", await execute(row.generation + (one.generation ?? 0)), seen()])
      for (const step of one.then) {
        if (step === "execute") told.push([step, await execute(store.intent(row.intent_id).generation), seen()])
        else if (step === "reconcile") told.push([step, plain(await executor().reconcile(row.intent_id)), seen()])
        else { store.close(); store = open(); store.recover(); told.push([step, null, seen()]) }
      }
      const masked = JSON.stringify(calls.splice(0)).replaceAll(row.intent_id, "<intent>")
      told.push(["calls", JSON.parse(masked)])
    }
  } catch (error) {
    told.push(["threw", error.code ?? error.message])
  }
  store.close()
  answers.push(JSON.parse(JSON.stringify(told).replace(/[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}/g, "<id>")))
}
process.stdout.write(JSON.stringify(answers))
