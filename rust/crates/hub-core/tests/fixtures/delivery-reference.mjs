// `run <folder> <cases>` runs the cases with the delivery and the Slack replies of 1.0.3.
// `mask <file>` replaces in the answers of both sides what each run draws: ids, codes and boundaries.
import { mkdirSync, readFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const [, , mode, first, second] = process.argv

const decoded = (raw) => Buffer.from(raw, "base64url").toString("utf8")
  .replace(/(Content-Transfer-Encoding: base64\r\n\r\n)([A-Za-z0-9+/=\r\n]+?)(\r\n--|$)/g, (_, head, body, end) => head + Buffer.from(body.replace(/\s/g, ""), "base64").toString("utf8") + end)

const mask = ({ told, codes }) => {
  let out = JSON.stringify(told, (key, value) => key === "raw" ? decoded(value) : value)
  for (const code of codes) out = out.replaceAll(code, "<code>").replaceAll(code.replaceAll("-", ""), "<code>")
  return JSON.parse(out
    .replace(/[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}/g, "<id>")
    .replace(/hub-alt_[0-9a-f]{24}/g, "<boundary>")
    .replace(/Date: [^\\]+/g, "Date: <date>"))
}

const masking = mode === "mask"
if (masking) process.stdout.write(JSON.stringify(JSON.parse(readFileSync(first, "utf8")).map(mask)))

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/${path}`).href)
const { DecisionStore } = await load("memory/dist/decisions/store.js")
const { DecisionService } = await load("memory/dist/decisions/service.js")
const { Vault } = await load("memory/dist/config.js")
const { GoogleAuth } = await load("memory/dist/connectors/google-auth.js")
const { GmailSelfSender } = await load("memory/dist/connectors/gmail-send.js")
const { createDeliveryAdapters } = await load("core/dist/effects/delivery.js")
const { SlackSelfDelivery } = await load("core/dist/effects/slack-self.js")
const { pollSlackReplies } = await load("core/dist/effects/slack-replies.js")
const { EffectToolDenied } = await load("core/dist/effects/tools.js")

const answers = []
const cases = masking ? [] : JSON.parse(readFileSync(second, "utf8"))
for (const [index, one] of cases.entries()) {
  const directory = join(first, String(index))
  mkdirSync(directory, { recursive: true })
  const log = []
  let added = 0
  const exclusions = { add: async (entries) => {
    if (one.sinkFails || (one.sinkFailsAfter !== undefined && added++ >= one.sinkFailsAfter)) throw new Error("sink")
    log.push(["excluded", entries.map((entry) => [entry.integration, entry.account, entry.kind, entry.native_id])])
  } }
  const store = new DecisionStore(join(directory, "decisions.sqlite"), { key: Buffer.alloc(32, 7), exclusions })
  const service = new DecisionService(store, async () => one.authority ?? "live")
  const vault = new Vault(directory)
  vault.save("g", { access_token: "access", refresh_token: "refresh", expires_at: 4102444800000, scope: one.scope === "send" ? "https://www.googleapis.com/auth/gmail.send" : "https://www.googleapis.com/auth/gmail.readonly" })
  const web = [...one.web]
  const fetcher = async (url, init = {}) => {
    log.push(["web", init.method ?? "GET", String(url), init.body ? JSON.parse(init.body) : null])
    const next = web.shift()
    if (!next) throw new Error("offline")
    return new Response(JSON.stringify(next.body), { status: next.status })
  }
  const sender = new GmailSelfSender(new GoogleAuth(vault, "http://127.0.0.1:4100/api/memory/google/callback", fetcher), fetcher)
  let servers = one.servers
  let delivery = ""
  let request = null
  if (one.artifact?.decision) {
    const prepared = store.prepareDecision({ run_id: "r", artifact_id: "a", owner_id: "owner", project_ids: ["p"], expires_at: "2099-01-01T00:00:00.000Z",
      items: [{ ordinal: 1, kind: "jira_comment", project_id: "p", summary: "Comentar PAR-1", exact_effect: { kind: "jira_comment" } }] })
    request = prepared.request_id
    if (one.decided) store.consumeOwner({ request_id: request, approve: false, ordinals: [1], digest: store.publicRequest(request).canonical_digest })
  }
  const codes = request && !one.decided ? [store.codeFor(request)] : []
  const fill = (value) => value.replaceAll("@delivery", delivery).replaceAll("@code", codes[0] ?? "")
  const used = {}
  const tools = {
    candidates: (names) => { log.push(["candidates", names]); return servers },
    published: () => one.published,
    forServer: (server) => ({
      server_id: server,
      enabled: () => true,
      call: (name, args) => {
        log.push(["call", server, name, args])
        const list = one.replies[name]
        const answer = list[Math.min(used[name] ?? 0, list.length - 1)]
        used[name] = (used[name] ?? 0) + 1
        if (answer === "denied") return Promise.reject(new EffectToolDenied(name, "tool_off"))
        if (answer === "failed") return Promise.reject(new Error("failed"))
        const content = answer.content === undefined ? undefined : JSON.parse(fill(JSON.stringify(answer.content)))
        return Promise.resolve({ content: answer.text === undefined ? [] : [{ type: "text", text: fill(answer.text) }], is_error: !!answer.error, structured_content: content })
      },
    }),
  }
  const slack = new SlackSelfDelivery({ store, tools, exclusions })
  const adapters = createDeliveryAdapters({
    store, exclusions, slack,
    artifacts: { load: async () => one.artifact ? { kind: one.artifact.kind, title: one.artifact.title, body_md: one.artifact.body_md, decision_request_ref: one.artifact.ref ?? request } : null },
    briefEmailReminders: async () => one.reminders,
    gmail: { sender, connectorId: async () => one.sender, sendPending: async () => one.awaiting },
  })
  const told = []
  for (const [step, argument] of one.steps) {
    let answer
    try {
      if (step === "available") answer = await adapters.available()
      else if (step === "poll") answer = await pollSlackReplies({ store, service, tools })
      else if (step === "servers") { servers = argument; answer = null }
      else answer = await adapters.executeDelivery({ run_id: "r", artifact_id: "a", target: argument })
    } catch (error) { answer = ["threw"] }
    const bindings = request ? store.bindingsOf(request).map((binding) => [binding.integration, binding.account, binding.state, binding.delivery_state, binding.conversation ?? null, binding.delivery_ref ?? null, binding.native_ids]) : []
    delivery = bindings.map((binding) => binding[5]).find(Boolean) ?? delivery
    if (answer && answer.outbox_ref) answer.outbox_ref = "<outbox>"
    told.push([step, answer, bindings, log.splice(0)])
  }
  store.close()
  answers.push({ told, codes })
}
if (!masking) process.stdout.write(JSON.stringify(answers))
