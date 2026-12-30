// A synthetic client that speaks the three persistent protocols. What it receives is appended to
// $CLI_LOG; the words of each prompt choose what it answers.
const { createInterface } = require("node:readline")
const { appendFileSync } = require("node:fs")

const argv = process.argv.slice(2)
const format = process.env.CLI_FORMAT || (argv.includes("app-server") ? "codex" : argv.includes("stream-json") ? "antigravity" : "acp")
const record = (entry) => process.env.CLI_LOG && appendFileSync(process.env.CLI_LOG, `${JSON.stringify(entry)}\n`)
const send = (packet) => process.stdout.write(`${JSON.stringify(packet)}\n`)
record({ argv, chat: process.env.AGENTHUB_CHAT_SESSION ?? null })

let turns = 0
let waiting

const acpUpdate = (sessionId, update) => send({ method: "session/update", params: { sessionId, update } })
const acp = (packet) => {
  if (packet.method === "initialize") return send({ id: packet.id, result: { agentCapabilities: { loadSession: !process.env.NO_LOAD } } })
  if (packet.method === "session/new") return send({ id: packet.id, result: process.env.NO_SESSION ? {} : { sessionId: "native-session" } })
  if (packet.method === "session/load") return send({ id: packet.id, result: {} })
  if (packet.method === "_kiro/usage" || packet.method?.startsWith("_kiro")) return send({ id: packet.id, error: { code: -32601, message: "none" } })
  if (packet.method === "session/prompt") {
    const text = packet.params.prompt[0].text
    const sessionId = packet.params.sessionId
    if (text.includes("crash")) return process.exit(2)
    if (text.includes("garbage")) return process.stdout.write("not json\n")
    if (text.includes("fails")) return send({ id: packet.id, error: { code: -1, message: "turn refused" } })
    if (text.includes("silent-error")) return send({ id: packet.id, error: { code: -1 } })
    if (text.includes("permission")) {
      waiting = packet
      const session = text.includes("foreign") ? "foreign" : sessionId
      return send({ jsonrpc: "2.0", id: 900, method: "session/request_permission", params: { sessionId: session, toolCall: text.includes("untitled") ? undefined : { title: "Write file" }, options: [{ optionId: "once", kind: "allow_once", name: "Once" }, { optionId: "never", kind: "reject_once", name: "Never" }] } })
    }
    if (text.includes("unknown-method")) {
      waiting = packet
      return send({ jsonrpc: "2.0", id: 901, method: "fs/read_text_file", params: { sessionId } })
    }
    if (text.includes("hold")) {
      waiting = packet
      return acpUpdate(sessionId, { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "holding" } })
    }
    if (!process.env.QUIET) process.stderr.write("warned\n")
    send({ method: "_kiro/error/rate_limit", params: { sessionId } })
    acpUpdate("foreign", { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "FOREIGN" } })
    acpUpdate(sessionId, { sessionUpdate: "agent_message_chunk", content: { type: "text", text: `turn ${++turns}` } })
    acpUpdate(sessionId, { sessionUpdate: "agent_message_chunk", content: { type: "image" } })
    acpUpdate(sessionId, { sessionUpdate: "tool_call", title: "Read" })
    send({ method: "session/notification", params: { sessionId, update: { sessionUpdate: "tool_call" } } })
    acpUpdate(sessionId, { sessionUpdate: "session_info_update", _meta: { kiro: process.env.QUIET ? { kind: "turn_completion", turnId: `t${turns}`, promptTurnSummaries: [{ unit: "credit", unitPlural: "credits", usage: 0.5 }] } : { turn: turns } } })
    const stopReason = text.includes("refuse") ? "refusal" : "end_turn"
    return setTimeout(() => send({ id: packet.id, result: { stopReason, sessionId, turns, meta: packet.params._meta ?? null } }), 10)
  }
  if (packet.method === "session/cancel") return waiting && send({ id: waiting.id, result: { stopReason: "cancelled" } })
  if (packet.method && packet.id !== undefined) return send({ id: packet.id, error: { code: -32601, message: "none" } })
  if (packet.id === 900 || packet.id === 901) return send({ id: waiting.id, result: { stopReason: "end_turn", answered: packet.result ?? packet.error } })
}

