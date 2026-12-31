// What a team wants of Claude Code, Codex and Kiro. It answers its protocol by itself and does the
// rest when it is told to: a file of FAKE_DIR named as its folder has one order in each line. Beside
// it, it notes how it was started and what it is told.
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs"
import { basename, join } from "node:path"
import { createInterface } from "node:readline"

const [program, ...args] = process.argv.slice(2)
const folder = process.env.FAKE_DIR
const read = (name, usual) => existsSync(join(folder, name)) ? readFileSync(join(folder, name), "utf8") : usual
const has = (...words) => words.every((word, at) => args[at] === word)
const answer = (text, code = 0) => { process.stdout.write(`${text}\n`); process.exit(code) }
const settings = JSON.parse(read("settings.json", "{}"))

if (args.includes("--version")) answer(settings.versions?.[program] ?? { claude: "2.1.300 (Claude Code)", codex: "codex-cli 0.150.0", "kiro-cli": "kiro-cli 2.10.0" }[program])
if (args.includes("--help")) answer((settings.help?.[program] ?? {
  claude: "--print --input-format --output-format --verbose --dangerously-skip-permissions --model --session-id --resume --fork-session --continue --effort",
  codex: "--listen stdio exec resume app-server",
  "kiro-cli": "--agent-engine --model --trust-all-tools --effort --resume",
}[program]).split(" ").map(word => `  ${word}  something`).join("\n"))
if (has("app-server", "generate-json-schema")) {
  mkdirSync(args[3], { recursive: true })
  writeFileSync(join(args[3], "Request.json"), JSON.stringify({ oneOf: ["thread/start", "thread/resume", "thread/fork", "turn/start"].map(method => ({ properties: { method: { enum: [method] } } })) }))
  answer("done")
}
if (has("auth", "status")) answer(JSON.stringify({ loggedIn: settings.signed_in !== false, authMethod: "claude.ai" }), settings.signed_in === false ? 1 : 0)

const own = basename(process.cwd())
const note = value => appendFileSync(join(folder, `${own}.log`), `${JSON.stringify(value)}\n`)
// 1.0.3 takes away from Kiro the mark that it is of the fleet, which it had just given to it.
const inherited = Object.keys(process.env).filter(name => /^(AGENTHUB_(?!FLEET_SESSION$)|ORCA_|GIT_|CLAUDE|CODEX|ELECTRON)/.test(name)).sort()
note({ started: program, args, folder: process.cwd(), inherited })
const begun = Number(read(`${program}.begun`, "0"))
writeFileSync(join(folder, `${program}.begun`), String(begun + 1))
const how = settings.launches?.[program]?.[begun] ?? "well"
if (how === "refuses") { process.stderr.write("something is wrong\n"); process.exit(3) }

const say = value => process.stdout.write(`${JSON.stringify(value)}\n`)
const reply = (packet, result) => say({ id: packet.id, result })
const after = name => args[args.indexOf(name) + 1]
let conversation = args.includes("--resume") ? after("--resume") : after("--session-id")
let turn, turns = 0, prompt, options
const offers = () => [["model", options.model, [options.model, "sol", "luna"]], ["effortLevel", options.effortLevel, ["low", "high"]], ["autopilot", options.autopilot, ["on", "off"]]]
  .map(([id, currentValue, values]) => ({ id, currentValue, options: values.map(value => ({ value, name: value })) }))

