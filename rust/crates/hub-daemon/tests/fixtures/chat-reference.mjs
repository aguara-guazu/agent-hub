// The hooks and broker client of 1.0.2 against a synthetic local broker. With `serve` it is only
// the broker; otherwise it runs every case itself and prints the cases with what it observed.
import { createServer } from "node:http"
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/${file}`).href)

const session = { id: "s1", label: "Synthetic" }
const channel = { kind: "git", id: "c1", path: "/synthetic/repo" }
const answers = {
  nickname: { body: { session: { ...session, needs_nickname: true }, channel, pending: [] } },
  plain: { body: { session, channel, pending: [] } },
  virtual: { body: { session, channel: { kind: "virtual", id: "c2", path: "/synthetic/folder" }, pending: [] } },
  team: { body: { session, channel, pending: [{ message_id: "m1" }], team: { scope: "linked", leader_id: "L", guidance_version: 3, guidance: "Guidance text.", linked_team: { master_leader_id: "M" } } } },
  many: { body: { session, channel, pending: Array.from({ length: 12 }, (_, i) => (i ? { message_id: `m${i}` } : {})) } },
  empty: { body: {} },
  delivery: { body: { context: "Delivery text", messages: [1] } },
  closed: { body: { closed: true } },
  rejected: { status: 409, body: { code: "other" } },
  disabled: { status: 409, body: { code: "module_disabled" } },
  down: { status: 500, body: {} },
  gone: { status: 404, body: {} },
}

const cases = []
const add = (answer, kind, raw, options = {}) => {
  const id = `${answer}:${cases.length}`
  cases.push({ id, kind, raw: { session_id: id, cwd: "/synthetic/repo", ...raw }, override: options.override ?? null, env: options.env ?? {}, snapshot: options.snapshot ?? "full" })
}
const events = ["SessionStart", "UserPromptSubmit", "Stop", "PreToolUse", "PostToolUse", "PostModelSwitch"]
for (const answer of ["nickname", "plain", "virtual", "team", "many", "empty", "rejected", "disabled", "down"])
  for (const event of events) add(answer, "claude_code", { hook_event_name: event, model: "model-a", to_model: "model-b", source: "startup" })
for (const answer of ["nickname", "plain", "rejected"])
  for (const event of ["PreInvocation", "BeforeAgent", "PreToolUse", "Stop"]) add(answer, "antigravity", { hook_event_name: event })
add("plain", "antigravity", { fullyIdle: true }, { override: "Stop" })
for (const answer of ["plain", "down"])
  for (const event of ["SessionStart", "UserPromptSubmit", "PostCompact", "Stop"]) {
    add(answer, "kiro", { hook_event_name: event })
    add(answer, "kiro", { hook_event_name: event }, { env: { AGENTHUB_CHAT_SESSION: "1" } })
  }
const tui = { AGENTHUB_TUI_SESSION: "tui:1", AGENTHUB_TUI_AGENT: "agent-1" }
for (const event of ["SessionStart", "UserPromptSubmit", "Stop"]) add("plain", "codex_cli", { hook_event_name: event }, { env: tui })
add("plain", "antigravity", { hook_event_name: "PreInvocation" }, { env: tui })
add("plain", "claude_code", { hook_event_name: "SessionStart" }, { env: { AGENTHUB_RESIDENT_TURN: "1" } })
add("plain", "claude_code", { hook_event_name: "SessionStart" }, { env: { ORCA_WORKTREE_ID: "folder:00000000-0000-0000-0000-000000000000" } })
add("plain", "claude_code", { hook_event_name: "SessionStart" }, { snapshot: "quiet" })
add("plain", "claude_code", { hook_event_name: "UserPromptSubmit" }, { snapshot: "unordered" })
add("plain", "claude_code", { hook_event_name: "SessionStart" }, { snapshot: "closed" })
add("plain", "claude_code", { hook_event_name: "SessionStart", session_id: "" })
add("plain", "claude_code", { hook_event_name: "SessionStart", session_id: null, sessionID: "plain:alias", cwd: null, workspacePaths: ["/synthetic/other"] })
for (const answer of ["delivery", "closed", "gone"]) add(answer, "claude_code", { hook_event_name: "Watch" })

const tools = [{ name: "chat_join" }, { name: "usage_status" }]
const snapshots = {
  full: { servers: [{ tools }] },
  quiet: { servers: [{ tools: [{ name: "other" }] }] },
  unordered: { servers: [{ tools }], agent_hub_priority: false },
  closed: { servers: [] },
}

let log = []
const server = createServer(async (request, response) => {
  let text = ""
  for await (const chunk of request) text += chunk
  if (request.url === "/__log") {
    response.end(JSON.stringify(log))
    log = []
    return
  }
  const body = JSON.parse(text)
  const { at, ...rest } = body
  log.push({ url: request.url, authorization: request.headers.authorization, body: rest, at: typeof at })
  const answer = answers[String(body.native_id).split(":")[0]] ?? answers.plain
  response.writeHead(answer.status ?? 200, { "content-type": "application/json" }).end(JSON.stringify(answer.body))
})
await new Promise((done) => server.listen(0, "127.0.0.1", done))
const origin = `http://127.0.0.1:${server.address().port}`

if (process.argv[2] === "serve") {
  process.stdout.write(`${origin}\n`)
  process.stdin.on("end", () => process.exit(0)).resume()
} else {
  const { DaemonState } = await dist("state.js")
  const { localChatHook } = await dist("local-chat-hook.js")
  const { NativeChatClient } = await dist("local-chat-client.js")
  const state = new DaemonState(process.env.STATE)
  state.saveCredentials({ controlPlaneUrl: `${origin}/base?q=1`, machineId: "m", userEmail: "synthetic@example.invalid", token: "synthetic-token" })
  const owned = ["AGENTHUB_RESIDENT_TURN", "AGENTHUB_TUI_SESSION", "AGENTHUB_TUI_AGENT", "AGENTHUB_CHAT_SESSION", "AGENTHUB_FLEET_SESSION", "ORCA_WORKTREE_ID"]
  const results = []
  for (const item of cases) {
    for (const name of owned) delete process.env[name]
    Object.assign(process.env, item.env)
    state.saveSnapshot({ agent_instance_id: "agent-1", ...snapshots[item.snapshot] })
    const reply = await localChatHook(state, "agent-1", item.kind, item.raw, item.override ?? undefined, "2026-01-01T00:00:00.000Z")
    results.push({ reply, log: log.splice(0) })
  }
  for (const name of owned) delete process.env[name]

  state.saveSnapshot({ agent_instance_id: "agent-1", ...snapshots.full })
  const client = new NativeChatClient(state, "agent-1", "delivery:client", "/synthetic/repo", "acp_prompt")
  const delivered = []
  const controller = new AbortController()
  await client.listen(async (text) => { delivered.push(text); controller.abort() }, controller.signal)
  const refused = async (native) => new NativeChatClient(state, "agent-1", native, "/synthetic/repo", "tui_prompt").send("Stop").catch((error) => error.message)
  const observed = {
    key: client.key,
    contexts: ["full", "reminder", "none"].map((form) => client.context(form)),
    order: client.priorityOrder(),
    delivered,
    errors: [await refused("rejected:client"), await refused("gone:client")],
    log: log.splice(0),
  }
  // The output exceeds the pipe buffer: exit only once it is flushed.
  process.stdout.write(JSON.stringify({ cases, snapshots, results, client: observed }), () => process.exit(0))
}