const codexDone = (turn, status, extra) => send({ method: "turn/completed", params: { threadId: "codex-native", turn: { ...turn, status, ...extra } } })
const delta = (text, threadId = "codex-native") => send({ method: "item/agentMessage/delta", params: { threadId, delta: text } })
const codex = (packet) => {
  if (packet.method === "initialize") return send({ id: packet.id, result: { userAgent: "fixture" } })
  if (packet.method === "thread/start" || packet.method === "thread/resume") return send({ id: packet.id, result: { thread: { id: process.env.NO_SESSION ? "" : "codex-native" } } })
  if (packet.method === "turn/interrupt") {
    send({ id: packet.id, result: {} })
    return codexDone(waiting, "interrupted")
  }
  if (packet.method === "turn/start") {
    const text = packet.params.input[0].text
    if (text.includes("crash")) return process.exit(3)
    if (text.includes("rejected")) return send({ id: packet.id, error: { message: "no turn" } })
    const turn = { id: `turn-${++turns}`, status: "inProgress" }
    send({ id: packet.id, result: { turn } })
    send({ method: "turn/started", params: { threadId: "codex-native", turn } })
    delta("FOREIGN", "foreign")
    delta(`turn ${turns}`)
    waiting = turn
    for (const item of [{ type: "commandExecution", command: "ls" }, { type: "mcpToolCall", tool: "search" }, { type: "fileChange" }, { type: "reasoning" }])
      send({ method: "item/started", params: { threadId: "codex-native", item } })
    const thread = text.includes("foreign") ? "foreign" : "codex-native"
    if (text.includes("command")) return send({ id: 900, method: "item/commandExecution/requestApproval", params: { threadId: thread, command: "rm x", reason: "cleanup", cwd: "/synthetic", turnId: turn.id } })
    if (text.includes("patch")) return send({ id: 900, method: "item/fileChange/requestApproval", params: { threadId: thread, turnId: turn.id } })
    if (text.includes("elicit")) {
      const kind = text.split(" ")[1]
      return send({ id: 900, method: "mcpServer/elicitation/request", params: {
        threadId: kind === "foreign" ? "foreign" : "codex-native",
        turnId: { older: "older", empty: "", number: 0, absent: undefined }[kind] === undefined && kind !== "absent" ? turn.id : { older: "older", empty: "", number: 0 }[kind],
        serverName: "hub", mode: kind === "url" ? "url" : "form", message: "Allow tool?",
        requestedSchema: { type: "object", properties: kind === "fields" ? { secret: { type: "string" } } : {}, required: kind === "required" ? ["x"] : [] },
      } })
    }
    if (text.includes("unsupported")) return send({ id: 900, method: "item/tool/requestUserInput", params: { threadId: "codex-native" } })
    if (text.includes("hold")) return
    if (text.includes("broken")) return codexDone(turn, "failed", { error: { message: "model failed" } })
    if (text.includes("unexplained")) return codexDone(turn, "failed")
    codexDone({ id: "other" }, "completed")
    return codexDone(turn, "completed")
  }
  if (packet.method && packet.id !== undefined) return send({ id: packet.id, error: { code: -32601, message: "none" } })
  if (packet.id === 900) {
    delta(JSON.stringify(packet.result ?? packet.error))
    return codexDone(waiting, "completed")
  }
}

const antigravity = (packet) => {
  const text = packet.message.content
  if (text.includes("crash")) return process.exit(4)
  if (text.includes("hold")) return send({ event: "step_update", step_update: { text_delta: "holding" } })
  send({ event: "step_update", step_update: { text_delta: `turn ${++turns}` } })
  send({ event: "step_update", step_update: {} })
  const conversation_id = text.includes("moved") ? "another" : "agy-session"
  const status = text.includes("waiting") || text.includes("explained") ? "WAITING" : "SUCCESS"
  send({ event: "result", result: { conversation_id, status, num_turns: turns, ...(text.includes("explained") ? { error: "sign in first" } : {}) } })
}

if (format === "antigravity") {
  process.on("SIGINT", () => {
    record({ signal: "SIGINT" })
    send({ event: "result", result: { conversation_id: "agy-session", status: "CANCELLED" } })
  })
  send({ event: "init", ...(process.env.NO_SESSION ? {} : { conversation_id: "agy-session" }) })
}
createInterface({ input: process.stdin }).on("line", (line) => {
  const packet = JSON.parse(line)
  record(packet)
  ;({ acp, codex, antigravity })[format](packet)
}).on("close", () => process.exit(0))