const hears = {
  claude(packet) {
    if (packet.type !== "user") return
    say({ type: "system", subtype: "init", session_id: conversation })
  },
  codex(packet) {
    if (packet.method === "initialize") reply(packet, {})
    if (packet.method === "thread/start") conversation = `thread-${own}-${begun}`
    if (packet.method === "thread/resume") conversation = packet.params.threadId
    if (/^thread\/(start|resume)$/.test(packet.method)) reply(packet, { thread: { id: conversation } })
    if (packet.method === "turn/start") {
      turn = `turn-${++turns}`
      reply(packet, { turn: { id: turn, status: "inProgress" } })
    }
    if (packet.method === "turn/steer") reply(packet, { turnId: turn })
    if (packet.method === "turn/interrupt") reply(packet, {})
  },
  "kiro-cli"(packet) {
    if (packet.method === "initialize") reply(packet, { agentCapabilities: { loadSession: true } })
    if (packet.method === "session/new" || packet.method === "session/load") {
      if (how === "signed_out") return say({ id: packet.id, error: { code: -32000, message: "Authentication required" } })
      conversation = packet.params.sessionId ?? `sess_${own}-${begun}`
      options = { model: "auto", effortLevel: "low", autopilot: "on" }
      reply(packet, { sessionId: conversation, configOptions: offers() })
    }
    if (packet.method === "session/set_config_option") {
      options[packet.params.configId] = packet.params.value
      reply(packet, { configOptions: offers() })
    }
    if (packet.method === "session/prompt") prompt = packet
    if (packet.method === "session/cancel") say({ id: prompt.id, result: { stopReason: "cancelled" } })
  },
}[program]

const does = {
  claude: {
    ends: () => say({ type: "result", subtype: "success", is_error: false, session_id: conversation }),
    fails: () => say({ type: "result", subtype: "error_during_execution", is_error: true, session_id: conversation }),
    signed_out: () => {
      say({ type: "assistant", session_id: conversation, error: "authentication_failed", message: { id: "m", content: [] } })
      say({ type: "result", subtype: "error_during_execution", is_error: true, session_id: conversation })
    },
    asks: (id, questions) => say({ type: "control_request", request_id: id, request: { subtype: "can_use_tool", tool_name: "AskUserQuestion", input: { questions } } }),
    says: text => say({ type: "assistant", session_id: conversation, message: { id: text, content: [{ type: "text", text }] } }),
  },
  codex: {
    ends: () => say({ method: "turn/completed", params: { threadId: conversation, turn: { id: turn, status: "completed" } } }),
    fails: () => say({ method: "turn/completed", params: { threadId: conversation, turn: { id: turn, status: "failed", error: {} } } }),
    interrupted: () => say({ method: "turn/completed", params: { threadId: conversation, turn: { id: turn, status: "interrupted" } } }),
    exhausts: () => say({ method: "turn/completed", params: { threadId: conversation, turn: { id: turn, status: "failed", error: { codexErrorInfo: "usageLimitExceeded" } } } }),
    asks: (id, questions) => say({ id, method: "item/tool/requestUserInput", params: { threadId: conversation, turnId: turn, questions } }),
    says: text => say({ method: "item/completed", params: { threadId: conversation, turnId: turn, item: { id: text, type: "agentMessage", text } } }),
  },
  "kiro-cli": {
    ends: () => say({ id: prompt.id, result: { stopReason: "end_turn" } }),
    fails: () => say({ id: prompt.id, error: { code: -32603, message: "Internal error" } }),
    signed_out: () => say({ id: prompt.id, error: { code: -32000, message: "Authentication required" } }),
    says: text => say({ method: "session/update", params: { sessionId: conversation, update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text } } } }),
    uses: (seq, credits, context) => say({ method: "session/update", params: { sessionId: conversation, update: { sessionUpdate: "session_info_update", _meta: { kiro: { usage: { credits, contextUsagePercentage: context }, seq } } } } }),
  },
}[program]
does.exits = code => process.exit(code)
// From then on each turn ends as it begins.
let obeys = false
does.obeys = () => { obeys = true; does.ends() }

process.on("SIGTERM", () => { note({ asked: "SIGTERM" }); process.exit(0) })
// What it does before it is asked for something would be of no turn.
let works = false
createInterface({ input: process.stdin }).on("line", line => {
  const packet = JSON.parse(line)
  note({ heard: packet })
  hears(packet)
  const begins = packet.type === "user" || ["turn/start", "session/prompt"].includes(packet.method)
  works ||= begins
  if (begins && obeys) does.ends()
})
// An order can come before this one is ready to look for it.
let done = Number(read(`${own}.done`, "0"))
setInterval(() => {
  const orders = read(`${own}.orders`, "").split("\n").slice(0, -1)
  for (const [name, ...rest] of orders.slice(done).map(line => JSON.parse(line))) {
    if (!works && name !== "exits") return
    done += 1
    writeFileSync(join(folder, `${own}.done`), String(done))
    does[name](...rest)
  }
}, 10)
