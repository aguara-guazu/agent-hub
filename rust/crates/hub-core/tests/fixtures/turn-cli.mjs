// Stands in for Claude Code in a turn: it calls the team tool it is given and records what it got.
// The test writes it as `claude`, after the line that names `node`, or as the script of its npm
// package.
import { spawn } from "node:child_process"
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { createInterface } from "node:readline"

const args = process.argv.slice(2)
if (!args.includes("--print")) process.exit(1)
const value = (name) => (args.includes(name) ? args[args.indexOf(name) + 1] : undefined)
let prompt = ""
for await (const chunk of process.stdin) prompt += chunk

const answer = (output) => console.log(JSON.stringify({ type: "result", subtype: "success", session_id: "s1", usage: { input_tokens: 3, output_tokens: 6 }, structured_output: output }))

/** Status, body and caching of the route with a key, as another process would ask it. */
async function asked({ url, token }) {
  const response = await fetch(url, { method: "POST", headers: { authorization: `Bearer ${token}`, "content-type": "application/json" }, body: JSON.stringify({ operation: "list" }) })
  return [response.status, await response.text(), response.headers.get("cache-control")]
}

const absent = "00000000-0000-4000-8000-000000000009"
const probes = [
  { operation: "list" },
  { operation: "status", input: { plan_id: absent } },
  { operation: "status" },
  { operation: "boss" },
]

/** What the team server of the turn lists and answers. */
async function team(server) {
  const child = spawn(server.command, server.args, { env: { ...process.env, ...server.env }, stdio: ["pipe", "pipe", "inherit"] })
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  let id = 0
  const request = async (method, params) => {
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id: ++id, method, params })}\n`)
    const { value: line } = await lines.next()
    return JSON.parse(line).result
  }
  await request("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "stand-in", version: "1" } })
  child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" })}\n`)
  const tools = (await request("tools/list", {})).tools
  const call = (asked) => request("tools/call", { name: "team", arguments: asked })
  const answers = []
  for (const asked of probes) answers.push(await call(asked))
  child.stdin.end()
  await new Promise((done) => child.on("close", done))
  return { tools, answers }
}

if (prompt.includes("PRUEBA")) {
  const home = process.env.HOME
  const kept = join(home, "kept.json")
  const told = { allowed: (value("--allowedTools") ?? "").split(",").sort(), earlier: null, team: null }
  if (existsSync(kept)) told.earlier = await asked(JSON.parse(readFileSync(kept, "utf8")))
  const config = value("--mcp-config")
  if (config) {
    const server = JSON.parse(config).mcpServers.resident_team
    const grant = JSON.parse(readFileSync(server.args[server.args.indexOf("--grant-file") + 1], "utf8"))
    const key = { url: grant.AGENTHUB_RESIDENT_TEAM_URL, token: grant.AGENTHUB_RESIDENT_TEAM_TOKEN }
    writeFileSync(kept, JSON.stringify(key))
    told.team = { guidance: prompt.split("\n\n")[0], route: new URL(key.url).pathname, token: key.token.length, now: await asked(key), ...(await team(server)) }
  }
  appendFileSync(join(home, "told"), `${JSON.stringify(told)}\n`)
}
answer(args.join(" ").includes('"summary"') ? { summary: "Ordenado", criteria: ["Uno"], missing: [], citations: [], delegate: [] } : { reply: "Todo en orden" })
