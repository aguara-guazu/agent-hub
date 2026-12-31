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

/** Tells the test that the turn waits for it, and waits for its answer. */
async function gate(name) {
  writeFileSync(join(process.env.HOME, name), "")
  const answered = join(process.env.HOME, `${name}.done`)
  for (let tries = 0; tries < 200 && !existsSync(answered); tries++) await new Promise((done) => setTimeout(done, 100))
}

/**
 * Plans a team of each kind of member, launches it and closes it. It also asks to launch what it
 * may not: a plan already launched, the one of another project and, in a turn of its own, one with
 * the agents off.
 */
async function formed(call) {
  const catalog = await call({ operation: "catalog" })
  const member = (cli, name) => ({ worktree_name: name, cli, model: modelOf(catalog, cli), role: "Reviewer", task: "Revisar", prompt: "Revisá el repositorio" })
  const prepare = (members) => call({ operation: "prepare", input: { objective: "Revisar", members } })
  const of = (result) => ({ plan_id: read(result)?.plan_id ?? read(result)?.id ?? absent, digest: read(result)?.digest ?? "" })
  const launch = (plan) => call({ operation: "launch", input: plan })
  const foreign = join(process.env.HOME, "foreign.json")
  const kept = join(process.env.HOME, "later.json")
  if (prompt.includes("REVISAR")) return [await call({ operation: "list" })]
  if (prompt.includes("APAGAR")) {
    await gate("off")
    return [await launch(JSON.parse(readFileSync(kept, "utf8")))]
  }
  if (prompt.includes("AJENO")) {
    const prepared = await prepare([member("claude_code", "other")])
    writeFileSync(foreign, JSON.stringify(of(prepared)))
    return [catalog, prepared]
  }
  const prepared = await prepare([member("claude_code", "review"), member("codex_cli", "codex"), member("kiro", "kiro")])
  const later = await prepare([member("claude_code", "later")])
  writeFileSync(kept, JSON.stringify(of(later)))
  const answers = [catalog, prepared, later, await launch(of(prepared)), await launch(of(prepared))]
  if (existsSync(foreign)) answers.push(await launch(JSON.parse(readFileSync(foreign, "utf8"))))
  answers.push(await call({ operation: "list" }))
  answers.push(await call({ operation: "close", input: { ...of(prepared), reason: "Listo" } }))
  return answers
}

const read = (result) => {
  try {
    return JSON.parse(result.content[0].text)
  } catch {
    return undefined
  }
}

/** The first model the catalog offers for a client. */
function modelOf(catalog, cli) {
  return read(catalog)?.models?.find((model) => model.cli === cli)?.id ?? "none"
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
