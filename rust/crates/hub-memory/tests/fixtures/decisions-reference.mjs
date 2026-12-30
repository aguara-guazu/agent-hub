// Runs the steps of argv[3] with the decisions of 1.0.3 over the folder of argv[2]; prints every answer and the final tables.
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { Vault } = await load("config.js")
const { GoogleAuth } = await load("connectors/google-auth.js")
const { GmailSelfSender, composeSelfMessage } = await load("connectors/gmail-send.js")
const { markdownToEmailHtml, renderSelfEmail } = await load("connectors/email-html.js")
const decisions = await load("decisions/index.js")
const { DecisionStore, DecisionService, DecisionError, MemoryExclusionSink, parseReply, extractNewText, normalizeCode, deriveCode, verifyGmailReply, verifySlackReply, deliverDecisionByGmail, pollGmailReplies, renderDecisionFooter } = decisions
const { gmailEvidence } = await load("decisions/gmail-replies.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
const vault = new Vault(directory)
let now = 0, says = [], sinkFails = false, mirrorFails = false, authority = {}
const asked = [], published = []
const fetcher = async (url, init = {}) => {
  asked.push({ method: init.method ?? "GET", url: String(url), login: init.headers?.authorization ?? init.headers?.Authorization ?? null, body: init.body ? JSON.parse(init.body) : null })
  const answer = says.shift()
  if (!answer) throw new Error("no answer")
  return new Response(JSON.stringify(answer.body ?? null), { status: answer.status })
}
const google = new GoogleAuth(vault, "http://127.0.0.1:4100/api/memory/google/callback", fetcher)
const sender = new GmailSelfSender(google, fetcher)
const sink = new MemoryExclusionSink(db)
const open = () => new DecisionStore(join(directory, "decisions.sqlite"), {
  key: Buffer.alloc(32, 7),
  now: () => new Date(now),
  exclusions: { add: async (entries) => { if (sinkFails) throw new DecisionError("sink_failed"); await sink.add(entries) } },
  publicState: { set: async (entry) => { if (mirrorFails) throw new Error("mirror"); published.push(entry) } },
  validateEffect: (_kind, effect) => { if (effect?.invalid) throw new DecisionError("invalid_effect") },
})
let store = open()
const service = () => new DecisionService(store, async ({ run_id }) => { if (authority[run_id] === "throw") throw new Error("reader"); return authority[run_id] ?? "unknown" })
const gated = (outcome) => outcome.gated ? { gated: true } : { value: outcome.value }

const answers = []
/** "@3.request_id" is that field of the answer of step 3; "{@3}" interpolates it in a text. */
const fill = (value) => {
  if (typeof value === "string" && value.startsWith("@")) return value.slice(1).split(".").reduce((found, key) => found?.[key], answers)
  if (typeof value === "string") return value.replace(/\{(@[^}]+)\}/g, (_, reference) => fill(reference))
  if (Array.isArray(value)) return value.map(fill)
  if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, fill(item)]))
  return value
}
const reply = ({ text, ...input }) => ({ ...input, parsed: parseReply(text) })
const sorted = (rows) => rows.sort((a, b) => `${a.run_id} ${a.ordinal}`.localeCompare(`${b.run_id} ${b.ordinal}`))
const run = {
  flush_sorted: async () => { await store.flushMirror(); return sorted(published.splice(0)) },
  base64: (text) => ({ raw: Buffer.from(text, "utf8").toString("base64url") }),
  clock: (at) => { now = Date.parse(at); return null },
  connector: (id, scope) => { vault.save(id, { access_token: `access-${id}`, refresh_token: "refresh", expires_at: 4102444800000, scope }); return null },
  web: (list) => { says = list; return null },
  sink: (fails) => { sinkFails = fails; return null },
  mirror: (fails) => { mirrorFails = fails; return null },
  authority: (map) => { authority = map; return null },
  reopen: () => { store.close(); store = open(); return null },
  prepare: (input) => store.prepareDecision(input),
  public: (id) => store.publicRequest(id),
  code: (id) => store.codeFor(id),
  authority_of: (id) => store.authorityOf(id),
  approved: (id) => store.getApprovedItems(id),
  follow_ups: (id) => store.getFollowUps(id),
  claim_follow_up: (...args) => store.claimFollowUp(...args),
  of_run: (id) => store.requestsOfRun(id),
  revise: (id, ordinal, effect, expires) => store.reviseRequest(id, ordinal, effect, expires ?? undefined),
  revoke: (id) => { store.revokeRequest(id); return null },
  revoke_all: () => store.revokeAll(),
  expire_due: () => store.expireDue(),
  reserve: (input) => store.reserveDelivery(input),
  begin: (id) => store.beginSend(id),
  native: async (id, receipt) => { await store.recordNative(id, receipt); return null },
  uncertain: (id) => { store.markDeliveryUncertain(id); return null },
  failed: (id) => { store.markDeliveryFailed(id); return null },
  reconcile: async (id, native) => { await store.reconcileDelivery(id, native ? { found: true, native } : { found: false }); return null },
  bindings: (id) => store.bindingsOf(id),
  open_bindings: (integration) => store.openBindings(integration),
  excluded: (entry) => store.isExcluded(entry),
  reply: (input) => store.consumeReply(reply(input)),
  owner: (input) => store.consumeOwner(input),
  repropose: (id, expires) => store.reproposeRequest(id, expires),
  awaiting: () => store.awaitingReply(),
  carryover: (since, limit) => store.carryoverItems(since, limit),
  close_uncertain: (id, integration) => store.closeUncertainDeliveries(id, integration),
  item_effect: (id, ordinal) => store.itemEffect(id, ordinal) ?? null,
  intent: (id) => store.intent(id) ?? null,
  pending_intents: () => store.pendingIntents(),
  claim: (id, generation) => store.claimIntent(id, generation),
  dispatch: (id, generation) => store.markDispatching(id, generation),
  release: (id, generation, code, state) => { store.releaseIntent(id, generation, code, state); return null },
  complete: (id, generation, receipt) => store.completeIntent(id, generation, receipt),
  recover: () => store.recover(),
  resync: () => { store.resyncMirror(); return null },
  flush: async () => { await store.flushMirror(); return published.splice(0) },
  live: (id) => service().live(id),
  service_prepare: async (input) => gated(await service().prepareDecision(input)),
  service_reply: async (input) => gated(await service().processReply(reply(input))),
  service_owner: async (id, input) => gated(await service().processOwner(id, input)),
  service_claim: async (id, generation) => gated(await service().claimForDispatch(id, generation)),
  service_follow_up: async (...args) => gated(await service().claimFollowUp(...args)),
  dispatchable: () => service().dispatchable(),
  parse: (text) => parseReply(text),
  extract: (text) => extractNewText(text),
  normalize: (text) => normalizeCode(text),
  derive: (owner, request, revision, salt) => deriveCode(Buffer.alloc(32, 7), owner, request, revision, salt),
  verify_gmail: (evidence, binding) => verifyGmailReply(evidence, binding),
  verify_slack: (evidence, binding) => verifySlackReply(evidence, binding),
  evidence: (message) => gmailEvidence(message),
  html: (markdown) => markdownToEmailHtml(markdown),
  email: (input) => renderSelfEmail(input),
  footer: (id) => renderDecisionFooter(store.publicRequest(id), store.codeFor(id)),
  compose: (account, message) => composeSelfMessage(account, message).replace(/hub-alt_[0-9a-f]{24}/g, "hub-alt_fixed"),
  status: (connector) => sender.status(connector),
  send: (connector, message, expected) => sender.send(connector, message, expected ?? undefined),
  deliver: (input, messageId) => deliverDecisionByGmail({ store, sender, ...(messageId ? { messageId: () => messageId } : {}) }, input),
  poll: (connector) => pollGmailReplies({ store, service: service(), google, connectorId: connector, fetcher }),
  asked: () => asked.splice(0),
}
for (const [name, ...args] of JSON.parse(readFileSync(steps, "utf8"))) {
  try {
    answers.push((await run[name](...fill(args))) ?? null)
  } catch (error) {
    if (process.env.EXPLAIN) console.error(name, error)
    answers.push({ refused: error instanceof DecisionError ? error.code : "other" })
  }
}
const exclusions = await db.query("SELECT integration, account, kind, native_id FROM decision_exclusions ORDER BY integration, account, kind, native_id")
store.close()
const own = new DatabaseSync(join(directory, "decisions.sqlite"), { readOnly: true })
const tables = {}
for (const table of ["meta", "decision_requests", "channel_bindings", "decision_items", "outbox", "inbound", "follow_ups", "delivery_releases", "follow_up_claims", "reply_failures", "grants", "action_intents"]) {
  tables[table] = own.prepare(`SELECT * FROM ${table} ORDER BY rowid`).all()
}
tables.decision_exclusions = exclusions
own.close()
await db.close()
process.stdout.write(JSON.stringify({ answers, tables }))
