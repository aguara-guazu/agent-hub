// Stands in for Claude Code in a turn: it calls the team tool it is given and records what it got.
// The test writes it as `claude`, after the line that names `node`, or as the script of its npm
// package. Asked for its models it is `engine.mjs`, and for what a member of a team needs,
// `worker.mjs`.
import { spawn } from "node:child_process"
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { createInterface } from "node:readline"
import { pathToFileURL } from "node:url"

const args = process.argv.slice(2)
if (args.includes("--input-format") || !args.includes("--print")) {
  const member = !args.includes("--input-format") || args.includes("--session-id") || args.includes("--resume")
  const other = member ? process.env.FAKE_WORKER : process.env.FAKE_ENGINE
  if (!other) process.exit(1)
  process.argv.splice(2, 0, "claude")
  await import(pathToFileURL(other).href)
  await new Promise(() => {})
}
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

/** Plans and launches a team of one, and closes it. */
async function formed(call) {
  const catalog = await call({ operation: "catalog" })
  const member = { worktree_name: "review", cli: "claude_code", model: modelOf(catalog), role: "Reviewer", task: "Revisar", prompt: "Revisá el repositorio" }
  const prepared = await call({ operation: "prepare", input: { objective: "Revisar", members: [member] } })
  const plan = read(prepared)
  const asked = { plan_id: plan?.plan_id ?? plan?.id ?? absent, digest: plan?.digest ?? "" }
  const launched = await call({ operation: "launch", input: asked })
  const listed = await call({ operation: "list" })
  const closed = await call({ operation: "close", input: { ...asked, reason: "Listo" } })
  return [catalog, prepared, launched, listed, closed]
}

const read = (result) => {
  try {
    return JSON.parse(result.content[0].text)
  } catch {
    return undefined
  }
}

/** The first model the catalog offers for Claude Code. */
function modelOf(catalog) {
  return read(catalog)?.models?.find((model) => model.cli === "claude_code")?.id ?? "none"
}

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
  if (prompt.includes("EQUIPO")) answers.push(...(await formed(call)))
  else for (const asked of probes) answers.push(await call(asked))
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
